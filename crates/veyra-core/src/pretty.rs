//! How `log`, `show`, `rev-list` and `reflog` write a commit: Git's `--pretty=<name>` and `--format=<placeholders>`.
//!
//! The rules come from "PRETTY FORMATS" in git-log(1) and from watching what Git does, see the tests.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice, ByteVec};

use crate::Repo;
use crate::dates::DateFormat;
use crate::history::DescribeOptions;
use crate::names::Tag;
use crate::pattern::{Pattern, first_match};
use crate::sign::VerifyOutcome;
use crate::{colour, text, trailers};

/// The formats that have a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    Oneline,
    Short,
    Medium,
    Full,
    Fuller,
    Raw,
    Email,
    Mboxrd,
}

/// What `--pretty` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Format {
    Named(Named),
    /// Placeholders. After each commit comes the end of a line with `ends_lines` (`tformat:`), and otherwise (`format:`) only
    /// between two.
    Custom {
        text: String,
        ends_lines: bool,
    },
    /// `reference`, which has its own date.
    Reference,
}

/// The names, in the order in which Git tries them if one is shortened.
const NAMES: [(&str, Format); 9] = [
    ("raw", Format::Named(Named::Raw)),
    ("medium", Format::Named(Named::Medium)),
    ("short", Format::Named(Named::Short)),
    ("email", Format::Named(Named::Email)),
    ("mboxrd", Format::Named(Named::Mboxrd)),
    ("fuller", Format::Named(Named::Fuller)),
    ("full", Format::Named(Named::Full)),
    ("oneline", Format::Named(Named::Oneline)),
    ("reference", Format::Reference),
];

/// Does the format in `text` show notes, with `%N`?
pub fn has_notes(text: &str) -> bool {
    has_placeholder(text, &["N"])
}

/// Does the format in `text` show the names of commits, with `%d` or `%D`?
pub fn has_labels(text: &str) -> bool {
    has_placeholder(text, &["d", "D", "(decorate"])
}

fn has_placeholder(text: &str, names: &[&str]) -> bool {
    let mut parts = text.split('%').skip(1);
    while let Some(part) = parts.next() {
        if part.is_empty() {
            parts.next(); // `%%`
            continue;
        }
        let part = part.trim_start_matches(['+', '-', ' ']);
        if names.iter().any(|name| part.starts_with(name)) {
            return true;
        }
    }
    false
}

impl Format {
    /// `text` is what `--pretty`, `--format` or `format.pretty` say. `alias` looks up `pretty.<name>`.
    pub fn parse(text: &str, alias: &dyn Fn(&str) -> Option<String>) -> Result<Format> {
        if text.is_empty() {
            return Ok(Format::Custom { text: String::new(), ends_lines: true });
        }
        let mut text = text.to_owned();
        let mut seen = Vec::new();
        loop {
            if let Some(format) = text.strip_prefix("format:") {
                return Ok(Format::Custom { text: format.to_owned(), ends_lines: false });
            }
            if let Some(format) = text.strip_prefix("tformat:") {
                return Ok(Format::Custom { text: format.to_owned(), ends_lines: true });
            }
            if text.contains('%') {
                return Ok(Format::Custom { text, ends_lines: true });
            }
            if let Some(format) = Format::named(&text) {
                return Ok(format);
            }
            let Some(next) = alias(&text) else { bail!("'{text}' is not a format, and pretty.{text} isn't set") };
            if seen.contains(&next) {
                bail!("pretty.{text} leads back to itself");
            }
            seen.push(std::mem::replace(&mut text, next));
        }
    }

    /// The format whose name begins with `text`. The shortest of them counts.
    fn named(text: &str) -> Option<Format> {
        let is_start = |name: &str| name.get(..text.len()).is_some_and(|start| start.eq_ignore_ascii_case(text));
        let found = NAMES.iter().filter(|(name, _)| !text.is_empty() && is_start(name));
        found.min_by_key(|(name, _)| name.len()).map(|(_, format)| format.clone())
    }
}

/// Who made a commit, and when.
#[derive(Debug, Clone, Default)]
pub(crate) struct Person {
    pub name: BString,
    pub email: BString,
    pub seconds: i64,
    pub offset: i32,
}

impl Person {
    /// `Name <email> 1700000000 +0100`.
    fn parse(line: &[u8]) -> Person {
        let (who, when) = line.rsplit_once_str(">").unwrap_or((line, b""));
        let (name, email) = who.split_once_str("<").unwrap_or((who, b""));
        let mut when = when.to_str_lossy().split_whitespace().map(str::to_owned).collect::<Vec<_>>().into_iter();
        let seconds = when.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let offset = when.next().and_then(|n| n.parse::<i32>().ok()).filter(|n| n.unsigned_abs() < 10_000).unwrap_or(0);
        let offset = (offset / 100 * 60 + offset % 100) * 60;
        Person { name: name.trim_end().into(), email: email.trim().into(), seconds, offset }
    }
}

/// A commit as it is stored, with its text in UTF-8 or whatever `i18n.logOutputEncoding` says.
#[derive(Debug, Clone, Default)]
struct Stored {
    tree: BString,
    /// Without those that a shallow clone doesn't have.
    parents: Vec<ObjectId>,
    author: Person,
    committer: Person,
    encoding: BString,
    /// All lines before the message. `encoding` is among them if the text isn't shown in UTF-8.
    headers: BString,
    message: BString,
    /// The encoding for the output doesn't have all of its characters, so named formats show it as it is stored.
    is_kept: bool,
}

/// A name that `log` shows after a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub kind: LabelKind,
    /// `main`, or `refs/heads/main` if whole names are asked for.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKind {
    Head,
    /// The branch that HEAD stands for. It comes right after HEAD.
    Current,
    Branch,
    Remote,
    Tag,
    Stash,
    Other,
}

/// An entry of a reflog, for `log -g`.
#[derive(Debug, Clone, Default)]
pub struct ReflogEntry {
    /// `HEAD@{2}`, or `HEAD@{<date>}`, in short and in full.
    pub selector: String,
    pub full_selector: String,
    pub name: BString,
    pub email: BString,
    pub message: BString,
}

/// What is known about a commit besides what it says itself.
#[derive(Debug, Clone, Default)]
pub struct Shown {
    pub id: Option<ObjectId>,
    /// `<`, `>`, `-`, `=` or `+`.
    pub mark: Option<char>,
    /// The name on the command line that led to it, for `%S` and `--source`.
    pub source: Option<String>,
    pub reflog: Option<ReflogEntry>,
    /// Ids to write after its own, for `--parents` and `--children`.
    pub related: Vec<ObjectId>,
}

/// What `--author`, `--committer` and `--grep` look for.
#[derive(Debug, Default)]
pub struct Searched {
    pub author: Vec<Pattern>,
    pub committer: Vec<Pattern>,
    pub message: Vec<Pattern>,
}

/// How commits are to be written.
pub struct Style {
    pub format: Format,
    pub dates: DateFormat,
    /// Whether a date format was asked for: `reference` has its own otherwise.
    pub has_dates: bool,
    /// The names to show after ids, and for `%d` and `%D`.
    pub labels: HashMap<ObjectId, Vec<Label>>,
    /// Show them after ids.
    pub decorate: bool,
    /// Shorten the id at the start, too.
    pub short_ids: bool,
    /// How long short ids are at least. 0 is Git's choice, and `usize::MAX` the whole id.
    pub abbrev: usize,
    pub colour: bool,
    /// The refs of the notes to show, with what stands above them.
    pub notes: Vec<(String, String)>,
    /// Show after the id which name on the command line led to the commit.
    pub show_source: bool,
    /// Headers of mails are encoded, so that they are ASCII. `rev-list` doesn't do that.
    pub encodes_mails: bool,
    pub show_signature: bool,
    /// How wide a tab is in messages, or 0 to keep it. `None` is what the format does.
    pub tabs: Option<usize>,
    /// Names from `.mailmap` in the header.
    pub mailmap: bool,
    /// `i18n.logOutputEncoding`, or `--encoding`.
    pub encoding: Option<String>,
    /// Named formats show these in a colour of their own.
    pub searched: Option<Rc<Searched>>,
}

impl Style {
    /// The same style, but it also shows where something is that was searched for.
    pub fn searching(self, searched: Option<Rc<Searched>>) -> Style {
        Style { searched, ..self }
    }
}

/// The colours of `log`: Git's, or what `color.diff.commit` and `color.decorate.<slot>` say.
#[derive(Debug, Clone)]
struct Colours {
    commit: String,
    head: String,
    branch: String,
    remote: String,
    tag: String,
    stash: String,
    symbol: String,
    /// What was searched for: the colour of `grep`.
    found: String,
}

impl Colours {
    fn of(repo: &Repo) -> Result<Colours> {
        let get = |key: &str, default: &str| -> Result<String> {
            let text = repo.config_get(key);
            colour::escape(text.as_deref().unwrap_or(default)).with_context(|| format!("{key} is wrong"))
        };
        let commit = get("color.diff.commit", "yellow")?;
        Ok(Colours {
            head: get("color.decorate.HEAD", "bold cyan")?,
            branch: get("color.decorate.branch", "bold green")?,
            remote: get("color.decorate.remoteBranch", "bold red")?,
            tag: get("color.decorate.tag", "bold yellow")?,
            stash: get("color.decorate.stash", "bold magenta")?,
            symbol: match repo.config_get("color.decorate.symbol") {
                Some(_) => get("color.decorate.symbol", "")?,
                None => commit.clone(),
            },
            commit,
            found: match repo.config_get("color.grep.matchSelected") {
                Some(_) => get("color.grep.matchSelected", "")?,
                None => get("color.grep.match", "bold red")?,
            },
        })
    }

    fn of_label(&self, kind: LabelKind) -> &str {
        match kind {
            LabelKind::Head => &self.head,
            LabelKind::Current | LabelKind::Branch => &self.branch,
            LabelKind::Remote => &self.remote,
            LabelKind::Tag => &self.tag,
            LabelKind::Stash => &self.stash,
            LabelKind::Other => colour::RESET,
        }
    }
}

/// `text` in `colour`.
fn painted(text: &str, colour: &str) -> String {
    format!("{colour}{text}{}", colour::RESET)
}

/// What stands around and between the names after an id.
struct LabelStyle<'a> {
    prefix: &'a str,
    suffix: &'a str,
    separator: &'a str,
    pointer: &'a str,
    tag: &'a str,
}

const AFTER_IDS: LabelStyle<'_> =
    LabelStyle { prefix: " (", suffix: ")", separator: ", ", pointer: " -> ", tag: "tag: " };

/// Text to add at a side until it is `width` columns wide, or up to the column `width`.
#[derive(Debug, Clone, Copy)]
struct Padding {
    side: Side,
    width: usize,
    up_to_column: bool,
    /// Take spaces before it if it is too long.
    steal: bool,
    cut: Option<Cut>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// `%<`: the text is on the left.
    Right,
    Left,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    End,
    Start,
    Middle,
}

/// What a format has made so far.
#[derive(Default)]
struct Expansion {
    out: BString,
    /// `%C(auto)` counts.
    auto_colour: bool,
    padding: Option<Padding>,
    /// Colours before the text that is to be padded.
    colours: BString,
    /// Where text begins that is to be wrapped, and how: columns, first indent, other indents.
    wrap: (usize, (usize, usize, usize)),
}

impl Expansion {
    fn end_wrapping(&mut self, next: (usize, usize, usize)) {
        let (start, (width, first, others)) = self.wrap;
        if (width, first, others) != (0, 0, 0) {
            let text = text::wrapped(self.out[start..].as_bstr(), width, first, others);
            self.out.truncate(start);
            self.out.push_str(&text);
        }
        self.wrap = (self.out.len(), next);
    }

    /// Add `text`, padded.
    fn pad(&mut self, text: &BStr, padding: Padding) {
        let line = self.out.rfind_byte(b'\n').map_or(0, |at| at + 1);
        let mut width = padding.width;
        if padding.up_to_column {
            width = width.saturating_sub(text::width(self.out[line..].as_bstr()));
        }
        let mut len = text::width(text);
        if padding.steal && len > width {
            while len > width && self.out.last() == Some(&b' ') {
                self.out.pop();
                width += 1;
            }
        }
        let mut text = text.to_owned();
        if len > width
            && let Some(cut) = padding.cut
        {
            let kept = width.saturating_sub(2);
            text = text::shortened(
                text.as_bstr(),
                match cut {
                    Cut::End => kept..usize::MAX,
                    Cut::Start => 0..len - kept,
                    Cut::Middle => (width / 2).saturating_sub(1)..(width / 2).saturating_sub(1) + len - kept,
                },
            );
            len = width;
        }
        let spaces = width.saturating_sub(len);
        let before = match padding.side {
            Side::Right => 0,
            Side::Left => spaces,
            Side::Both => spaces / 2,
        };
        self.out.extend(std::iter::repeat_n(b' ', before));
        self.out.push_str(&text);
        self.out.extend(std::iter::repeat_n(b' ', spaces - before));
    }
}

/// What a placeholder stands for, and how long it is in the format.
enum Found {
    Text(BString, usize),
    /// If the next text is to be padded, a colour belongs to it.
    Colour(String, usize),
    Unknown,
}

/// `<text>)` at the start of `rest`: what is in the brackets, and how long all is.
fn in_brackets(rest: &[u8]) -> Option<(&str, usize)> {
    let end = rest.find_byte(b')')?;
    Some((rest[..end].to_str().ok()?, end + 1))
}

/// Writes commits in one style.
pub struct Printer<'repo> {
    repo: &'repo Repo,
    pub style: Style,
    now: i64,
    colours: Colours,
    mailmap: OnceCell<gix::mailmap::Snapshot>,
    /// The notes by commit, for each of the refs of the style.
    notes: OnceCell<Vec<HashMap<ObjectId, ObjectId>>>,
    /// The commits whose parents a shallow clone doesn't have.
    last: Vec<ObjectId>,
    columns: usize,
}

impl<'repo> Printer<'repo> {
    pub fn new(repo: &'repo Repo, style: Style) -> Result<Printer<'repo>> {
        Ok(Printer {
            repo,
            colours: Colours::of(repo)?,
            style,
            now: crate::time::now_seconds(),
            mailmap: OnceCell::new(),
            notes: OnceCell::new(),
            last: repo.shallow_boundary()?.into_iter().collect(),
            columns: std::env::var("COLUMNS").ok().and_then(|n| n.parse().ok()).unwrap_or(80),
        })
    }

    fn read(&self, id: ObjectId) -> Result<Stored> {
        let object = self.repo.git().find_object(id)?;
        let data = object.data.as_bstr();
        let end = data.find(b"\n\n").map_or(data.len(), |at| at + 1);
        let encoding = data[..end]
            .lines()
            .find_map(|line| line.strip_prefix(b"encoding "))
            .unwrap_or_default()
            .as_bstr()
            .to_owned();
        let wanted = self.style.encoding.as_deref().unwrap_or("UTF-8");
        let is_utf_8 = text::is_utf_8(wanted);
        let whole = text::decoded(data, &encoding).or_else(|| data.to_str().ok().map(str::to_owned));
        let is_kept = !is_utf_8 && whole.is_none_or(|text| text::encoded(&text, wanted).is_none());
        let is_decoded = !is_kept || !matches!(self.style.format, Format::Named(_));
        let decoded = |bytes: &[u8]| -> BString {
            let text = is_decoded.then(|| text::decoded(bytes, &encoding)).flatten();
            text.map_or_else(|| bytes.into(), BString::from)
        };
        let mut stored = Stored {
            encoding: encoding.clone(),
            message: decoded(data.get(end + 1..).unwrap_or_default()),
            is_kept,
            ..Stored::default()
        };
        let mut is_skipped = false;
        for line in decoded(&data[..end]).lines_with_terminator() {
            // (A line that starts with a space goes on with the header before.)
            let goes_on = line.starts_with(b" ");
            is_skipped = if goes_on { is_skipped } else { is_decoded && line.starts_with(b"encoding ") };
            if is_skipped {
                if !goes_on && !is_utf_8 {
                    stored.headers.push_str(format!("encoding {wanted}\n"));
                }
                continue;
            }
            let (key, value) = line.trim_end_with(|c| c == '\n').split_once_str(" ").unwrap_or_default();
            match key {
                b"tree" => stored.tree = value.into(),
                b"parent" if self.last.contains(&id) => continue,
                b"parent" => stored.parents.push(ObjectId::from_hex(value)?),
                b"author" => stored.author = Person::parse(value),
                b"committer" => stored.committer = Person::parse(value),
                _ => {}
            }
            stored.headers.push_str(line);
        }
        Ok(stored)
    }

    /// `person` with the name and address from `.mailmap`.
    fn mapped(&self, person: &Person) -> Person {
        let mailmap = self.mailmap.get_or_init(|| self.repo.git().open_mailmap());
        let signature =
            gix::actor::SignatureRef { name: person.name.as_bstr(), email: person.email.as_bstr(), time: "0 +0000" };
        match mailmap.try_resolve(signature) {
            Some(new) => Person { name: new.name, email: new.email, ..person.clone() },
            None => person.clone(),
        }
    }

    fn date(&self, person: &Person, format: &DateFormat) -> String {
        format.format(person.seconds, person.offset, self.now)
    }

    fn short(&self, id: ObjectId) -> Result<String> {
        self.repo.short_id(id, (self.style.abbrev > 0).then_some(self.style.abbrev))
    }

    /// The notes of `id`: what stands above them, and their text.
    fn notes_of(&self, id: ObjectId) -> Result<Vec<(&str, BString)>> {
        if self.notes.get().is_none() {
            let of = |(name, _): &(String, String)| Ok(self.repo.notes(name)?.into_iter().collect());
            let _ = self.notes.set(self.style.notes.iter().map(of).collect::<Result<Vec<_>>>()?);
        }
        let mut found = Vec::new();
        for ((_, title), notes) in self.style.notes.iter().zip(self.notes.get().into_iter().flatten()) {
            if let Some(note) = notes.get(&id) {
                found.push((title.as_str(), self.repo.read_blob(*note)?.into()));
            }
        }
        Ok(found)
    }

    /// The text of the notes that are shown: `--grep` also looks there.
    pub fn searched_notes(&self, id: ObjectId) -> Result<String> {
        let notes = self.notes_of(id)?;
        Ok(notes.iter().map(|(_, note)| note.to_str_lossy() + "\n").collect())
    }

    /// The names of `id`, ready to print, or nothing.
    fn labels(&self, id: ObjectId, style: &LabelStyle<'_>, colour: bool) -> String {
        let Some(labels) = self.style.labels.get(&id).filter(|labels| !labels.is_empty()) else { return String::new() };
        let paint = |text: &str, with: &str| match text {
            "" => String::new(),
            _ if colour => painted(text, with),
            _ => text.to_owned(),
        };
        let mut out = paint(style.prefix, &self.colours.commit);
        for (i, label) in labels.iter().enumerate() {
            let is_current = label.kind == LabelKind::Current && i > 0;
            out += &match i {
                0 => String::new(),
                _ if is_current => paint(style.pointer, &self.colours.symbol),
                _ => paint(style.separator, &self.colours.symbol),
            };
            let with = self.colours.of_label(label.kind);
            if label.kind == LabelKind::Tag {
                out += &paint(style.tag, with);
            }
            out += &paint(&label.name, with);
        }
        out + &paint(style.suffix, &self.colours.commit)
    }

    /// The commit in a custom format, without what ends it.
    fn expand(&self, format: &str, shown: &Shown, id: ObjectId, stored: &Stored) -> Result<BString> {
        let mut state = Expansion::default();
        let mut rest = format.as_bytes();
        while let Some(at) = rest.find_byte(b'%') {
            state.out.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            if let Some(after) = rest.strip_prefix(b"%") {
                state.out.push(b'%');
                rest = after;
                continue;
            }
            let modifier = rest.first().copied().filter(|c| b"+- ".contains(c));
            rest = &rest[usize::from(modifier.is_some())..];
            let padding = state.padding;
            let mut found = self.placeholder(&mut state, rest, shown, id, stored)?;
            let mut has_colours = false;
            while let (Some(_), Found::Colour(colour, len)) = (padding, &found) {
                has_colours = true;
                state.colours.push_str(colour);
                rest = &rest[*len..];
                // (As in Git, only a placeholder is padded together with its colour, and not other text.)
                found = match rest.strip_prefix(b"%") {
                    Some(after) => {
                        rest = after;
                        self.placeholder(&mut state, rest, shown, id, stored)?
                    }
                    None => Found::Text(BString::default(), 0),
                };
            }
            let mut colours = std::mem::take(&mut state.colours);
            let (text, len) = match found {
                Found::Colour(text, len) => {
                    state.out.push_str(text);
                    rest = &rest[len..];
                    continue;
                }
                Found::Text(text, len) => (Some(text), len),
                Found::Unknown => (None, 0),
            };
            rest = &rest[len..];
            let mut padded = Expansion { out: std::mem::take(&mut state.out), ..Expansion::default() };
            let before = padded.out.len();
            match (padding, &text) {
                (Some(padding), text) => {
                    state.padding = None;
                    colours.push_str(text.as_deref().map_or(&[][..], Vec::as_slice));
                    padded.pad(colours.as_bstr(), padding);
                }
                (None, Some(text)) => padded.out.push_str(text),
                (None, None) => {}
            }
            state.out = padded.out;
            let is_empty = state.out.len() <= before;
            match modifier {
                Some(b'-') if is_empty && text.is_some() => {
                    let kept = state.out.trim_end_with(|c| c == '\n').len();
                    state.out.truncate(kept);
                }
                Some(b'+') if !is_empty && text.is_some() => state.out.insert(before, b'\n'),
                Some(b' ') if !is_empty && text.is_some() => state.out.insert(before, b' '),
                None if text.is_none() && !has_colours => state.out.push(b'%'),
                _ => {}
            }
        }
        state.out.push_str(rest);
        state.end_wrapping((0, 0, 0));
        Ok(state.out)
    }
}

/// What the first paragraph of `message` says in one line, and what comes after it.
fn split_subject(message: &BStr) -> (BString, &BStr) {
    let is_blank = |line: &[u8]| line.trim_ascii().is_empty();
    let (mut subject, mut at) = (BString::default(), 0);
    let mut lines = message.lines_with_terminator().peekable();
    while let Some(line) = lines.next_if(|line| is_blank(line)) {
        at += line.len();
    }
    while let Some(line) = lines.next_if(|line| !is_blank(line)) {
        if !subject.is_empty() {
            subject.push(b' ');
        }
        subject.push_str(line.trim_ascii_end());
        at += line.len();
    }
    while let Some(line) = lines.next_if(|line| is_blank(line)) {
        at += line.len();
    }
    (subject, message[at..].as_bstr())
}

/// `%f`: the first line as part of a file's name.
fn file_name(message: &BStr) -> String {
    let line = message.lines().find(|line| !line.trim_ascii().is_empty()).unwrap_or_default();
    let mut out = String::new();
    for &c in line {
        match c {
            b'.' if out.ends_with('.') => {}
            b'.' | b'_' => out.push(c as char),
            _ if c.is_ascii_alphanumeric() => out.push(c as char),
            _ if out.is_empty() || out.ends_with('-') => {}
            _ => out.push('-'),
        }
    }
    out.truncate(out.trim_end_matches(['.', '-']).len());
    out
}

/// The options in `%(name:key=value,key)`.
fn options(text: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    text.split(',').filter(|option| !option.is_empty()).map(|option| match option.split_once('=') {
        Some((key, value)) => (key, Some(value)),
        None => (option, None),
    })
}

/// `value` with `%x2C` and `%n` replaced.
fn literal(value: &str) -> String {
    let (mut out, mut rest) = (String::new(), value);
    while let Some((before, after)) = rest.split_once('%') {
        out += before;
        let hex = after.strip_prefix('x').and_then(|hex| u8::from_str_radix(hex.get(..2)?, 16).ok());
        rest = match (hex, after.strip_prefix('n')) {
            (Some(byte), _) => {
                out.push(byte as char);
                &after[3..]
            }
            (_, Some(after)) => {
                out.push('\n');
                after
            }
            _ => {
                out.push('%');
                after
            }
        };
    }
    out + rest
}

/// `yes`, `no` and what else a setting can be.
fn flag(value: Option<&str>) -> Option<bool> {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None | Some("true" | "yes" | "on" | "1") => Some(true),
        Some("" | "false" | "no" | "off" | "0") => Some(false),
        Some(_) => None,
    }
}

impl Printer<'_> {
    /// What the placeholder at the start of `rest` stands for.
    fn placeholder(
        &self,
        state: &mut Expansion,
        rest: &[u8],
        shown: &Shown,
        id: ObjectId,
        stored: &Stored,
    ) -> Result<Found> {
        let text = |text: String, len: usize| Ok(Found::Text(text.into(), len));
        let two = rest.get(1).copied().unwrap_or(0);
        let ids = |ids: &[ObjectId]| ids.iter().map(ObjectId::to_string).collect::<Vec<_>>().join(" ");
        match rest.first().copied().unwrap_or(0) {
            b'n' => text("\n".into(), 1),
            b'x' => match rest.get(1..3).and_then(|hex| u8::from_str_radix(hex.to_str().ok()?, 16).ok()) {
                Some(byte) if rest[1] != b'+' => Ok(Found::Text(vec![byte].into(), 3)),
                _ => Ok(Found::Unknown),
            },
            b'H' | b'h' => {
                let id = if rest[0] == b'H' { id.to_string() } else { self.short(id)? };
                text(if state.auto_colour { painted(&id, &self.colours.commit) } else { id }, 1)
            }
            b'T' => Ok(Found::Text(stored.tree.clone(), 1)),
            b't' => text(self.short(ObjectId::from_hex(&stored.tree)?)?, 1),
            b'P' => text(ids(&stored.parents), 1),
            b'p' => {
                let short: Vec<String> = stored.parents.iter().map(|id| self.short(*id)).collect::<Result<_>>()?;
                text(short.join(" "), 1)
            }
            who @ (b'a' | b'c') => {
                let person = if who == b'a' { &stored.author } else { &stored.committer };
                Ok(self.about(person, two).map_or(Found::Unknown, |about| Found::Text(about, 2)))
            }
            b'e' => Ok(Found::Text(stored.encoding.clone(), 1)),
            b's' => Ok(Found::Text(split_subject(stored.message.as_bstr()).0, 1)),
            b'b' => Ok(Found::Text(split_subject(stored.message.as_bstr()).1.into(), 1)),
            b'B' => Ok(Found::Text(stored.message.clone(), 1)),
            b'f' => text(file_name(stored.message.as_bstr()), 1),
            b'N' if !self.style.notes.is_empty() => Ok(Found::Text(
                self.notes_of(id)?.into_iter().flat_map(|(_, note)| Vec::from(note)).collect::<Vec<u8>>().into(),
                1,
            )),
            b'd' => text(self.labels(id, &AFTER_IDS, state.auto_colour), 1),
            b'D' => text(self.labels(id, &LabelStyle { prefix: "", suffix: "", ..AFTER_IDS }, state.auto_colour), 1),
            b'S' => shown.source.clone().map_or(Ok(Found::Unknown), |source| text(source, 1)),
            b'm' => text(shown.mark.unwrap_or('>').into(), 1),
            b'g' => {
                let Some(entry) = &shown.reflog else {
                    return if b"DdnNeEs".contains(&two) { text(String::new(), 2) } else { Ok(Found::Unknown) };
                };
                let who = |mapped: bool| {
                    let person = Person { name: entry.name.clone(), email: entry.email.clone(), ..Person::default() };
                    if mapped { self.mapped(&person) } else { person }
                };
                let about = match two {
                    b'D' => entry.full_selector.clone().into(),
                    b'd' => entry.selector.clone().into(),
                    b'n' | b'N' => who(two == b'N').name,
                    b'e' | b'E' => who(two == b'E').email,
                    b's' => entry.message.clone(),
                    _ => return Ok(Found::Unknown),
                };
                Ok(Found::Text(about, 2))
            }
            b'G' => self.about_signature(id, two),
            b'C' => self.colour(state, &rest[1..]),
            b'w' => {
                let Some((inside, len)) = rest.strip_prefix(b"w(").and_then(in_brackets) else {
                    return Ok(Found::Unknown);
                };
                let numbers: Option<Vec<usize>> = match inside {
                    "" => Some(Vec::new()),
                    _ => inside.split(',').map(|n| if n.is_empty() { Some(0) } else { number(n) }).collect(),
                };
                match numbers.filter(|numbers| numbers.len() <= 3) {
                    Some(n) => {
                        let at = |i: usize| n.get(i).copied().unwrap_or(0);
                        state.end_wrapping((at(0), at(1), at(2)));
                        text(String::new(), len + 2)
                    }
                    None => Ok(Found::Unknown),
                }
            }
            b'<' | b'>' => {
                Ok(self.padding(state, rest).map_or(Found::Unknown, |len| Found::Text(BString::default(), len)))
            }
            b'(' => {
                let Some((inside, len)) = in_brackets(&rest[1..]) else { return Ok(Found::Unknown) };
                let (name, given) = inside.split_once(':').unwrap_or((inside, ""));
                let found = match name {
                    "trailers" => chosen_trailers(stored.message.as_bstr(), given),
                    "decorate" => self.decorate(id, given, state.auto_colour),
                    "describe" => self.described(id, given)?,
                    _ => None,
                };
                Ok(found.map_or(Found::Unknown, |found| Found::Text(found, len + 1)))
            }
            _ => Ok(Found::Unknown),
        }
    }

    /// `%an` and the others: `letter` is the second one.
    fn about(&self, person: &Person, letter: u8) -> Option<BString> {
        let local =
            |person: Person| person.email.split_once_str("@").map_or(person.email.clone(), |(name, _)| name.into());
        Some(match letter {
            b'n' => person.name.clone(),
            b'e' => person.email.clone(),
            b'l' => local(person.clone()),
            b'N' => self.mapped(person).name,
            b'E' => self.mapped(person).email,
            b'L' => local(self.mapped(person)),
            b't' => person.seconds.to_string().into(),
            b'd' => self.date(person, &self.style.dates).into(),
            b'D' => self.date(person, &DateFormat::RFC).into(),
            b'r' => self.date(person, &DateFormat::RELATIVE).into(),
            b'i' => self.date(person, &DateFormat::ISO).into(),
            b'I' => self.date(person, &DateFormat::ISO_STRICT).into(),
            b's' => self.date(person, &DateFormat::SHORT).into(),
            b'h' => self.date(person, &DateFormat::HUMAN).into(),
            _ => return None,
        })
    }

    /// `%C…`: `rest` is what comes after the `C`.
    fn colour(&self, state: &mut Expansion, rest: &[u8]) -> Result<Found> {
        for (name, code) in [("red", "red"), ("green", "green"), ("blue", "blue"), ("reset", "reset")] {
            if rest.starts_with(name.as_bytes()) {
                state.auto_colour = false;
                let code = if name == "reset" { colour::RESET.to_owned() } else { colour::escape(code)? };
                return Ok(Found::Colour(if self.style.colour { code } else { String::new() }, name.len() + 1));
            }
        }
        let Some((inside, len)) = rest.strip_prefix(b"(").and_then(in_brackets) else { return Ok(Found::Unknown) };
        let len = len + 2;
        if inside == "auto" {
            state.auto_colour = self.style.colour;
            let before = if state.padding.is_some() { &state.colours } else { &state.out };
            let reset = if self.style.colour && !before.is_empty() { colour::RESET } else { "" };
            return Ok(Found::Colour(reset.into(), len));
        }
        state.auto_colour = false;
        let (always, name) = match (inside.strip_prefix("always,"), inside.strip_prefix("auto,")) {
            (Some(name), _) => (true, name),
            (_, Some(name)) => (false, name),
            _ => (false, inside),
        };
        let code = if name == "reset" { colour::RESET.to_owned() } else { colour::escape(name)? };
        Ok(Found::Colour(if always || self.style.colour { code } else { String::new() }, len))
    }

    /// `%<(…)`, `%>(…)`, `%>>(…)`, `%><(…)` and those with `|`. Returns how long it is.
    fn padding(&self, state: &mut Expansion, rest: &[u8]) -> Option<usize> {
        let kinds: [(&[u8], Side, bool); 4] = [
            (b"><", Side::Both, false),
            (b">>", Side::Left, true),
            (b">", Side::Left, false),
            (b"<", Side::Right, false),
        ];
        let (kind, side, steal) = kinds.into_iter().find(|(kind, ..)| rest.starts_with(kind))?;
        let after = &rest[kind.len()..];
        let up_to_column = after.starts_with(b"|");
        let after = &after[usize::from(up_to_column)..];
        let (inside, len) = in_brackets(after.strip_prefix(b"(")?)?;
        let (width, cut) = inside.split_once(',').map_or((inside, None), |(width, cut)| (width, Some(cut)));
        let width = match width.trim().parse::<isize>().ok().filter(|n| n.unsigned_abs() <= 16_384)? {
            0 => return None,
            n if n > 0 => n as usize,
            n if up_to_column => self.columns.checked_sub(n.unsigned_abs())?,
            _ => return None,
        };
        let mut padding = Padding { side, width, up_to_column, steal, cut: None };
        let cuts = [("trunc", Cut::End), ("ltrunc", Cut::Start), ("mtrunc", Cut::Middle)];
        let found = cut.map(|cut| cuts.iter().find(|(name, _)| *name == cut).map(|(_, cut)| *cut));
        padding.cut = found.flatten();
        // (Like Git, it pads even if the rest isn't understood.)
        state.padding = Some(padding);
        (found != Some(None)).then_some(rest.len() - after.len() + 1 + len)
    }

    fn decorate(&self, id: ObjectId, given: &str, colour: bool) -> Option<BString> {
        let mut values = [" (", ")", ", ", " -> ", "tag: "].map(str::to_owned);
        for (key, value) in options(given) {
            let at = ["prefix", "suffix", "separator", "pointer", "tag"].iter().position(|known| *known == key)?;
            values[at] = literal(value.unwrap_or_default());
        }
        let [prefix, suffix, separator, pointer, tag] = &values;
        Some(self.labels(id, &LabelStyle { prefix, suffix, separator, pointer, tag }, colour).into())
    }

    fn described(&self, id: ObjectId, given: &str) -> Result<Option<BString>> {
        let mut wanted = DescribeOptions::default();
        for (key, value) in options(given) {
            match (key, value) {
                ("tags", value) => wanted.tags = flag(value).unwrap_or(true),
                ("abbrev", Some(n)) if number(n).is_some() => wanted.abbrev = number(n),
                ("match", Some(pattern)) => wanted.matching.push(pattern.to_owned()),
                ("exclude", Some(pattern)) => wanted.excluded.push(pattern.to_owned()),
                _ => return Ok(None),
            }
        }
        Ok(Some(self.repo.describe(id, &wanted)?.unwrap_or_default().into()))
    }

    /// `%G?` and the others.
    fn about_signature(&self, id: ObjectId, letter: u8) -> Result<Found> {
        if !b"G?SKFPT".contains(&letter) {
            return Ok(Found::Unknown);
        }
        let outcome = self.repo.verify_commit(id).ok().and_then(|found| found.outcome);
        let of = |get: fn(&VerifyOutcome) -> Option<String>| outcome.as_ref().and_then(get).unwrap_or_default();
        let found = match letter {
            b'G' => of(|o| Some(format!("{}\n", o.output))),
            b'?' => outcome.as_ref().map_or('N', VerifyOutcome::letter).to_string(),
            b'S' => of(|o| o.signer.clone()),
            b'K' => of(|o| o.key.clone()),
            b'F' => of(|o| o.fingerprint.clone()),
            b'P' => of(|o| o.primary_fingerprint.clone()),
            _ => outcome.as_ref().map_or("undefined", |o| &o.trust).to_owned(),
        };
        Ok(Found::Text(found.into(), 2))
    }
}

/// A number without a sign.
fn number(text: &str) -> Option<usize> {
    text.parse().ok().filter(|n| text.bytes().all(|c| c.is_ascii_digit()) && *n <= 16_383)
}

/// `%(trailers:…)`.
fn chosen_trailers(message: &BStr, given: &str) -> Option<BString> {
    let message = message.to_str_lossy();
    if given.is_empty() {
        return Some(trailers::block(&message).into());
    }
    let (mut only, mut unfold, mut key_only, mut value_only) = (None, false, false, false);
    let (mut keys, mut separator, mut between) = (Vec::new(), None, ": ".to_owned());
    for (key, value) in options(given) {
        match (key, value) {
            ("only", value) => only = Some(flag(value)?),
            ("unfold", value) => unfold = flag(value)?,
            ("keyonly", value) => key_only = flag(value)?,
            ("valueonly", value) => value_only = flag(value)?,
            ("key", Some(key)) => keys.push(key.strip_suffix(':').unwrap_or(key).to_ascii_lowercase()),
            ("separator", Some(text)) => separator = Some(literal(text)),
            ("key_value_separator", Some(text)) => between = literal(text),
            _ => return None,
        }
    }
    let with_others = !only.unwrap_or(!keys.is_empty());
    let shown = trailers::parse(&message).into_iter().filter_map(|line| match line {
        trailers::Line::Other(text) => with_others.then_some(text),
        trailers::Line::Trailer { key, value } => {
            let value = if unfold { trailers::unfolded(&value) } else { value };
            (keys.is_empty() || keys.contains(&key.to_ascii_lowercase())).then(|| match (key_only, value_only) {
                (false, false) => format!("{key}{between}{value}"),
                (true, false) => key,
                (false, true) => value,
                (true, true) => String::new(),
            })
        }
    });
    Some(match separator {
        Some(separator) => shown.collect::<Vec<_>>().join(&separator).into(),
        None => shown.map(|line| line + "\n").collect::<String>().into(),
    })
}

/// How a word of a mail header is written if it has other characters than ASCII. The lines have up to 76 characters, and
/// `used` of the first one are taken. `text` is in the encoding `charset`.
fn encoded_word(text: &BStr, charset: &str, used: usize, is_name: bool) -> String {
    let start = format!("=?{charset}?q?");
    let (mut out, mut line) = (start.clone(), used + start.len());
    // A character stays in one line. (What the bytes of other encodings mean isn't known here.)
    let parts: Vec<&[u8]> = match text::is_utf_8(charset) {
        true => text.char_indices().map(|(from, to, _)| &text.as_bytes()[from..to]).collect(),
        false => text.chunks(1).collect(),
    };
    for part in parts {
        let written = match *part {
            // (The stricter rule for a name in an address, see RFC 2047.)
            [c] if c.is_ascii_alphanumeric() || is_name && b"!*+-/".contains(&c) => char::from(c).to_string(),
            [c] if !is_name && c.is_ascii_graphic() && !b"=?_".contains(&c) => char::from(c).to_string(),
            _ => part.iter().map(|byte| format!("={byte:02X}")).collect(),
        };
        if line + written.len() + 2 > 76 {
            out += &format!("?=\n {start}");
            line = start.len() + 1;
        }
        line += written.len();
        out += &written;
    }
    out + "?="
}

/// `words` after `start`, in lines of up to 78 columns.
fn folded(start: &str, words: &BStr) -> BString {
    let (mut out, mut used) = (BString::from(start), start.len());
    for (i, word) in words.split_str(" ").enumerate() {
        let len = text::width(word.as_bstr());
        if i > 0 && used + 1 + len > 78 {
            out.push_str("\n ");
            used = 1;
        } else if i > 0 {
            out.push(b' ');
            used += 1;
        }
        out.push_str(word);
        used += len;
    }
    out
}

/// Does `text` have to be encoded in a mail header?
fn is_special(text: &BStr) -> bool {
    text.iter().any(|c| !c.is_ascii() || *c == b'\n') || text.contains_str("=?")
}

impl Printer<'_> {
    /// The commit in the style's format. Named formats end with the end of a line, and custom ones as they say.
    pub fn commit(&self, shown: &Shown) -> Result<BString> {
        let id = shown.id.context("there is no commit to show")?;
        let stored = self.read(id)?;
        let mut text = match &self.style.format {
            Format::Named(Named::Oneline) => self.oneline(shown, id, &stored)?,
            Format::Named(named @ (Named::Email | Named::Mboxrd)) => self.mail(*named, Some(id), &stored)?,
            Format::Named(named) => self.named(*named, shown, id, &stored)?,
            Format::Custom { text, .. } => self.expand(text, shown, id, &stored)?,
            Format::Reference => {
                let dates = if self.style.has_dates { &self.style.dates } else { &DateFormat::SHORT };
                let subject = split_subject(stored.message.as_bstr()).0;
                let short = self.short(id)?;
                let short = if self.style.colour { painted(&short, &self.colours.commit) } else { short };
                let mut out = BString::from(format!("{short} ("));
                out.push_str(subject);
                out.push_str(format!(", {})", self.date(&stored.author, dates)));
                out
            }
        };
        if self.style.show_signature && !matches!(self.style.format, Format::Named(_)) {
            text.insert_str(0, self.signature(id));
        }
        Ok(self.finished(text, &stored))
    }

    /// `text` about a commit in the encoding for the output. In a named format, the commit is changed as a whole or not at all.
    fn finished(&self, text: BString, stored: &Stored) -> BString {
        let is_kept = stored.is_kept && matches!(self.style.format, Format::Named(_));
        if is_kept { text } else { self.encoded(text) }
    }

    /// `text` in the encoding for the output, or as it is if that doesn't have all of its characters.
    fn encoded(&self, text: BString) -> BString {
        let encoding = self.style.encoding.as_deref().filter(|name| !text::is_utf_8(name));
        let encoded = encoding.and_then(|name| text::encoded(text.to_str().ok()?, name));
        encoded.map_or(text, BString::from)
    }

    /// What a mail says about its encoding.
    fn charset(&self) -> &str {
        self.style.encoding.as_deref().unwrap_or("UTF-8")
    }

    /// The id with its mark, and what comes after it in the same line.
    fn id_line(&self, start: &str, id: String, shown: &Shown) -> String {
        let mut line = start.to_owned();
        if let Some(mark) = shown.mark {
            line += &format!("{mark} ");
        }
        line += &id;
        for id in &shown.related {
            line += &format!(" {id}");
        }
        let mut line = if self.style.colour { painted(&line, &self.colours.commit) } else { line };
        if let Some(source) = shown.source.as_ref().filter(|_| self.style.show_source) {
            line += &format!("\t{source}");
        }
        if self.style.decorate
            && let Some(id) = shown.id
        {
            line += &self.labels(id, &AFTER_IDS, self.style.colour);
        }
        line
    }

    fn oneline(&self, shown: &Shown, id: ObjectId, stored: &Stored) -> Result<BString> {
        let short = if self.style.short_ids { self.short(id)? } else { id.to_string() };
        let mut out = BString::from(self.id_line("", short, shown));
        out.push(b' ');
        if let Some(entry) = &shown.reflog {
            out.push_str(&entry.full_selector);
            out.push_str(": ");
            out.push_str(entry.message.trim_ascii_end());
        } else {
            if self.style.show_signature {
                out.push_str(self.signature(id));
            }
            out.push_str(split_subject(stored.message.as_bstr()).0);
        }
        out.push(b'\n');
        let notes = self.notes_text(id)?;
        if !notes.is_empty() {
            out.push_str(notes.trim_start_with(|c| c == '\n'));
            out.push(b'\n');
        }
        Ok(out)
    }

    /// What the program that checks signatures says, with the end of a line, and nothing for a commit without a signature.
    fn signature(&self, id: ObjectId) -> String {
        let said = match self.repo.verify_commit(id) {
            Ok(found) => match found.outcome {
                Some(outcome) => outcome.output,
                None => return String::new(),
            },
            Err(_) => String::new(),
        };
        // (Git also says that if there is one, and nobody can check it.)
        if said.is_empty() { "No signature\n".into() } else { said + "\n" }
    }

    /// The notes, each with an empty line and its title before it.
    fn notes_text(&self, id: ObjectId) -> Result<BString> {
        let mut out = BString::default();
        for (title, note) in self.notes_of(id)? {
            out.push_str(format!("\n{title}\n"));
            for line in note.lines() {
                out.push_str("    ");
                out.push_str(line);
                out.push(b'\n');
            }
        }
        Ok(out)
    }

    /// The subject alone, for `rev-list --oneline`.
    pub fn subject(&self, id: ObjectId) -> Result<BString> {
        let stored = self.read(id)?;
        Ok(self.finished(split_subject(stored.message.as_bstr()).0, &stored))
    }

    /// The commit in a named format without the line with its id, for `rev-list`.
    pub fn body(&self, shown: &Shown) -> Result<BString> {
        let id = shown.id.context("there is no commit to show")?;
        let stored = self.read(id)?;
        let text = match &self.style.format {
            Format::Named(named @ (Named::Email | Named::Mboxrd)) => self.mail(*named, None, &stored)?,
            Format::Named(named) => self.below_the_id(*named, shown, id, &stored)?,
            _ => bail!("only formats with a name have a body"),
        };
        Ok(self.finished(text, &stored))
    }

    fn named(&self, named: Named, shown: &Shown, id: ObjectId, stored: &Stored) -> Result<BString> {
        let short = if self.style.short_ids { self.short(id)? } else { id.to_string() };
        let mut out = BString::from(self.id_line("commit ", short, shown));
        out.push(b'\n');
        out.push_str(self.below_the_id(named, shown, id, stored)?);
        Ok(out)
    }

    fn below_the_id(&self, named: Named, shown: &Shown, id: ObjectId, stored: &Stored) -> Result<BString> {
        let mut out = BString::default();
        if let Some(entry) = &shown.reflog {
            let place = entry.full_selector.as_bytes();
            out.push_str([b"Reflog: ", place, b" (", &entry.name[..], b" <", &entry.email, b">)\n"].concat());
            out.push_str([b"Reflog message: ", entry.message.trim_ascii_end(), b"\n"].concat());
        }
        if self.style.show_signature {
            out.push_str(self.signature(id));
        }
        if named == Named::Raw {
            out.push_str(&stored.headers);
        } else {
            if stored.parents.len() > 1 {
                let parents: Vec<String> = stored.parents.iter().map(|id| self.short(*id)).collect::<Result<_>>()?;
                out.push_str(format!("Merge: {}\n", parents.join(" ")));
            }
            let who = |person: &Person, patterns: fn(&Searched) -> &[Pattern]| {
                let person = if self.style.mailmap { self.mapped(person) } else { person.clone() };
                let text = [&person.name[..], b" <", &person.email, b">"].concat();
                self.marked(text.as_bstr(), patterns)
            };
            let author = who(&stored.author, |searched| &searched.author)?;
            let committer = who(&stored.committer, |searched| &searched.committer)?;
            let [written, committed] =
                [&stored.author, &stored.committer].map(|person| self.date(person, &self.style.dates).into());
            let lines = match named {
                Named::Medium => vec![("Author: ", author), ("Date:   ", written)],
                Named::Full => vec![("Author: ", author), ("Commit: ", committer)],
                Named::Fuller => vec![
                    ("Author:     ", author),
                    ("AuthorDate: ", written),
                    ("Commit:     ", committer),
                    ("CommitDate: ", committed),
                ],
                _ => vec![("Author: ", author)],
            };
            for (key, value) in lines {
                out.push_str(key);
                out.push_str(value);
                out.push(b'\n');
            }
        }
        out.push_str(self.indented(named, stored.message.as_bstr())?);
        out.push_str(self.notes_text(id)?);
        Ok(out)
    }

    /// `line` with what was searched for in its colour.
    fn marked(&self, line: &BStr, patterns: impl Fn(&Searched) -> &[Pattern]) -> Result<BString> {
        let patterns = self.style.searched.as_deref().filter(|_| self.style.colour).map(patterns).unwrap_or_default();
        if patterns.is_empty() {
            return Ok(line.to_owned());
        }
        // The patterns need text that is UTF-8. `places` are those of its bytes in `line`.
        let (mut text, mut places) = (String::new(), Vec::new());
        for (from, _, char) in line.char_indices() {
            text.push(char);
            places.resize(text.len(), from);
        }
        places.push(line.len());
        let (mut out, mut at) = (BString::default(), 0);
        while let Some(found) = first_match(patterns, &text, at)?.filter(|found| !found.is_empty()) {
            out.push_str(&line[places[at]..places[found.start]]);
            out.push_str(&self.colours.found);
            out.push_str(&line[places[found.start]..places[found.end]]);
            out.push_str(colour::RESET);
            at = found.end;
        }
        out.push_str(&line[places[at]..]);
        Ok(out)
    }

    /// The message, indented and with an empty line before it.
    fn indented(&self, named: Named, message: &BStr) -> Result<BString> {
        let keeps_tabs = matches!(named, Named::Raw | Named::Short);
        let tabs = self.style.tabs.unwrap_or(if keeps_tabs { 0 } else { 8 });
        let is_blank = |line: &&[u8]| line.trim_ascii().is_empty();
        let lines = message.lines().skip_while(is_blank);
        let mut lines: Vec<&[u8]> = match named {
            Named::Short => lines.take_while(|line| !is_blank(line)).collect(),
            _ => lines.collect(),
        };
        while lines.last().is_some_and(is_blank) {
            lines.pop();
        }
        let mut out = BString::default();
        for (i, line) in lines.into_iter().enumerate() {
            out.push_str(if i == 0 { "\n    " } else { "    " });
            let line = line.trim_ascii_end().as_bstr();
            let parts = if tabs == 0 { vec![(0, line)] } else { text::between_tabs(line, tabs) };
            for (spaces, part) in parts {
                out.extend(std::iter::repeat_n(b' ', spaces));
                out.push_str(self.marked(part, |searched| &searched.message)?);
            }
            out.push(b'\n');
        }
        Ok(out)
    }

    /// A line that says what comes next, in the colour of commits.
    pub fn heading(&self, text: &str) -> String {
        format!("{}\n", if self.style.colour { painted(text, &self.colours.commit) } else { text.to_owned() })
    }

    /// An annotated tag, as `show` writes it before what it is for. As in Git, its text is written as it is.
    pub fn tag(&self, tag: &Tag) -> BString {
        let mut out = BString::from(self.heading(&format!("tag {}", tag.name)));
        if let Some(tagger) = &tag.tagger {
            let who = [&tagger.name[..], b" <", &tagger.email, b">\n"].concat();
            let date = self.date(tagger, &self.style.dates);
            match &self.style.format {
                Format::Named(Named::Oneline) => {}
                Format::Named(Named::Email | Named::Mboxrd) => out.push_str(self.sender(tagger, false, true)),
                Format::Named(Named::Fuller) => {
                    out.push_str([b"Tagger:     ", &who[..], b"TaggerDate: ", date.as_bytes(), b"\n"].concat());
                }
                Format::Named(Named::Medium) => {
                    out.push_str([b"Tagger: ", &who[..], b"Date:   ", date.as_bytes(), b"\n"].concat());
                }
                _ => out.push_str([b"Tagger: ", &who[..]].concat()),
            }
        }
        if let Some(message) = &tag.message {
            out.push(b'\n');
            out.push_str(message);
        }
        out
    }

    /// The lines `From` and `Date` of a mail. If `encodes`, other characters than ASCII are encoded, and unless the name `is_kept`,
    /// it is changed to the encoding for the output first.
    fn sender(&self, person: &Person, encodes: bool, is_kept: bool) -> BString {
        let name = person.name.as_bstr();
        let mut from = BString::from("From: ");
        if encodes && is_special(name) {
            let name = if is_kept { name.into() } else { self.encoded(name.into()) };
            let word = encoded_word(name.as_ref(), self.charset(), from.len(), true);
            from.push_str(word);
        } else if name.iter().any(|c| b"()<>[]:;@\\,.\"".contains(c)) {
            from.push(b'"');
            from.push_str(name.replace("\\", "\\\\").replace("\"", "\\\""));
            from.push(b'"');
        } else {
            from = folded("From: ", name);
        }
        let line = from.len() - from.rfind_byte(b'\n').map_or(0, |at| at + 1);
        from.push_str(if line + person.email.len() + 3 > 78 { "\n <" } else { " <" });
        from.push_str(&person.email);
        from.push_str(format!(">\nDate: {}\n", self.date(person, &DateFormat::RFC)));
        from
    }

    /// `id` is for the first line, which makes it a file with mails. Without it, there is no such line, and no `[PATCH]`.
    fn mail(&self, named: Named, id: Option<ObjectId>, stored: &Stored) -> Result<BString> {
        let author = if self.style.mailmap { self.mapped(&stored.author) } else { stored.author.clone() };
        let mut out = BString::default();
        if let Some(id) = id {
            out.push_str(format!("From {id} Mon Sep 17 00:00:00 2001\n"));
            out.push_str(if self.style.show_signature { self.signature(id) } else { String::new() });
        }
        out.push_str(self.sender(&author, self.style.encodes_mails, stored.is_kept));

        let (subject, body) = split_subject(stored.message.as_bstr());
        let start = if id.is_some() { "Subject: [PATCH] " } else { "Subject: " };
        out.push_str(match () {
            _ if subject.is_empty() => start.trim_end().into(),
            _ if self.style.encodes_mails && is_special(subject.as_bstr()) => {
                let subject = if stored.is_kept { subject } else { self.encoded(subject) };
                format!("{start}{}", encoded_word(subject.as_ref(), self.charset(), start.len(), false)).into()
            }
            _ => folded(start, subject.as_bstr()),
        });
        out.push(b'\n');
        if !stored.message.is_ascii() {
            out.push_str(format!(
                "MIME-Version: 1.0\nContent-Type: text/plain; charset={}\nContent-Transfer-Encoding: 8bit\n",
                self.charset()
            ));
        }
        out.push(b'\n');
        for line in body.trim_ascii_end().lines() {
            let is_from = named == Named::Mboxrd && line.trim_start_with(|c| c == '>').starts_with(b"From ");
            out.push_str(if is_from { ">" } else { "" });
            out.push_str(self.marked(line.trim_ascii_end().as_bstr(), |searched| &searched.message)?);
            out.push(b'\n');
        }
        let notes = id.map_or(Ok(BString::default()), |id| self.notes_text(id))?;
        if !notes.is_empty() {
            out.push_str("---\n");
            out.push_str(notes);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<Format> {
        let alias = |name: &str| {
            [("mine", "%h %s"), ("a", "b"), ("b", "a"), ("oneline", "%s")]
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        };
        Format::parse(text, &alias).ok()
    }

    #[test]
    fn names_can_be_shortened_and_come_before_settings() {
        for (text, named) in [
            ("oneline", Named::Oneline),
            ("o", Named::Oneline),
            ("full", Named::Full),
            ("fulle", Named::Fuller),
            ("MEDIUM", Named::Medium),
            ("m", Named::Medium),
            ("s", Named::Short),
        ] {
            assert_eq!(parse(text), Some(Format::Named(named)), "{text}");
        }
        let custom = |text: &str, ends_lines| Some(Format::Custom { text: text.into(), ends_lines });
        assert_eq!(parse("mine"), custom("%h %s", true));
        assert_eq!(parse("format:%s"), custom("%s", false));
        assert_eq!(parse("tformat:x"), custom("x", true));
        assert_eq!(parse("reference"), Some(Format::Reference));
        for wrong in ["a", "nosuch", "t"] {
            assert_eq!(parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn notes_are_needed_for_one_placeholder() {
        for (text, needs) in
            [("%h%N", true), ("%+N", true), ("%%%N", true), ("%%N", false), ("N%an%%", false), ("", false)]
        {
            assert_eq!(has_notes(text), needs, "{text}");
        }
        for (text, needs) in
            [("%h%d", true), ("%-D", true), ("%(decorate:prefix=)", true), ("%%d%h", false), ("%ad", false)]
        {
            assert_eq!(has_labels(text), needs, "{text}");
        }
    }

    #[test]
    fn a_subject_is_the_first_paragraph() {
        let split = |text: &str| {
            let (subject, body) = split_subject(text.into());
            (subject.to_string(), body.to_string())
        };
        assert_eq!(
            split("A subject\nthat goes on\n  and on\n\nBody\n"),
            ("A subject that goes on   and on".into(), "Body\n".into())
        );
        assert_eq!(split("\n\n  x\n\n\n\ny\n"), ("  x".into(), "y\n".into()));
        assert_eq!(split(""), (String::new(), String::new()));
    }

    #[test]
    fn a_subject_as_a_file_name() {
        assert_eq!(file_name("fix: the end [x] (y): a/b..c, d.\n".into()), "fix-the-end-x-y-a-b.c-d");
        assert_eq!(file_name("\nside: \u{fc}n\n".into()), "side-n");
        assert_eq!(file_name("".into()), "");
    }

    #[test]
    fn long_lines_of_a_mail_are_folded() {
        let line = folded("Subject: ", "word ".repeat(30).as_str().into());
        assert!(line.lines().all(|line| line.len() <= 78), "{line}");
        let coded = encoded_word("\u{e4}".repeat(60).as_str().into(), "UTF-8", 9, false);
        assert!(
            coded
                .split('\n')
                .all(|line| line.len() <= 76 && line.trim().starts_with("=?UTF-8?q?") && line.ends_with("?=")),
            "{coded}"
        );
    }
}
