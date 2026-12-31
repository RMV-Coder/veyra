//! `veyra` — version control that understands your code.

mod cli;
mod cmd;
mod editor;
mod explain;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use veyra_core::Repo;

/// Shared state for every command.
pub struct Ctx {
    pub cwd: PathBuf,
    pub json: bool,
    pub yes: bool,
    /// `VEYRA_AGENT=1`: an AI agent is driving; destructive commands need `--yes`.
    pub agent: bool,
    /// The command line, recorded in the operation log.
    pub argv: String,
}

impl Ctx {
    pub fn repo(&self) -> Result<Repo> {
        Repo::discover(&self.cwd)
    }

    /// In agent mode, refuse destructive actions unless `--yes` was given.
    pub fn confirm_destructive(&self, what: &str) -> Result<()> {
        self.confirm(
            &format!("`{what}`"),
            "(it would be checkpointed first, so `veyra undo` could still recover it, except in files that \
             veyra.checkpointExclude leaves out)",
        )
    }

    /// The same for `what`, with another note on what `undo` can do about it.
    pub fn confirm(&self, what: &str, undo: &str) -> Result<()> {
        if self.agent && !self.yes {
            bail!("agent mode (VEYRA_AGENT=1): {what} can discard work; re-run with --yes to confirm\n  {undo}");
        }
        Ok(())
    }
}

/// An error that has already been reported; just exit with a failure status.
#[derive(Debug)]
pub struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(reported)")
    }
}

impl std::error::Error for Reported {}

/// A command line that can't be meant, where the parser doesn't see that. As with its own errors, the exit code is 2.
#[derive(Debug)]
pub struct Usage(pub String);

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Usage {}

fn main() -> ExitCode {
    // clap's derived parser for a CLI this size, plus deep gitoxide call chains, can exceed
    // Windows' 1 MiB main-thread stack in debug builds. Run on a thread with a roomier stack.
    std::thread::Builder::new()
        .name("veyra".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(real_main)
        .expect("failed to start the main thread")
        .join()
        .unwrap_or(ExitCode::FAILURE)
}

fn real_main() -> ExitCode {
    let mut argv: Vec<_> = std::env::args_os().collect();
    cli::expand_log_counts(&mut argv);
    let cli = cli::parse(argv);
    if let Err(err) = apply_settings(&cli.config) {
        anstream::eprintln!("{} {err:#}", ui::red("error:"));
        return ExitCode::FAILURE;
    }
    let cwd = match &cli.dir {
        Some(d) => d.clone(),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let argv = journal_line(std::env::args().skip(1), &cli.config);
    let ctx = Ctx {
        cwd,
        json: cli.json,
        yes: cli.yes,
        agent: std::env::var("VEYRA_AGENT").is_ok_and(|v| !v.is_empty() && v != "0"),
        argv,
    };
    match cmd::run(&ctx, cli.command) {
        Ok(()) => {
            if ctx.json && !ui::has_printed_json() {
                ui::warn("this command has no JSON output, so --json changed nothing");
            }
            ExitCode::SUCCESS
        }
        Err(err) if err.downcast_ref::<Reported>().is_some() => ExitCode::FAILURE,
        Err(err) => {
            let mut msg = format!("{err}");
            // Show the cause chain for errors that come from gitoxide or the OS.
            for cause in err.chain().skip(1) {
                let c = cause.to_string();
                if !msg.contains(&c) {
                    msg.push_str(&format!("\n  cause: {c}"));
                }
            }
            anstream::eprintln!("{} {msg}", ui::red("error:"));
            if err.is::<Usage>() { ExitCode::from(2) } else { ExitCode::FAILURE }
        }
    }
}

/// Let the settings given with `-c` count: for this process, and for the hooks and other programs that it runs. They come
/// after those that are in the environment already, so they win.
fn apply_settings(settings: &[String]) -> Result<()> {
    if settings.is_empty() {
        return Ok(());
    }
    let there = std::env::var("GIT_CONFIG_COUNT").ok().filter(|count| !count.is_empty());
    let there: usize = match there {
        Some(count) => count.parse().with_context(|| format!("GIT_CONFIG_COUNT is '{count}', which isn't a number"))?,
        None => 0,
    };
    let mut variables = vec![("GIT_CONFIG_COUNT".to_owned(), (there + settings.len()).to_string())];
    for (i, setting) in settings.iter().enumerate() {
        // (Without a value, it is a switch, and on.)
        let (key, value) = setting.split_once('=').unwrap_or((setting, "true"));
        veyra_core::config::Key::parse(key).context("-c takes <key>=<value>")?;
        variables.push((format!("GIT_CONFIG_KEY_{}", there + i), key.to_owned()));
        variables.push((format!("GIT_CONFIG_VALUE_{}", there + i), value.to_owned()));
    }
    for (name, value) in variables {
        // SAFETY: no other thread uses the environment now. Nothing is started yet, and `main` only waits for this thread.
        unsafe { std::env::set_var(name, value) };
    }
    Ok(())
}

/// The command line, as it goes into the operation log. That stays on the disk, so secrets aren't in it: the values of
/// `settings`, which come from `-c`, and the logins in URLs.
fn journal_line(args: impl Iterator<Item = String>, settings: &[String]) -> String {
    let values = || settings.iter().filter_map(|s| s.split_once('=').map(|(_, value)| (s, value)));
    let shown = |arg: String| {
        let arg = match values().find(|(setting, _)| arg.ends_with(*setting)) {
            Some((_, value)) => format!("{}…", &arg[..arg.len() - value.len()]),
            None => arg,
        };
        let arg = veyra_core::remote::without_logins(&arg);
        if arg.contains(' ') { format!("{arg:?}") } else { arg }
    };
    std::iter::once("veyra".to_owned()).chain(args.map(shown)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_journal_has_no_secrets() {
        let line = |args: &[&str], settings: &[&str]| {
            let settings: Vec<_> = settings.iter().map(|s| s.to_string()).collect();
            super::journal_line(args.iter().map(|a| a.to_string()), &settings)
        };
        assert_eq!(line(&["commit", "-m", "two words"], &[]), "veyra commit -m \"two words\"");
        assert_eq!(line(&["-c", "x.y=a b", "-c", "x.on", "log"], &["x.y=a b", "x.on"]), "veyra -c x.y=… -c x.on log");
        assert_eq!(line(&["-cx.y=1", "-yc=x.y=2=3", "log"], &["x.y=1", "x.y=2=3"]), "veyra -cx.y=… -yc=x.y=… log");
        assert_eq!(line(&["-C", "x.y=1", "-c", "x.y=1", "log"], &["x.y=1"]), "veyra -C x.y=… -c x.y=… log");
        assert_eq!(line(&["fetch", "https://me:secret@host/a", "b"], &[]), "veyra fetch https://host/a b");
        assert_eq!(line(&["x", "--url=https://secret@host/a"], &[]), "veyra x --url=https://host/a");
        assert_eq!(line(&["x", "curl https://me:secret@host/a b"], &[]), "veyra x \"curl https://host/a b\"");
        let base = "url.https://secret@host/.insteadOf=https://host/";
        assert_eq!(line(&["-c", base, "fetch"], &[base]), "veyra -c url.https://host/.insteadOf=… fetch");
    }
}
