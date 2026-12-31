//! Terminal output helpers. Colour is stripped automatically when not writing to a terminal
//! (and honours `NO_COLOR`), courtesy of `anstream`.

use std::sync::atomic::{AtomicBool, Ordering};

use anstyle::{AnsiColor, Style};

static QUIET: AtomicBool = AtomicBool::new(false);

/// `-q`: [`say!`] prints nothing from now on. Warnings, and what goes wrong, are printed always.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// `println!` for what `-q` leaves out.
macro_rules! say {
    ($($arg:tt)*) => {
        if !$crate::ui::is_quiet() {
            anstream::println!($($arg)*);
        }
    };
}
pub(crate) use say;

fn paint(style: Style, s: &str) -> String {
    format!("{style}{s}{style:#}")
}

pub fn green(s: &str) -> String {
    paint(Style::new().fg_color(Some(AnsiColor::Green.into())), s)
}
pub fn red(s: &str) -> String {
    paint(Style::new().fg_color(Some(AnsiColor::Red.into())), s)
}
pub fn yellow(s: &str) -> String {
    paint(Style::new().fg_color(Some(AnsiColor::Yellow.into())), s)
}
pub fn cyan(s: &str) -> String {
    paint(Style::new().fg_color(Some(AnsiColor::Cyan.into())), s)
}
pub fn bold(s: &str) -> String {
    paint(Style::new().bold(), s)
}
pub fn dim(s: &str) -> String {
    paint(Style::new().dimmed(), s)
}

/// Print `bytes` as they are, for programs. A Windows console only takes text: there, what isn't text is replaced. It also may not know
/// the escape codes for colours, which `anstream` takes care of.
pub fn raw(bytes: &[u8]) -> std::io::Result<()> {
    use std::io::{IsTerminal, Write};
    let mut out = std::io::stdout().lock();
    if cfg!(windows) && out.is_terminal() {
        return anstream::AutoStream::always(out).write_all(String::from_utf8_lossy(bytes).as_bytes());
    }
    out.write_all(bytes)
}

static PRINTED_JSON: AtomicBool = AtomicBool::new(false);

pub fn has_printed_json() -> bool {
    PRINTED_JSON.load(Ordering::Relaxed)
}

/// Does the output have colours if nothing else is asked for? It is a terminal then, and `NO_COLOR` isn't set.
pub fn has_colours() -> bool {
    anstream::AutoStream::choice(&std::io::stdout()) != anstream::ColorChoice::Never
}

/// Print `bytes` for a command that only reads. If nobody reads them any more, as in `veyra log | head -1`, that's the end, and no
/// error. (A command that changes something has to go on to the end.)
pub fn out(bytes: &[u8]) -> anyhow::Result<()> {
    match raw(bytes) {
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        result => Ok(result?),
    }
}

/// Print a value as pretty JSON.
pub fn json(value: &serde_json::Value) {
    PRINTED_JSON.store(true, Ordering::Relaxed);
    anstream::println!("{}", serde_json::to_string_pretty(value).unwrap_or_default());
}

/// A warning on stderr.
pub fn warn(msg: &str) {
    anstream::eprintln!("{} {msg}", yellow("warning:"));
}

/// A hint on stderr.
pub fn hint(msg: &str) {
    anstream::eprintln!("{} {msg}", dim("hint:"));
}

/// Colourise a rendered unified diff.
pub fn colour_diff(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let styled = if body.starts_with("diff --git")
            || body.starts_with("index ")
            || body.starts_with("--- ")
            || body.starts_with("+++ ")
            || body.starts_with("new file mode")
            || body.starts_with("deleted file mode")
            || body.starts_with("old mode")
            || body.starts_with("new mode")
        {
            bold(body)
        } else if body.starts_with("@@") {
            cyan(body)
        } else if body.starts_with('+') {
            green(body)
        } else if body.starts_with('-') {
            red(body)
        } else {
            body.to_owned()
        };
        out.push_str(&styled);
        out.push_str(nl);
    }
    out
}
