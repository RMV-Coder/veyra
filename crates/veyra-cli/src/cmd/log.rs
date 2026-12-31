//! `log`, `show`, `rev-list` and `reflog`.

use std::collections::{BTreeSet, HashSet};
use std::io::{BufRead, IsTerminal};

use anyhow::{Context, Result, bail};
use serde_json::json;
use veyra_core::annotate::GraphRow;
use veyra_core::commit::CommitInfo;
use veyra_core::dates::{self, DateFormat};
use veyra_core::diff::NewSide;
use veyra_core::log::{Links, LogEntry, LogQuery, Mark, Order, Revisions};
use veyra_core::pretty::{Format, Named, Printer, ReflogEntry, Shown, Style};
use veyra_core::reflog::LogLine;
use veyra_core::worktree::Pathspec;
use veyra_core::{BStr, BString, ByteSlice, ByteVec, FlatTree, HeadState, ObjectId, Repo, flat, names};

use super::history::{commit_json, commit_stat, has_dashes, log_json, names_then_paths, stat_files, stat_text};
use super::revs::{Asked, Choice, Defaults, Filter, Settings, Start, sources_of};
use super::{maybe_auto_checkpoint, pathspec};
use crate::cli::{LogArgs, ReflogArgs, ReflogCommand, ReflogShowArgs, RevListArgs, ShowArgs};
use crate::{Ctx, Reported, ui};

/// Writes commits one after another, with what separates them in the format.
pub struct Writer<'repo> {
    pub printer: Printer<'repo>,
    is_first: bool,
    /// A graph also stands between two commits, so it writes what separates them.
    in_graph: bool,
}

/// What is between two commits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Between {
    /// Each ends its last line.
    Nothing,
    EmptyLine,
    /// The end of the line, which the last commit doesn't have.
    LineEnd,
}

impl Between {
    fn of(format: &Format) -> Between {
        match format {
            Format::Named(Named::Oneline) | Format::Reference | Format::Custom { ends_lines: true, .. } => {
                Between::Nothing
            }
            Format::Named(_) => Between::EmptyLine,
            Format::Custom { .. } => Between::LineEnd,
        }
    }
}

impl<'repo> Writer<'repo> {
    pub fn new(repo: &'repo Repo, style: Style) -> Result<Writer<'repo>> {
        Ok(Writer { printer: Printer::new(repo, style)?, is_first: true, in_graph: false })
    }

    /// An annotated tag. What it is for comes next.
    fn tag(&mut self, tag: &names::Tag) -> BString {
        let mut out = BString::from(if std::mem::replace(&mut self.is_first, false) { "" } else { "\n" });
        out.push_str(self.printer.tag(tag));
        out
    }

    /// The commit, and `details` (a diffstat or a diff) below it.
    pub fn commit(&mut self, shown: &Shown, details: &str) -> Result<BString> {
        let is_first = std::mem::replace(&mut self.is_first, false) || self.in_graph;
        let text = self.printer.commit(shown)?;
        let mut out = BString::default();
        let format = &self.printer.style.format;
        if Between::of(format) != Between::Nothing && !is_first {
            out.push(b'\n');
        }
        out.push_str(&text);
        let ends_line = match format {
            Format::Named(_) => false,
            Format::Reference => true,
            Format::Custom { text: format, ends_lines } => *ends_lines && !format.is_empty(),
        };
        out.push_str(if ends_line { "\n" } else { "" });
        if !details.is_empty() {
            out.push_str(match format {
                Format::Named(Named::Oneline) => "",
                Format::Custom { text, .. } if text.is_empty() => "",
                _ => "\n",
            });
            out.push_str(details);
        }
        Ok(out)
    }
}

/// Print `entries` as a graph. `write` gives the text of each: its other lines stand beside the edges below the commit, and then
/// beside the lanes.
fn print_graph(
    entries: &[LogEntry],
    choice: &Choice,
    between: Between,
    colour: bool,
    mut write: impl FnMut(&LogEntry) -> Result<BString>,
) -> Result<()> {
    let mut rows = veyra_core::annotate::render_graph(entries).into_iter().peekable();
    while let Some(row) = rows.next() {
        let GraphRow::Commit { prefix, index, lanes, width } = row else { continue };
        let mut edges = std::iter::from_fn(|| match rows.next_if(|row| matches!(row, GraphRow::Edge(_)))? {
            GraphRow::Edge(edge) => Some(format!("{edge:width$}")),
            GraphRow::Commit { .. } => None,
        });
        let entry = &entries[index];
        let sign = match sign(entry.mark, choice) {
            Some('-') => 'o',
            None | Some('+') => '*',
            Some(sign) => sign,
        };
        let first = format!("{:width$}", prefix.replacen('*', &sign.to_string(), 1));
        let text = write(entry)?;
        let mut out = BString::default();
        if text.is_empty() && between == Between::Nothing {
            // (`--format=`: a commit has no text and no end of a line, so that the next one is in the same.)
            out.push_str(red_if(colour, &first));
            edges.for_each(|edge| out.push_str(format!("\n{}", red_if(colour, &edge))));
            ui::out(&out)?;
            continue;
        }
        let mut line = |lanes: &str, text: &[u8]| {
            out.push_str(red_if(colour, if text.is_empty() { lanes.trim_end() } else { lanes }));
            out.push_str(text);
            out.push(b'\n');
        };
        let is_last = index + 1 == entries.len();
        let mut lines = text.strip_suffix(b"\n").unwrap_or(&text).split_str(b"\n");
        line(&first, lines.next().unwrap_or_default());
        let after = format!("{:width$}", "| ".repeat(lanes));
        for text in lines.chain((between == Between::EmptyLine && !is_last).then_some(&b""[..])) {
            line(edges.next().as_ref().unwrap_or(&after), text);
        }
        edges.for_each(|edge| line(&edge, b""));
        if between == Between::LineEnd && is_last {
            out.pop();
        }
        ui::out(&out)?;
    }
    Ok(())
}

fn red_if(colour: bool, text: &str) -> String {
    if colour { ui::red(text) } else { text.to_owned() }
}

fn sign(mark: Mark, choice: &Choice) -> Option<char> {
    match mark {
        Mark::Boundary { .. } => Some('-'),
        Mark::Same => Some('='),
        Mark::Left if choice.left_right => Some('<'),
        Mark::Right if choice.left_right => Some('>'),
        _ => (choice.cherry_mark || choice.cherry).then_some('+'),
    }
}

/// `%m`: it always has a sign.
fn any_sign(mark: Mark) -> char {
    match mark {
        Mark::Left => '<',
        Mark::Right => '>',
        Mark::Same => '=',
        Mark::Boundary { .. } => '-',
    }
}

pub fn log(ctx: &Ctx, args: LogArgs) -> Result<()> {
    let repo = ctx.repo()?;
    maybe_auto_checkpoint(ctx, &repo);
    if args.walk_reflogs {
        let defaults = Defaults { settings: Settings::All, format: Format::Named(Named::Medium), short_ids: false };
        let show = ReflogShowArgs { choice: args.choice, look: args.look, stat: args.stat, paths: args.paths };
        return write_reflogs(ctx, &repo, &show, defaults);
    }
    let Asked { revisions, mut sources, paths, .. } = args.choice.asked(ctx, &repo, &args.paths)?;
    let revisions = match revisions {
        Some(revisions) => revisions,
        None => match repo.head_commit_id()? {
            Some(head) => {
                sources.push("HEAD".into());
                Revisions { tips: vec![head], ..Revisions::default() }
            }
            None => bail!("your current branch '{}' does not have any commits yet", repo.head_label()?),
        },
    };
    let paths = if paths.is_empty() { None } else { Some(pathspec(ctx, &repo, &paths)?) };
    let trailer = args.trailer.as_deref().map(|t| match t.split_once('=') {
        Some((key, value)) => (key.trim(), Some(value.trim())),
        None => (t.trim(), None),
    });
    let filter = args.choice.filter(&repo, args.look.maps_names(&repo))?;
    // The graph has one line for each commit, unless another format is asked for.
    let short_ids = args.look.pretty.format.is_none();
    let defaults = match args.graph {
        true => Defaults { settings: Settings::NotFormat, format: Format::Named(Named::Oneline), short_ids },
        false => Defaults { settings: Settings::All, format: Format::Named(Named::Medium), short_ids: false },
    };
    // (`--json` has no style, and no notes.)
    let mut writer = match ctx.json {
        true => None,
        false => {
            let style = args.look.style(&repo, defaults, std::io::stdout().is_terminal())?;
            Some(Writer::new(&repo, style.searching(filter.as_ref().map(Filter::searched)))?)
        }
    };
    let notes = |id| writer.as_ref().map_or(Ok(String::new()), |writer| writer.printer.searched_notes(id));
    let passes = |commit: &CommitInfo| -> Result<bool> {
        let has_trailer = trailer.is_none_or(|(key, value)| {
            let trailers = veyra_core::commit::parse_trailers(&commit.message);
            trailers.iter().any(|(k, v)| k.eq_ignore_ascii_case(key) && value.is_none_or(|want| v == want))
        });
        Ok(has_trailer && filter.as_ref().map_or(Ok(true), |filter| filter.passes(commit, &notes))?)
    };
    let mut query = LogQuery {
        revisions,
        paths: paths.as_ref(),
        filter: (trailer.is_some() || filter.is_some()).then_some(&passes),
        links: if args.graph { Links::Lines } else { Links::None },
        ..args.choice.query(&repo)?
    };
    // A graph needs the parents after their children.
    if args.graph && query.order == Order::Newest {
        query.order = Order::Topological;
    }
    let entries = repo.log_query(&query)?;
    // (With the first parent only, a merge is a commit that brings all that comes from the others.)
    let stat = |commit: &CommitInfo| commit_stat(&repo, commit, paths.as_ref(), args.choice.first_parent);
    let Some(writer) = &mut writer else {
        return log_json(&repo, &entries, if args.stat { Some(&stat) } else { None });
    };

    let is_custom = matches!(writer.printer.style.format, Format::Custom { .. });
    let colour = writer.printer.style.colour;
    let between = Between::of(&writer.printer.style.format);
    writer.in_graph = args.graph;
    let mut write = |entry: &LogEntry| -> Result<BString> {
        let stat = match args.stat {
            true => stat(&repo.commit_info(entry.id)?)?.unwrap_or_default(),
            false => Vec::new(),
        };
        let shown = Shown {
            id: Some(entry.id),
            mark: match () {
                _ if is_custom => Some(any_sign(entry.mark)),
                // (There, it takes the place of the `*`.)
                _ if args.graph => None,
                _ => sign(entry.mark, &args.choice),
            },
            source: entry.source.and_then(|i| sources.get(i).cloned()),
            ..Shown::default()
        };
        writer.commit(&shown, &stat_text(&stat, colour))
    };
    match args.graph {
        true => print_graph(&entries, &args.choice, between, colour, write),
        false => entries.iter().try_for_each(|entry| ui::out(&write(entry)?)),
    }
}

pub fn rev_list(ctx: &Ctx, mut args: RevListArgs) -> Result<()> {
    let repo = ctx.repo()?;
    if ctx.json {
        bail!("rev-list has no --json, because it prints lines for scripts\n  hint: use `log --json` instead");
    }
    if args.stdin {
        let (starts, paths) = starts_from(std::io::stdin().lock())?;
        args.choice.walks_again.0 |= starts.iter().any(Start::leaves_out);
        args.choice.starts.0.extend(starts);
        args.paths.extend(paths);
    }
    let choice = &args.choice;
    let look = &args.look;
    for (option, is_given) in [
        ("--notes", !look.notes.is_empty()),
        ("--source", look.source),
        ("--mailmap", look.mailmap || look.no_mailmap),
        ("--decorate", look.decorate.is_some() || look.no_decorate),
        ("--decorate-refs", !look.decorate_refs.is_empty() || !look.decorate_refs_exclude.is_empty()),
    ] {
        if is_given {
            bail!("rev-list has no {option}, because it is for scripts\n  hint: use `log` with a --format instead");
        }
    }
    // As in Git: --stdin, --all and the others may find nothing.
    if choice.starts.0.is_empty() && !args.stdin {
        bail!("rev-list needs a revision, such as HEAD, or --all");
    }
    if args.walk_reflogs {
        let filter = choice.filter(&repo, false)?;
        let (logs, steps, _) = walk_reflogs(ctx, &repo, choice, &args.paths, filter.as_ref(), &no_notes)?;
        let mut entries = Vec::new();
        for (log, n) in steps {
            let id = logs[log].lines[n].id;
            let links = if args.parents { repo.commit_info(id)?.parents } else { Vec::new() };
            entries.push(LogEntry { id, links, mark: Mark::Right, source: None });
        }
        return write_list(&repo, &args, &entries, &[], filter.as_ref());
    }
    let Asked { revisions, objects: named, paths, .. } = choice.asked(ctx, &repo, &args.paths)?;
    let revisions = revisions.unwrap_or_default();
    let paths = if paths.is_empty() { None } else { Some(pathspec(ctx, &repo, &paths)?) };
    let filter = choice.filter(&repo, false)?;
    let passes = |commit: &CommitInfo| filter.as_ref().map_or(Ok(true), |filter| filter.passes(commit, &no_notes));
    let mut edges = revisions.hidden.clone();
    let mut query = LogQuery {
        revisions,
        paths: paths.as_ref(),
        filter: filter.is_some().then_some(&passes),
        links: match () {
            _ if args.parents => Links::Parents,
            _ if args.children => Links::Children,
            _ if args.graph => Links::Lines,
            _ => Links::None,
        },
        ..choice.query(&repo)?
    };
    // A graph needs the parents after their children.
    if args.graph && query.order == Order::Newest {
        query.order = Order::Topological;
    }
    let entries = repo.log_query(&query)?;
    let mut objects = Vec::new();
    if args.objects && !args.quiet {
        if !edges.is_empty() {
            edges.extend(repo.commits_behind(&query)?);
        }
        objects = choice.tags(&repo)?;
        objects.extend(objects_of(&repo, &named, &entries, &edges, paths.as_ref())?);
    }
    write_list(&repo, &args, &entries, &objects, filter.as_ref())
}

/// `rev-list` doesn't know notes.
fn no_notes(_: ObjectId) -> Result<String> {
    Ok(String::new())
}

/// What `rev-list` prints about `entries`, and the other `objects` with their paths.
fn write_list(
    repo: &Repo,
    args: &RevListArgs,
    entries: &[LogEntry],
    objects: &[(ObjectId, BString)],
    filter: Option<&Filter>,
) -> Result<()> {
    let choice = &args.choice;
    if args.quiet {
        return if args.count { ui::out(b"0\n") } else { Ok(()) };
    }
    if args.count {
        let count = |mark: Mark| entries.iter().filter(|entry| entry.mark == mark).count();
        let left = count(Mark::Left) + count(Mark::Boundary { is_left: true });
        let right = count(Mark::Right) + count(Mark::Boundary { is_left: false });
        let same = count(Mark::Same);
        let is_marked = choice.cherry_mark || choice.cherry;
        let line = match (choice.left_right, is_marked) {
            (true, true) => format!("{left}\t{right}\t{same}"),
            (true, false) => format!("{left}\t{right}"),
            (false, true) => format!("{}\t{same}", left + right),
            (false, false) => (entries.len() + objects.len()).to_string(),
        };
        return ui::out(format!("{line}\n").as_bytes());
    }

    let header = args.header && args.look.pretty.format.is_none();
    let has_format = args.look.pretty.format.is_some() || header;
    let defaults = Defaults {
        settings: Settings::None,
        format: Format::Named(if header { Named::Raw } else { Named::Oneline }),
        short_ids: false,
    };
    let style =
        args.look.style(repo, defaults, std::io::stdout().is_terminal())?.searching(filter.map(Filter::searched));
    let is_oneline = style.format == Format::Named(Named::Oneline);
    let short = style.short_ids.then_some(style.abbrev).map(|n| (n > 0).then_some(n));
    let ends = if header { "\0" } else { "\n" };
    let printer = Printer::new(repo, style)?;
    let write = |entry: &LogEntry| -> Result<BString> {
        let mut line = String::new();
        if args.timestamp {
            line += &format!("{} ", repo.commit_info(entry.id)?.committer_time);
        }
        if has_format
            && !is_oneline
            && !header
            && !(args.no_commit_header && matches!(printer.style.format, Format::Custom { .. }))
        {
            line += "commit ";
        }
        line.extend(sign(entry.mark, choice).filter(|_| !args.graph));
        line += &match short {
            Some(len) => repo.short_id(entry.id, len)?,
            None => entry.id.to_string(),
        };
        if args.parents || args.children {
            entry.links.iter().for_each(|id| line += &format!(" {id}"));
        }
        let mut out = BString::from(line);
        if !has_format {
            out.push(b'\n');
            return Ok(out);
        }
        let shown = Shown { id: Some(entry.id), mark: Some(any_sign(entry.mark)), ..Shown::default() };
        match &printer.style.format {
            Format::Named(Named::Oneline) => {
                out.push(b' ');
                out.push_str(printer.subject(entry.id)?);
                out.push(b'\n');
            }
            Format::Custom { .. } | Format::Reference => {
                if args.no_commit_header {
                    out.clear()
                } else {
                    out.push(b'\n')
                }
                let text = printer.commit(&shown)?;
                if !text.is_empty() {
                    out.push_str(text);
                    out.push(b'\n');
                }
            }
            Format::Named(_) => {
                out.push(b'\n');
                out.push_str(printer.body(&shown)?);
                out.push_str(ends);
            }
        }
        Ok(out)
    };
    if args.graph {
        return print_graph(entries, choice, Between::Nothing, false, write);
    }
    entries.iter().try_for_each(|entry| ui::out(&write(entry)?))?;
    objects.iter().try_for_each(|(id, path)| {
        let line = if args.no_object_names { id.to_string() } else { format!("{id} ") };
        ui::out(&[line.as_bytes(), if args.no_object_names { b"" } else { path.as_slice() }, b"\n"].concat())
    })
}

/// The revisions that `--stdin` reads, one in a line, and the paths after `--`.
fn starts_from(input: impl BufRead) -> Result<(Vec<Start>, Vec<String>)> {
    let (mut starts, mut paths, mut is_path) = (Vec::new(), Vec::new(), false);
    for line in input.lines() {
        let line = line.context("could not read the revisions from standard input")?;
        match line.as_str() {
            _ if is_path => paths.push(line),
            "" => break,
            "--" => is_path = true,
            option if option.starts_with('-') => starts.push(Start::from_option(option)?),
            _ => starts.push(Start::Name(line)),
        }
    }
    Ok((starts, paths))
}

/// The folders and files of `entries`, each once and with its path, without those that one of the commits `edges` has: as in Git,
/// only the commits right behind the range are looked at, so the list can have more than is needed. Those that are `named` on the
/// command line come first.
fn objects_of(
    repo: &Repo,
    named: &[(names::Named, BString, bool)],
    entries: &[LogEntry],
    edges: &[ObjectId],
    paths: Option<&Pathspec>,
) -> Result<Vec<(ObjectId, BString)>> {
    let mut seen = HashSet::new();
    for id in edges {
        collect_objects(repo, repo.commit_info(*id)?.tree, b"".as_bstr(), None, &mut seen, &mut Vec::new())?;
    }
    let (mut found, mut left_out) = (Vec::new(), Vec::new());
    for wants_hidden in [true, false] {
        for (object, path, _) in named.iter().filter(|(.., is_hidden)| *is_hidden == wants_hidden) {
            let found = if wants_hidden { &mut left_out } else { &mut found };
            match object {
                names::Named::Folder(id) => collect_objects(repo, *id, path.as_bstr(), None, &mut seen, found)?,
                names::Named::File(id) if seen.insert(*id) => found.push((*id, path.clone())),
                _ => {}
            }
        }
    }
    for entry in entries {
        collect_objects(repo, repo.commit_info(entry.id)?.tree, b"".as_bstr(), paths, &mut seen, &mut found)?;
    }
    Ok(found)
}

fn collect_objects(
    repo: &Repo,
    tree: ObjectId,
    path: &BStr,
    paths: Option<&Pathspec>,
    seen: &mut HashSet<ObjectId>,
    found: &mut Vec<(ObjectId, BString)>,
) -> Result<()> {
    if !seen.insert(tree) {
        return Ok(());
    }
    // With paths, only those folders are listed that have to do with them.
    let folder = BString::from([path.as_bytes(), b"/"].concat());
    if paths.is_none_or(|paths| path.is_empty() || paths.matches(path) || paths.reaches_into(folder.as_bstr())) {
        found.push((tree, path.to_owned()));
    }
    let data = repo.read_tree(tree)?;
    for entry in data.decode()?.entries {
        let mut path = path.to_owned();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.push_str(entry.filename);
        let is_wanted = paths.is_none_or(|paths| paths.matches(path.as_bstr()));
        match entry.mode {
            mode if mode.is_tree() => collect_objects(repo, entry.oid.into(), path.as_bstr(), paths, seen, found)?,
            // The commit of a submodule is in another repository.
            mode if mode.is_commit() => {}
            _ if is_wanted && seen.insert(entry.oid.into()) => found.push((entry.oid.into(), path)),
            _ => {}
        }
    }
    Ok(())
}

pub fn reflog(ctx: &Ctx, args: ReflogArgs) -> Result<()> {
    let repo = ctx.repo()?;
    match args.command {
        Some(ReflogCommand::List) if ctx.json => {
            ui::json(&json!(repo.reflogs()?));
            Ok(())
        }
        Some(ReflogCommand::List) => {
            repo.reflogs()?.iter().try_for_each(|name| ui::out(format!("{name}\n").as_bytes()))
        }
        Some(ReflogCommand::Exists { name }) => match repo.reflogs()?.contains(&name) {
            true => Ok(()),
            false => Err(Reported.into()),
        },
        Some(ReflogCommand::Expire { .. } | ReflogCommand::Delete { .. }) => bail!(
            "Veyra doesn't delete entries of the reflog: they are what `undo` finds lost commits with\n  hint: Git can, with `git reflog expire`"
        ),
        Some(ReflogCommand::Show(show)) => show_reflog(ctx, &repo, *show),
        None => show_reflog(ctx, &repo, args.show),
    }
}

fn show_reflog(ctx: &Ctx, repo: &Repo, args: ReflogShowArgs) -> Result<()> {
    let defaults = Defaults { settings: Settings::All, format: Format::Named(Named::Oneline), short_ids: true };
    write_reflogs(ctx, repo, &args, defaults)
}

/// A reflog to walk.
struct Reflog {
    /// As it is named in the output.
    name: String,
    /// The number of the newest entry to show.
    first: usize,
    /// Entries have dates instead of numbers.
    has_dates: bool,
    lines: Vec<LogLine>,
}

impl Reflog {
    /// `main`, `main@{2}`, `main@{yesterday}` or `@{1}`. `None` if it isn't a ref.
    fn read(repo: &Repo, spec: &str) -> Result<Option<Reflog>> {
        let (name, at) = match spec.strip_suffix('}').and_then(|spec| spec.split_once("@{")) {
            Some((name, at)) => (name, Some(at)),
            None => (spec, None),
        };
        // Without a name, it's the branch that HEAD stands for.
        let whole = match (name, at) {
            ("", Some(_)) => match repo.head_state()? {
                HeadState::Branch { name, .. } => name.to_string(),
                _ => "HEAD".into(),
            },
            ("" | "@", _) => "HEAD".into(),
            _ => match repo.full_ref_name(name) {
                Ok(Some(whole)) => whole,
                _ => return Ok(None),
            },
        };
        let lines = repo.reflog(&whole)?;
        let (first, has_dates) = match at {
            None => (0, false),
            Some(at) => match at.parse::<usize>() {
                Ok(n) => (n, false),
                Err(_) => {
                    let time = dates::parse(at);
                    (lines.iter().position(|line| line.seconds <= time).unwrap_or(lines.len()), true)
                }
            },
        };
        // As in Git, a branch keeps the name that was typed, but a tag or a remote branch doesn't.
        let is_kept = ["", "refs/", "refs/heads/"].iter().any(|dir| format!("{dir}{name}") == whole);
        Ok(Some(Reflog { name: if is_kept { name.to_owned() } else { whole }, first, has_dates, lines }))
    }

    fn entry(&self, n: usize, dates: Option<&DateFormat>, now: i64) -> ReflogEntry {
        let line = &self.lines[n];
        let at = match dates {
            Some(dates) => dates.format(line.seconds, line.offset, now),
            None => n.to_string(),
        };
        let short = veyra_core::refs::shorten(&self.name);
        let short = match self.name.strip_prefix("refs/remotes/") {
            // `origin` stands for its HEAD.
            Some(remote) => remote.strip_suffix("/HEAD").unwrap_or(remote),
            None => short.strip_prefix("refs/").unwrap_or(short),
        };
        ReflogEntry {
            selector: format!("{short}@{{{at}}}"),
            full_selector: format!("{}@{{{at}}}", self.name),
            name: line.name.clone(),
            email: line.email.clone(),
            message: line.message.clone(),
        }
    }
}

/// The reflogs that `choice` names, and the entries to show, the newest first: which of the reflogs, and the place in it.
type Steps = (Vec<Reflog>, Vec<(usize, usize)>, Option<Pathspec>);

/// `notes` gives the notes of a commit, if they are shown.
fn walk_reflogs(
    ctx: &Ctx,
    repo: &Repo,
    choice: &Choice,
    after_dashes: &[String],
    filter: Option<&Filter>,
    notes: &dyn Fn(ObjectId) -> Result<String>,
) -> Result<Steps> {
    if choice.reverse {
        bail!("entries of a reflog can't be shown in reverse");
    }
    let starts = &choice.starts.0;
    let names: Vec<String> = starts
        .iter()
        .filter_map(|start| if let Start::Name(name) = start { Some(name.clone()) } else { None })
        .collect();
    let mut logs = Vec::new();
    let mut has_name = starts.contains(&Start::All);
    let paths = names_then_paths(ctx, &names, after_dashes, |name| {
        if name.contains("..") || name.starts_with('^') {
            bail!("'{name}' is a range, and a reflog has none");
        }
        match Reflog::read(repo, name)? {
            Some(log) => logs.push(log),
            // A commit has no reflog, and that's no error. But it has to exist.
            None => drop(repo.revisions(name)?),
        }
        has_name = true;
        Ok(())
    })?;
    if starts.contains(&Start::All) {
        let mut names = repo.reflogs()?;
        names.sort_by_key(|name| name == "HEAD");
        for name in names {
            logs.push(Reflog { first: 0, has_dates: false, lines: repo.reflog(&name)?, name });
        }
    }
    if !has_name {
        if repo.head_commit_id()?.is_none() {
            bail!("your current branch '{}' does not have any commits yet", repo.head_label()?);
        }
        logs.extend(Reflog::read(repo, "HEAD")?);
    }
    let paths = if paths.is_empty() { None } else { Some(pathspec(ctx, repo, &paths)?) };
    let query = choice.query(repo)?;
    let mut next: Vec<usize> = logs.iter().map(|log| log.first).collect();
    let (mut skipped, mut steps) = (0, Vec::new());
    while query.limit.is_none_or(|limit| steps.len() < limit) {
        // Of several logs, the one whose next entry is the newest. (The first of them, if there are several.)
        let newest = (0..logs.len())
            .filter(|i| next[*i] < logs[*i].lines.len())
            .rev()
            .max_by_key(|i| logs[*i].lines[next[*i]].seconds);
        let Some(i) = newest else { break };
        let n = next[i];
        next[i] += 1;
        let id = logs[i].lines[n].id;
        if id.is_null() || !repo.git().has_object(id) {
            continue;
        }
        let commit = repo.commit_info(id)?;
        let is_wanted = commit.parents.len() >= query.min_parents
            && query.max_parents.is_none_or(|max| commit.parents.len() <= max)
            && query.since.is_none_or(|since| commit.committer_time >= since)
            && query.until.is_none_or(|until| commit.committer_time <= until)
            && filter.map_or(Ok(true), |filter| filter.passes(&commit, notes))?
            && paths.as_ref().map_or(Ok(true), |paths| repo.changes_paths(&commit, paths))?;
        if !is_wanted {
            continue;
        }
        if skipped < query.skip {
            skipped += 1;
            continue;
        }
        steps.push((i, n));
    }
    Ok((logs, steps, paths))
}

/// `log -g`: what the refs were at, the newest first.
fn write_reflogs(ctx: &Ctx, repo: &Repo, args: &ReflogShowArgs, defaults: Defaults) -> Result<()> {
    let look = &args.look;
    let filter = args.choice.filter(repo, look.maps_names(repo))?;
    let has_dates = look.date.is_some() || look.relative_date;
    let style =
        look.style(repo, defaults, std::io::stdout().is_terminal())?.searching(filter.as_ref().map(Filter::searched));
    let (colour, dates) = (style.colour, style.dates.clone());
    let now = veyra_core::time::now_seconds();
    let mut writer = Writer::new(repo, style)?;
    let notes = |id| writer.printer.searched_notes(id);
    let (logs, steps, paths) = walk_reflogs(ctx, repo, &args.choice, &args.paths, filter.as_ref(), &notes)?;
    let stat = |commit: &CommitInfo| commit_stat(repo, commit, paths.as_ref(), args.choice.first_parent);
    if ctx.json {
        let last = repo.shallow_boundary()?;
        let mut items = Vec::with_capacity(steps.len());
        for (i, n) in steps {
            let line = &logs[i].lines[n];
            let entry = logs[i].entry(n, None, now);
            let mut item = commit_json(repo, line.id, &last, if args.stat { Some(&stat) } else { None })?;
            item["reflog"] = json!({
                "selector": entry.full_selector,
                "name": entry.name.to_str_lossy(),
                "email": entry.email.to_str_lossy(),
                "time": line.seconds,
                "message": entry.message.to_str_lossy(),
            });
            items.push(item);
        }
        ui::json(&json!(items));
        return Ok(());
    }
    for (i, n) in steps {
        let log = &logs[i];
        let id = log.lines[n].id;
        let entry = log.entry(n, (has_dates || log.has_dates).then_some(&dates), now);
        let stat = match args.stat {
            true => stat(&repo.commit_info(id)?)?.unwrap_or_default(),
            false => Vec::new(),
        };
        let shown = Shown { id: Some(id), reflog: Some(entry), ..Shown::default() };
        ui::out(&writer.commit(&shown, &stat_text(&stat, colour))?)?;
    }
    Ok(())
}

pub fn show(ctx: &Ctx, args: ShowArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let mut objects = Vec::new();
    let paths = names_then_paths(ctx, &args.objects, &args.paths, |name| {
        objects.push((name.to_owned(), repo.named(&ctx.cwd, name)?));
        Ok(())
    })?;
    let is_file = |name: &str| ctx.cwd.join(name).symlink_metadata().is_ok();
    if !has_dashes()
        && let Some((name, _)) = objects.iter().find(|(name, _)| is_file(name))
    {
        bail!("'{name}' is a commit and a file\n  hint: put `--` after it for the commit, or before it for the file");
    }
    if objects.is_empty() {
        objects.push(("HEAD".into(), repo.named(&ctx.cwd, "HEAD")?));
    }
    let paths = if paths.is_empty() { None } else { Some(pathspec(ctx, &repo, &paths)?) };

    // With a range, it's about all commits in it. Otherwise, it's only about those that are named, in this order.
    let has_range = objects
        .iter()
        .any(|(_, object)| matches!(object, names::Named::Commits(commits) if !commits.hidden.is_empty()));
    if has_range {
        let (mut revisions, mut sources) = (Revisions::default(), Vec::new());
        for (name, object) in objects.drain(..) {
            let names::Named::Commits(commits) = object else {
                bail!("'{name}' isn't a commit, so it can't be shown together with a range of commits")
            };
            let [names, _] = sources_of(&name, &commits);
            sources.extend(names);
            revisions.extend(commits);
        }
        let query = LogQuery { revisions, paths: paths.as_ref(), ..Default::default() };
        for LogEntry { id, source, .. } in repo.log_query(&query)? {
            let name = source.and_then(|i| sources.get(i).cloned()).unwrap_or_default();
            objects.push((name, names::Named::Commits(Revisions { tips: vec![id], ..Default::default() })));
        }
    }

    if ctx.json {
        let mut entries: Vec<LogEntry> = Vec::new();
        for (name, object) in objects {
            let names::Named::Commits(commits) = object else {
                bail!("'{name}' isn't a commit, and --json only shows those")
            };
            for id in commits.tips {
                let commit = repo.commit_info(id)?;
                if paths.as_ref().map_or(Ok(true), |paths| repo.changes_paths(&commit, paths))?
                    && entries.iter().all(|entry| entry.id != id)
                {
                    entries.push(LogEntry { id, links: Vec::new(), mark: Mark::Right, source: None });
                }
            }
        }
        let stat = |commit: &CommitInfo| commit_stat(&repo, commit, paths.as_ref(), false);
        return log_json(&repo, &entries, if args.stat { Some(&stat) } else { None });
    }

    let defaults = Defaults { settings: Settings::All, format: Format::Named(Named::Medium), short_ids: false };
    let style = args.look.style(&repo, defaults, std::io::stdout().is_terminal())?;
    let colour = style.colour;
    let mut writer = Writer::new(&repo, style)?;
    let last = repo.shallow_boundary()?;
    let mut shown = BTreeSet::new();
    for (name, object) in objects {
        // (What stands for several commits is no tag.)
        let id = repo.rev_parse_in(&ctx.cwd, &name).ok().filter(|_| !has_range);
        let tags = id.map(|id| repo.tags_at(id)).transpose()?;
        for tag in tags.map_or_else(Vec::new, |(tags, _)| tags) {
            ui::out(&writer.tag(&tag))?;
        }
        match object {
            names::Named::File(id) => ui::out(&repo.read_blob(id)?)?,
            names::Named::Folder(id) => {
                let line = format!("tree {name}");
                let separator = if std::mem::replace(&mut writer.is_first, false) { "" } else { "\n" };
                ui::out(format!("{separator}{}\n", writer.printer.heading(&line)).as_bytes())?;
                for entry in repo.read_tree(id)?.decode()?.entries {
                    let slash: &[u8] = if entry.mode.is_tree() { b"/" } else { b"" };
                    ui::out(&[entry.filename.as_bytes(), slash, b"\n"].concat())?;
                }
            }
            names::Named::Commits(commits) => {
                let [sources, _] = sources_of(&name, &commits);
                for (id, source) in commits.tips.into_iter().zip(sources).filter(|(id, _)| shown.insert(*id)) {
                    let commit = repo.commit_info(id)?;
                    // (The parents of the last commits aren't in a shallow clone.)
                    let parent = commit.parents.first().filter(|_| !last.contains(&id));
                    let old = parent.map_or(Ok(FlatTree::new()), |parent| repo.flat_from_commit(*parent))?;
                    let mut changes = flat::diff(&old, &repo.flat_from_tree(commit.tree)?);
                    changes.retain(|change| paths.as_ref().is_none_or(|paths| paths.matches(change.path.as_ref())));
                    if changes.is_empty() && paths.is_some() {
                        continue;
                    }
                    let details = match args.no_patch {
                        true => String::new(),
                        false => {
                            let diffs = repo.diff_changes(&changes, NewSide::Objects, 3)?;
                            match args.stat {
                                true => stat_text(&stat_files(&repo, &diffs), colour),
                                false => {
                                    let text: String =
                                        diffs.iter().map(|diff| veyra_core::diff::render(diff, None)).collect();
                                    if colour { ui::colour_diff(&text) } else { text }
                                }
                            }
                        }
                    };
                    ui::out(
                        &writer.commit(&Shown { id: Some(id), source: Some(source), ..Shown::default() }, &details)?,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// `bisect visualize`: the log of the commits that are left, and of the first bad one.
pub fn bisect_visualize(ctx: &Ctx, mut args: LogArgs) -> Result<()> {
    let state = ctx.repo()?.bisect_state()?.context("no bisection in progress\n  hint: veyra bisect start")?;
    if !args.choice.starts.0.is_empty() {
        bail!("`bisect visualize` shows the commits that are left, and takes no others\n  hint: put `--` before paths");
    }
    let bad = state.bad.context("no commit is marked as bad yet, so any commit can be the first bad one")?;
    let hidden = state.good.iter().map(|good| Start::Name(format!("^{good}")));
    args.choice.starts.0.extend(std::iter::once(Start::Name(bad)).chain(hidden));
    args.choice.walks_again.0 = true;
    log(ctx, args)
}
