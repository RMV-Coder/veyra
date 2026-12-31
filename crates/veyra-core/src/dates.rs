//! Dates as Git writes them (`--date=<format>`) and as it reads them (`--since=<date>`).
//!
//! The rules come from Git's documentation and from watching what it does, see the tests.

use anyhow::{Result, bail};
use jiff::civil::{Date, DateTime, date};
use jiff::fmt::strtime::{BrokenDownTime, Config};
use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, Zoned};

/// A way to write dates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DateFormat {
    style: Style,
    /// In the time zone of this computer, instead of the one where the commit was made.
    is_local: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Style {
    #[default]
    Git,
    Iso,
    IsoStrict,
    Rfc,
    Short,
    Raw,
    Unix,
    Human,
    Relative,
    /// `format:`, with what strftime(3) understands.
    Custom(String),
}

impl DateFormat {
    pub const ISO: DateFormat = DateFormat::new(Style::Iso);
    pub const ISO_STRICT: DateFormat = DateFormat::new(Style::IsoStrict);
    pub const RFC: DateFormat = DateFormat::new(Style::Rfc);
    pub const SHORT: DateFormat = DateFormat::new(Style::Short);
    pub const UNIX: DateFormat = DateFormat::new(Style::Unix);
    pub const HUMAN: DateFormat = DateFormat::new(Style::Human);
    pub const RELATIVE: DateFormat = DateFormat::new(Style::Relative);

    const fn new(style: Style) -> DateFormat {
        DateFormat { style, is_local: false }
    }

    /// `text` is what `--date` or `log.date` say. `auto:<format>` counts only `on_a_terminal`.
    pub fn parse(text: &str, on_a_terminal: bool) -> Result<DateFormat> {
        if let Some(text) = text.strip_prefix("auto:") {
            return if on_a_terminal { DateFormat::parse(text, true) } else { Ok(DateFormat::default()) };
        }
        for (prefix, is_local) in [("format:", false), ("format-local:", true)] {
            if let Some(text) = text.strip_prefix(prefix) {
                return Ok(DateFormat { style: Style::Custom(text.to_owned()), is_local });
            }
        }
        let (name, is_local) = match text.strip_suffix("-local") {
            Some(name) if name != "local" => (name, true),
            _ => (text, text == "local"),
        };
        let style = match name {
            "default" | "local" => Style::Git,
            "iso" | "iso8601" => Style::Iso,
            "iso-strict" | "iso8601-strict" => Style::IsoStrict,
            "rfc" | "rfc2822" => Style::Rfc,
            "short" => Style::Short,
            "raw" => Style::Raw,
            "unix" => Style::Unix,
            "human" => Style::Human,
            "relative" => Style::Relative,
            _ => bail!(
                "'{text}' is not a date format\n  hint: there are default, iso, iso-strict, rfc, short, raw, unix, human, relative, \
                 local, format:<strftime>, and each of them with -local after it"
            ),
        };
        Ok(DateFormat { style, is_local })
    }

    /// Is it still `relative`, or another format that `--relative-date` doesn't change?
    pub fn is_default(&self) -> bool {
        *self == DateFormat::default()
    }

    /// The time `seconds` after 1970, in a time zone that is `offset` seconds east. `now` is the time as well.
    pub fn format(&self, seconds: i64, offset: i32, now: i64) -> String {
        let zone = TimeZone::system();
        self.format_in(&zone, seconds, offset, now)
    }

    fn format_in(&self, here: &TimeZone, seconds: i64, offset: i32, now: i64) -> String {
        let there = Offset::from_seconds(offset).unwrap_or(Offset::UTC).to_time_zone();
        let zone = if self.is_local { here.clone() } else { there };
        let Ok(time) = Timestamp::from_second(seconds).map(|time| time.to_zoned(zone)) else {
            return seconds.to_string();
        };
        let simple = |format: &str| time.strftime(format).to_string();
        match &self.style {
            Style::Git if self.is_local => simple("%a %b %-d %H:%M:%S %Y"),
            Style::Git => simple("%a %b %-d %H:%M:%S %Y %z"),
            Style::Iso => simple("%Y-%m-%d %H:%M:%S %z"),
            Style::IsoStrict if time.offset().is_zero() => simple("%Y-%m-%dT%H:%M:%SZ"),
            Style::IsoStrict => simple("%Y-%m-%dT%H:%M:%S%:z"),
            Style::Rfc => simple("%a, %-d %b %Y %H:%M:%S %z"),
            Style::Short => simple("%Y-%m-%d"),
            Style::Raw => simple("%s %z"),
            Style::Unix => seconds.to_string(),
            Style::Human => human(&time, now, here),
            Style::Relative => relative(seconds, now),
            Style::Custom(format) => custom(format, &time, self.is_local),
        }
    }
}

/// What isn't known after a `%` stays as it is. Without `is_local`, the time zone has no name.
fn custom(format: &str, time: &Zoned, is_local: bool) -> String {
    let format = in_plain_parts(format, is_local);
    let mut text = String::new();
    let config = Config::new().lenient(true);
    match BrokenDownTime::from(time).format_with_config(&config, &format, &mut text) {
        Ok(()) => text,
        Err(_) => format,
    }
}

/// `format` with the parts in place of those that stand for several, and without `%Z` unless `has_zone_names`. (In `%%Z`, there
/// is none.)
fn in_plain_parts(format: &str, has_zone_names: bool) -> String {
    let mut out = String::with_capacity(format.len());
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        match (c, c == '%') {
            (_, true) => match chars.next() {
                Some('Z') if !has_zone_names => {}
                Some('c') => out.push_str("%a %b %e %H:%M:%S %Y"),
                Some('r') => out.push_str("%I:%M:%S %p"),
                Some('x') => out.push_str("%m/%d/%y"),
                Some('X') => out.push_str("%H:%M:%S"),
                Some(next) => out.extend(['%', next]),
                None => out.push('%'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// `3 hours ago`, `1 year, 2 months ago`.
pub fn relative(seconds: i64, now: i64) -> String {
    let count = |n: i64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let age = now.saturating_sub(seconds);
    // Each step rounds what the one before came to.
    let minutes = (age + 30) / 60;
    let hours = (minutes + 30) / 60;
    let days = (hours + 12) / 24;
    let text = match () {
        _ if age < 0 => return "in the future".into(),
        _ if age < 90 => count(age, "second"),
        _ if minutes < 90 => count(minutes, "minute"),
        _ if hours < 36 => count(hours, "hour"),
        _ if days < 14 => count(days, "day"),
        _ if days < 70 => count((days + 3) / 7, "week"),
        _ if days < 365 => count((days + 15) / 30, "month"),
        _ if days < 5 * 365 => {
            // The nearest month, if all have the same length.
            let months = (days * 24 + 365) / 730;
            match (months / 12, months % 12) {
                (years, 0) => count(years, "year"),
                (years, months) => format!("{}, {}", count(years, "year"), count(months, "month")),
            }
        }
        _ => count((days + 183) / 365, "year"),
    };
    text + " ago"
}

/// The less there is to say, the closer it is: the time zone, the day and the year are only there if they aren't those of now.
fn human(time: &Zoned, now: i64, here: &TimeZone) -> String {
    let Ok(now_here) = Timestamp::from_second(now).map(|now| now.to_zoned(here.clone())) else {
        return time.strftime("%b %-d %Y").to_string();
    };
    let is_this_month = (time.year(), time.month()) == (now_here.year(), now_here.month());
    match now_here.day() - time.day() {
        _ if time.year() != now_here.year() => time.strftime("%b %-d %Y"),
        0 if is_this_month => return relative(time.timestamp().as_second(), now),
        1..5 if is_this_month => {
            let is_same_zone = time.offset() == here.to_offset(time.timestamp());
            time.strftime(if is_same_zone { "%a %H:%M" } else { "%a %H:%M %z" })
        }
        _ => time.strftime("%a %b %-d %H:%M"),
    }
    .to_string()
}

/// The time that `text` stands for, in seconds since 1970: `2026-01-31`, `2026-01-31 10:00 +0800`, `2 weeks ago`,
/// `yesterday noon`, `last friday`, `1767225600`. As in Git, words that mean nothing are left out, and without any that do,
/// it is now. What is missing is as it is now: `2026-01-31` is that day at this time.
pub fn parse(text: &str) -> i64 {
    parse_in(&TimeZone::system(), text, crate::time::now_seconds())
}

/// The first number that is a year and not a time since 1970, and the last that is a time.
const EPOCH_TIMES: std::ops::Range<i64> = 100_000_000..4_102_444_800;

fn parse_in(zone: &TimeZone, text: &str, now: i64) -> i64 {
    let Ok(start) = Timestamp::from_second(now).map(|now| now.to_zoned(zone.clone()).datetime()) else { return now };
    // As in Git, a date with a time of day says it all: `yesterday` beside it doesn't count, and only then a time zone does.
    let read = |is_exact| Reader::new(text, zone, start, is_exact).read();
    read(true).or_else(|| read(false)).unwrap_or(now).max(0)
}

struct Reader<'a> {
    /// What isn't read yet.
    rest: &'a str,
    zone: &'a TimeZone,
    now: DateTime,
    /// A day, so that it can be one like February 31, that `at` puts right.
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    seconds: i64,
    /// Did `text` say what time it is?
    has_time: bool,
    offset: Option<i32>,
    /// A number whose meaning depends on what comes after it.
    number: Option<i64>,
    /// Only a date and a time of day count, and nothing that depends on now.
    is_exact: bool,
}

impl<'a> Reader<'a> {
    fn new(text: &'a str, zone: &'a TimeZone, now: DateTime, is_exact: bool) -> Self {
        let seconds = i64::from(now.hour()) * 3600 + i64::from(now.minute()) * 60 + i64::from(now.second());
        Reader {
            rest: text,
            zone,
            now,
            year: None,
            month: None,
            day: None,
            seconds,
            has_time: false,
            offset: None,
            number: None,
            is_exact,
        }
    }

    /// `None` if that's a time that a computer can't have, or if `is_exact` and something is missing.
    fn read(mut self) -> Option<i64> {
        while let Some(first) = self.rest.chars().next() {
            if first.is_ascii_digit() {
                if let Some(time) = self.epoch_time() {
                    return Some(time);
                }
                if !(self.compact_date() || self.date() || self.time()) {
                    self.single_number();
                }
            } else if first.is_alphabetic() {
                let word = self.take(|c| c.is_alphabetic());
                // In `5days2hours`, only the second one is a unit.
                if !self.rest.starts_with(|c: char| c.is_ascii_digit()) || word.eq_ignore_ascii_case("t") {
                    if word.eq_ignore_ascii_case("never") && !self.is_exact {
                        return Some(0);
                    }
                    self.word(&word.to_ascii_lowercase());
                }
            } else {
                self.rest = &self.rest[first.len_utf8()..];
                if matches!(first, '+' | '-') {
                    self.offset_after(first);
                }
            }
        }
        self.settle_number();
        if self.is_exact && !(self.has_date() && self.has_time) {
            return None;
        }
        let time = self.at();
        match self.offset {
            Some(offset) => Some(time.to_zoned(TimeZone::UTC).ok()?.timestamp().as_second() - i64::from(offset)),
            None => Some(time.to_zoned(self.zone.clone()).ok()?.timestamp().as_second()),
        }
    }

    fn take(&mut self, belongs: impl Fn(char) -> bool) -> &'a str {
        let end = self.rest.find(|c| !belongs(c)).unwrap_or(self.rest.len());
        let (taken, rest) = self.rest.split_at(end);
        self.rest = rest;
        taken
    }

    /// The numbers at the start of `rest`, with one and the same of `separators` between them, `count` at most. Returns them
    /// with the separator and what comes after them.
    fn numbers(&self, separators: &[char], count: usize) -> Option<(Vec<&'a str>, char, &'a str)> {
        let digits = |text: &'a str| text.split_at(text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len()));
        let (first, mut rest) = digits(self.rest);
        let separator = rest.chars().next().filter(|c| separators.contains(c))?;
        let mut numbers = vec![first];
        while numbers.len() < count
            && let Some(after) = rest.strip_prefix(separator)
            && let (number, after) = digits(after)
            && !number.is_empty()
        {
            numbers.push(number);
            rest = after;
        }
        (numbers.len() > 1).then_some((numbers, separator, rest))
    }

    /// `1767225600`
    fn epoch_time(&self) -> Option<i64> {
        let digits = self.rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
        digits.parse().ok().filter(|time| digits.len() >= 9 && EPOCH_TIMES.contains(time))
    }

    /// `20260131T1000` and `20260131 100000`, and in `2026-01-31T10` or `2026-01-31 100000` what is after the date.
    fn compact_date(&mut self) -> bool {
        let digits = self.rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
        let part = |text: &str, from: usize| text.get(from..from + 2).and_then(|part| part.parse::<i64>().ok());
        let time = |text: &str| -> Option<i64> {
            let (hour, minute, second) = (part(text, 0)?, part(text, 2).unwrap_or(0), part(text, 4).unwrap_or(0));
            (matches!(text.len(), 2 | 4 | 6) && hour <= 24 && minute < 60 && second <= 60)
                .then_some(hour * 3600 + minute * 60 + second)
        };
        if digits.len() == 6
            && self.has_date()
            && !self.has_time
            && let Some(seconds) = time(digits)
        {
            (self.seconds, self.has_time) = (seconds, true);
            self.rest = &self.rest[digits.len()..];
            return true;
        }
        if digits.len() != 8 {
            return false;
        }
        let after = &self.rest[8..];
        let clock = after.trim_start_matches(' ');
        let clock = clock.strip_prefix(['T', 't']).unwrap_or(clock);
        let clock_digits = clock.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
        let has_t = clock.len() < after.trim_start_matches(' ').len();
        let (Some(year), Some(month), Some(day)) = (digits[..4].parse().ok(), part(digits, 4), part(digits, 6)) else {
            return false;
        };
        let Some(seconds) = time(clock_digits).filter(|_| has_t || clock_digits.len() == 6) else { return false };
        if !self.set_date(year, month, day) {
            return false;
        }
        (self.seconds, self.has_time) = (seconds, true);
        self.rest = &clock[clock_digits.len()..];
        true
    }

    /// `2026-01-31`, `1/31/2026`, `31.1.2026`, `1/31`
    fn date(&mut self) -> bool {
        let Some((numbers, separator, rest)) = self.numbers(&['-', '/', '.'], 3) else { return false };
        let numbers: Vec<i64> = numbers.iter().map(|n| n.parse().unwrap_or(i64::MAX)).collect();
        let is_set = match numbers[..] {
            [year, a, b] if year > 70 => self.set_date(year, a, b) || self.set_date(year, b, a),
            [a, b, ..] => {
                let year = numbers.get(2).copied();
                let month_first = |reader: &mut Self| reader.set_past_date(year, a, b);
                let day_first = |reader: &mut Self| reader.set_past_date(year, b, a);
                match separator {
                    '.' => day_first(self) || month_first(self),
                    _ => month_first(self) || day_first(self),
                }
            }
            _ => false,
        };
        if is_set {
            self.rest = rest;
        }
        is_set
    }

    fn set_date(&mut self, year: i64, month: i64, day: i64) -> bool {
        let Some(year) = full_year(year).filter(|_| (1..=12).contains(&month) && (1..=31).contains(&day)) else {
            return false;
        };
        (self.year, self.month, self.day) = (Some(year), Some(month), Some(day));
        true
    }

    /// If it could be the other way round, a date that is ten days ahead or more is taken for that.
    fn set_past_date(&mut self, year: Option<i64>, month: i64, day: i64) -> bool {
        let before = (self.year, self.month, self.day);
        if !self.set_date(year.unwrap_or_else(|| self.now.year().into()), month, day) {
            return false;
        }
        let days_ahead = self.date_at().since(self.now.date()).map_or(i32::MAX, |span| span.get_days());
        let is_past = days_ahead < 10;
        if !is_past {
            (self.year, self.month, self.day) = before;
        } else if self.is_exact && year.is_none() {
            self.year = before.0;
        }
        is_past
    }

    /// `10:00`, `10:00:59.123`
    fn time(&mut self) -> bool {
        let Some((numbers, _, rest)) = self.numbers(&[':'], 3) else { return false };
        let numbers: Vec<i64> = numbers.iter().map(|n| n.parse().unwrap_or(i64::MAX)).collect();
        let (hour, minute, second) = (numbers[0], numbers[1], numbers.get(2).copied().unwrap_or(0));
        if hour > 24 || minute > 59 || second > 60 {
            return false;
        }
        (self.seconds, self.has_time) = (hour * 3600 + minute * 60 + second, true);
        self.rest = rest;
        if let Some(fraction) = rest.strip_prefix('.').filter(|_| numbers.len() == 3) {
            self.rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
        }
        true
    }

    fn single_number(&mut self) {
        let digits = self.take(|c| c.is_ascii_digit());
        // `007` isn't a number of something.
        if digits.len() > 2 && digits.starts_with('0') {
            return;
        }
        self.settle_number();
        self.number = digits.parse().ok().filter(|n| *n > 0);
        if self.is_exact {
            // `26` could be anything, but `2026`, `99` and `07` are years.
            let looks_like_year = digits.len() == 4 || digits.len() == 2 && (digits.starts_with('0') || digits >= "70");
            let year = self.year;
            self.settle_number();
            self.year = if looks_like_year { self.year } else { year };
        }
    }

    /// The number that came before has no unit, so it's a day, a month or a year.
    fn settle_number(&mut self) {
        match self.number.take() {
            Some(n @ 1..=31) if self.day.is_none() => self.day = Some(n),
            Some(n @ 1..=12) if self.month.is_none() => self.month = Some(n),
            Some(n) if self.year.is_none() => self.year = full_year(n),
            _ => {}
        }
    }

    /// What comes after `+` or `-`: `0800`, `08:00`, `08`.
    fn offset_after(&mut self, sign: char) {
        if !self.rest.starts_with(|c: char| c.is_ascii_digit()) {
            return;
        }
        self.settle_number();
        if !self.is_exact || self.offset.is_some() {
            return;
        }
        let digits = |text: &'a str| text.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
        let first = digits(self.rest);
        let (hours, minutes, length) = match first.len() {
            // (In `2-jan-2026`, it's the year.)
            4 if self.year.is_none() && first.parse().is_ok_and(|year| full_year(year).is_some()) => return,
            4 => (&first[..2], &first[2..], 4),
            2 => match self.rest[2..].strip_prefix(':').map(digits) {
                Some(minutes) if minutes.len() == 2 => (first, minutes, 5),
                _ => (first, "0", 2),
            },
            _ => return,
        };
        let (Ok(hours), Ok(minutes)) = (hours.parse::<i32>(), minutes.parse::<i32>()) else { return };
        if hours < 24 && minutes < 60 {
            let offset = hours * 3600 + minutes * 60;
            self.offset = Some(if sign == '-' { -offset } else { offset });
            self.rest = &self.rest[length..];
        }
    }

    fn has_date(&self) -> bool {
        self.year.is_some() && self.month.is_some() && self.day.is_some()
    }

    fn word(&mut self, word: &str) {
        const NUMBERS: &[&str] = &["last", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
        const MONTHS: &[&str] = &[
            "january",
            "february",
            "march",
            "april",
            "may",
            "june",
            "july",
            "august",
            "september",
            "october",
            "november",
            "december",
        ];
        const DAYS: &[&str] = &["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];
        let position = |names: &[&str]| names.iter().position(|name| word.len() >= 3 && name.starts_with(word));
        // `mondays`, but not `mons`, and not `januarys` either.
        let day = position(DAYS).or_else(|| DAYS.iter().position(|day| word.strip_suffix('s') == Some(*day)));

        if self.is_exact {
            self.exact_word(word, position(MONTHS));
        } else if let Some(n) = NUMBERS.iter().position(|number| *number == word).or((word == "one").then_some(0)) {
            self.settle_number();
            self.number = Some(n as i64 + 1);
        } else if let Some(seconds) = match word {
            "second" | "seconds" => Some(1),
            "minute" | "minutes" => Some(60),
            "hour" | "hours" => Some(3600),
            "day" | "days" => Some(24 * 3600),
            "week" | "weeks" => Some(7 * 24 * 3600),
            _ => None,
        } {
            if let Some(n) = self.number.take() {
                self.go_back(n.saturating_mul(seconds));
            }
        } else if let Some(months) = match word {
            "month" | "months" => Some(1),
            "year" | "years" => Some(12),
            _ => None,
        } {
            if let Some(n) = self.number.take() {
                let date = self.date_at();
                let month = i64::from(date.year()) * 12 + i64::from(date.month()) - 1;
                let month = month.saturating_sub(n.saturating_mul(months)).max(0);
                (self.year, self.month, self.day) = (Some(month / 12), Some(month % 12 + 1), Some(date.day().into()));
                self.fix_date();
            }
        } else if word == "yesterday" {
            self.number = None;
            self.go_back(24 * 3600);
        } else if word == "now" {
            self.number = None;
        } else if let Some(hour) = match word {
            "midnight" => Some(0),
            "noon" => Some(12),
            "tea" => Some(17),
            _ => None,
        } {
            // If it isn't that time yet, it's the day before.
            self.settle_number();
            if self.seconds < hour * 3600 {
                self.go_back(24 * 3600);
            }
            (self.seconds, self.has_time) = (hour * 3600, true);
        } else if word == "am" || word == "pm" {
            if let Some(hour) = self.number.take() {
                self.seconds = hour * 3600;
            }
            self.seconds = self.seconds % (12 * 3600) + if word == "pm" { 12 * 3600 } else { 0 };
            self.has_time = true;
        } else if let Some(month) = position(MONTHS) {
            self.month = Some(month as i64 + 1);
        } else if let Some(day) = day {
            if let Some(n) = self.number.take() {
                let today = self.date_at().weekday().to_sunday_zero_offset();
                let days = (i64::from(today) - day as i64).rem_euclid(7);
                let days = if days == 0 { 7 } else { days };
                self.go_back((days + 7 * (n - 1)).saturating_mul(24 * 3600));
            }
        } else if word == "t" && self.has_date() && !self.has_time {
            self.time_after_t();
        }
    }

    /// The words that belong to a date.
    fn exact_word(&mut self, word: &str, month: Option<usize>) {
        if let Some(month) = month {
            self.month = Some(month as i64 + 1);
        } else if (word == "am" || word == "pm") && self.has_time {
            self.seconds = self.seconds % (12 * 3600) + if word == "pm" { 12 * 3600 } else { 0 };
        } else if word == "t" && self.has_date() && !self.has_time {
            self.time_after_t();
        } else if self.offset.is_none() {
            self.offset = offset_of(word);
        }
    }

    /// `10`, `1000` or `100000`, as it comes after `2026-01-31T`.
    fn time_after_t(&mut self) {
        let digits = self.rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
        if !matches!(digits.len(), 2 | 4 | 6) || self.rest[digits.len()..].starts_with(':') {
            return;
        }
        let part = |from: usize| digits.get(from..from + 2).and_then(|part| part.parse::<i64>().ok()).unwrap_or(0);
        if part(0) <= 24 && part(2) < 60 && part(4) <= 60 {
            (self.seconds, self.has_time) = (part(0) * 3600 + part(2) * 60 + part(4), true);
            self.rest = &self.rest[digits.len()..];
        }
    }

    /// The day that is meant so far. A month that is still to come this year is the one of the last year.
    fn date_at(&self) -> Date {
        let month = self.month.unwrap_or_else(|| self.now.month().into());
        let is_ahead = self.month.is_some_and(|month| month > self.now.month().into());
        let year = self.year.unwrap_or_else(|| i64::from(self.now.year()) - i64::from(is_ahead));
        let day = self.day.unwrap_or_else(|| self.now.day().into());
        let first = date(year.clamp(0, 9000) as i16, month.clamp(1, 12) as i8, 1);
        // February 31 is March 3, or March 2 in a leap year.
        first.saturating_add(jiff::Span::new().days(day - 1))
    }

    fn at(&self) -> DateTime {
        self.date_at().at(0, 0, 0, 0).saturating_add(jiff::Span::new().seconds(self.seconds))
    }

    fn fix_date(&mut self) {
        let date = self.date_at();
        (self.year, self.month, self.day) =
            (Some(date.year().into()), Some(date.month().into()), Some(date.day().into()));
    }

    fn go_back(&mut self, seconds: i64) {
        // Longer than there is a calendar.
        let span = jiff::Span::new().seconds(seconds.clamp(0, 9000 * 366 * 86400));
        let time = self.at().saturating_sub(span);
        let date = time.date();
        (self.year, self.month, self.day) =
            (Some(date.year().into()), Some(date.month().into()), Some(date.day().into()));
        self.seconds = i64::from(time.hour()) * 3600 + i64::from(time.minute()) * 60 + i64::from(time.second());
    }
}

/// `2026`, `26` and `99`. Git knows no years before 1970.
fn full_year(year: i64) -> Option<i64> {
    match year {
        1970..=2099 => Some(year),
        70..=99 => Some(1900 + year),
        0..=37 => Some(2000 + year),
        _ => None,
    }
}

/// How many seconds the time zone `name` is east of UTC, for the names that Git knows. (It has no others, as many mean
/// different zones in different countries.)
fn offset_of(name: &str) -> Option<i32> {
    Some(
        3600 * match name {
            "z" | "utc" | "gmt" | "wet" => 0,
            "bst" | "cet" | "met" | "mewt" | "fwt" => 1,
            "mest" | "cest" | "mesz" | "fst" | "eet" => 2,
            "eest" => 3,
            "wast" => 7,
            "wadt" | "cct" => 8,
            "jst" => 9,
            "east" | "gst" => 10,
            "eadt" => 11,
            "nzt" | "nzst" | "idle" => 12,
            "nzdt" => 13,
            "wat" => -1,
            "adt" => -2,
            "ast" => -3,
            "edt" => -4,
            "est" | "cdt" => -5,
            "cst" | "mdt" => -6,
            "mst" | "pdt" => -7,
            "pst" | "ydt" => -8,
            "yst" | "hdt" => -9,
            "hst" | "cat" => -10,
            "nt" => -11,
            "idlw" => -12,
            _ => return None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// +0800, without the rules of a real place.
    fn here() -> TimeZone {
        Offset::constant(8).to_time_zone()
    }

    fn at(text: &str) -> i64 {
        let time: DateTime = text.replace(' ', "T").parse().unwrap();
        time.to_zoned(here()).unwrap().timestamp().as_second()
    }

    /// `dates.txt` has what `git rev-parse --since=<text>` said, at several times.
    #[test]
    fn dates_are_read_like_git() {
        let mut now = 0;
        let mut wrong = Vec::new();
        let mut count = 0;
        for line in include_str!("testdata/dates.txt").lines() {
            if let Some(time) = line.strip_prefix("# ") {
                now = at(time);
                continue;
            }
            let (text, expected) = line.rsplit_once(" = ").unwrap();
            let expected = match expected {
                "now" => now,
                time if time.contains(' ') => at(time),
                seconds => seconds.parse().unwrap(),
            };
            let found = parse_in(&here(), text, now);
            count += 1;
            if found != expected {
                let shown = |time| DateFormat::ISO.format_in(&here(), time, 8 * 3600, now);
                wrong.push(format!("{text}: {} instead of {} (now: {})", shown(found), shown(expected), shown(now)));
            }
        }
        assert!(wrong.is_empty(), "{} of {count}:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn dates_out_of_the_calendar_do_no_harm() {
        let now = at("2026-03-31 08:30:15");
        for text in ["100 years ago", "99999999999999999999 days ago", "9999999 years ago", "99999999 weeks ago"] {
            assert!(parse_in(&here(), text, now) <= now, "{text}");
        }
        assert_eq!(parse_in(&here(), "100 years ago", now), 0);
        assert_eq!(parse_in(&here(), "é ü 日本 2 days ago 日", now), now - 2 * 86400);
    }

    #[test]
    fn formats_of_dates() {
        let now = at("2026-12-30 19:15:00");
        let offset = -(3 * 3600 + 1800);
        let format = |name: &str| DateFormat::parse(name, false).unwrap().format_in(&here(), 1700003600, offset, now);
        for (name, expected) in [
            ("default", "Tue Nov 14 19:43:20 2023 -0330"),
            ("local", "Wed Nov 15 07:13:20 2023"),
            ("default-local", "Wed Nov 15 07:13:20 2023"),
            ("iso", "2023-11-14 19:43:20 -0330"),
            ("iso8601", "2023-11-14 19:43:20 -0330"),
            ("iso-local", "2023-11-15 07:13:20 +0800"),
            ("iso-strict", "2023-11-14T19:43:20-03:30"),
            ("iso-strict-local", "2023-11-15T07:13:20+08:00"),
            ("rfc", "Tue, 14 Nov 2023 19:43:20 -0330"),
            ("rfc2822-local", "Wed, 15 Nov 2023 07:13:20 +0800"),
            ("short", "2023-11-14"),
            ("short-local", "2023-11-15"),
            ("raw", "1700003600 -0330"),
            ("raw-local", "1700003600 +0800"),
            ("unix", "1700003600"),
            ("human", "Nov 14 2023"),
            ("human-local", "Nov 15 2023"),
            ("relative", "3 years, 2 months ago"),
            ("auto:short", "Tue Nov 14 19:43:20 2023 -0330"),
            ("format:", ""),
            ("format:%Y/%m/%d %H:%M:%S %z|%Z|%s", "2023/11/14 19:43:20 -0330||1700003600"),
            (
                "format:%a %A %b %B %C %d %D %e %F %g %G %h %I %j",
                "Tue Tuesday Nov November 20 14 11/14/23 14 2023-11-14 23 2023 Nov 07 318",
            ),
            ("format:%M %p %r %R %T %u %U %V %w %W %y %%Z", "43 PM 07:43:20 PM 19:43 19:43:20 2 46 46 2 46 23 %Z"),
            ("format:%c|%x|%X", "Tue Nov 14 19:43:20 2023|11/14/23|19:43:20"),
            ("format:%%c|%%%x|%%r|%%%%Z|%R%%%r", "%c|%11/14/23|%r|%%Z|19:43%07:43:20 PM"),
            ("format-local:%H%z", "07+0800"),
        ] {
            assert_eq!(format(name), expected, "{name}");
        }
        let utc = |name: &str| DateFormat::parse(name, true).unwrap().format_in(&here(), 1700032400, 0, now);
        assert_eq!(utc("iso-strict"), "2023-11-15T07:13:20Z");
        assert_eq!(utc("auto:short"), "2023-11-15");
        for name in ["", "xyz", "SHORT", "iso_strict", "format", "local-local", "auto:xyz"] {
            assert!(DateFormat::parse(name, true).is_err(), "{name}");
        }
    }

    #[test]
    fn relative_dates() {
        const DAY: i64 = 86400;
        for (age, expected) in [
            (-1, "in the future"),
            (0, "0 seconds ago"),
            (1, "1 second ago"),
            (89, "89 seconds ago"),
            (90, "2 minutes ago"),
            (5369, "89 minutes ago"),
            (5370, "2 hours ago"),
            (127769, "35 hours ago"),
            (127770, "2 days ago"),
            (13 * DAY, "13 days ago"),
            (14 * DAY, "2 weeks ago"),
            (69 * DAY, "10 weeks ago"),
            (70 * DAY, "2 months ago"),
            (364 * DAY, "12 months ago"),
            (365 * DAY - 43200, "1 year ago"),
            (380 * DAY, "1 year ago"),
            (381 * DAY, "1 year, 1 month ago"),
            (400 * DAY, "1 year, 1 month ago"),
            (700 * DAY, "1 year, 11 months ago"),
            (715 * DAY, "2 years ago"),
            (1824 * DAY, "5 years ago"),
            (2008 * DAY, "6 years ago"),
            (1825 * DAY, "5 years ago"),
            (3294 * DAY, "9 years ago"),
        ] {
            assert_eq!(relative(1_800_000_000 - age, 1_800_000_000), expected, "{age}");
        }
    }

    #[test]
    fn human_dates() {
        let now = at("2026-12-30 19:15:00");
        for (time, offset, expected) in [
            ("2026-12-30 17:18:20", 8, "2 hours ago"),
            ("2026-12-30 19:16:00", 8, "in the future"),
            ("2026-12-29 23:48:20", 8, "Tue 23:48"),
            ("2026-12-29 23:48:20", 0, "Tue 15:48 +0000"),
            ("2026-12-29 23:48:20", 13, "19 hours ago"),
            ("2026-12-26 07:55:00", 8, "Sat 07:55"),
            ("2026-12-25 19:15:00", 8, "Fri Dec 25 19:15"),
            ("2026-12-25 19:15:00", 0, "Fri Dec 25 11:15"),
            ("2026-12-31 23:01:40", 8, "Thu Dec 31 23:01"),
            ("2026-12-31 23:01:40", 13, "Jan 1 2027"),
            ("2026-06-13 19:15:00", 8, "Sat Jun 13 19:15"),
            ("2025-12-31 19:15:00", 8, "Dec 31 2025"),
        ] {
            assert_eq!(DateFormat::HUMAN.format_in(&here(), at(time), offset * 3600, now), expected, "{time}");
        }
        // Another month is far away, even if it's yesterday's.
        let now = at("2026-07-01 00:30:00");
        assert_eq!(DateFormat::HUMAN.format_in(&here(), at("2026-06-30 01:30:00"), 8 * 3600, now), "Tue Jun 30 01:30");
    }
}
