//! The options that `log`, `show`, `rev-list` and `reflog` have in common: which commits, and how they are written.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use anyhow::{Result, bail};
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Args, Command, FromArgMatches};
use veyra_core::commit::CommitInfo;
use veyra_core::dates::{self, DateFormat};
use veyra_core::log::{LogQuery, Order, Revisions, Same};
use veyra_core::pattern::{Pattern, Syntax};
use veyra_core::pretty::{Format, Label, LabelKind, Named, Searched, Style, has_labels, has_notes};
use veyra_core::{BString, HeadState, ObjectId, Repo, gix, names};

use crate::{Ctx, ui};

/// Something on the command line that says where the history starts, or changes what comes after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// A revision or a range, or a path if there is no `--` before the paths.
    Name(String),
    Not,
    All,
    Branches(String),
    Tags(String),
    Remotes(String),
    Glob(String),
    Exclude(String),
}

/// All [`Start`]s, in the order of the command line, because that matters for `--not` and `--exclude`.
#[derive(Debug, Clone, Default)]
pub struct Starts(pub Vec<Start>);

/// The name of an option, what it makes of its value, its placeholder and its help.
type StartOption = (&'static str, fn(String) -> Start, Option<&'static str>, &'static str);

const START_OPTIONS: [StartOption; 7] = [
    ("not", |_| Start::Not, None, "Leave out the revisions after this one instead, until the next --not"),
    ("all", |_| Start::All, None, "Start from all refs, and from HEAD"),
    (
        "branches",
        Start::Branches,
        Some("pattern"),
        "Start from all branches, or from those that match, such as --branches='fix/*'",
    ),
    ("tags", Start::Tags, Some("pattern"), "Start from all tags, or from those that match"),
    (
        "remotes",
        Start::Remotes,
        Some("pattern"),
        "Start from all remote branches, or from those that match, such as --remotes=origin",
    ),
    ("glob", Start::Glob, Some("pattern"), "Start from all refs that match, such as --glob='heads/fix*'"),
    (
        "exclude",
        Start::Exclude,
        Some("pattern"),
        "The next --all, --branches, --tags, --remotes or --glob leaves out what matches",
    ),
];

impl Start {
    /// An option as `rev-list --stdin` reads it, such as `--not` or `--branches=fix/*`.
    pub fn from_option(text: &str) -> Result<Start> {
        let (name, value) = text.split_once('=').map_or((text, None), |(name, value)| (name, Some(value)));
        let known = START_OPTIONS.iter().find(|(known, ..)| name.strip_prefix("--") == Some(*known));
        match known {
            Some((_, start, takes, _)) if value.is_none() || takes.is_some() => {
                Ok(start(value.unwrap_or_default().to_owned()))
            }
            _ if name.starts_with('^') => Ok(Start::Name(text.to_owned())),
            _ => bail!("'{text}' can't stand in the standard input\n  hint: give it on the command line"),
        }
    }

    /// Does it leave commits out, like `A..B` or `^A`?
    pub fn leaves_out(&self) -> bool {
        match self {
            Start::Name(name) => {
                name.starts_with('^') || name.contains("..") || name.contains("^!") || name.contains("^-")
            }
            start => *start == Start::Not,
        }
    }
}

impl Args for Starts {
    fn augment_args(command: Command) -> Command {
        let names = Arg::new("revisions")
            .value_name("REVISION")
            .action(ArgAction::Append)
            .num_args(0..)
            .help("Revisions to start from (default: HEAD), or ranges: A..B (in B but not in A), A...B (in only one of them), ^A (not in A), A^! (only A)");
        let options = START_OPTIONS.iter().map(|(name, _, value, help)| {
            let option = Arg::new(*name).long(*name).action(ArgAction::Append).help(*help);
            match (*name, value) {
                // Git takes their values also as the next argument.
                ("glob" | "exclude", Some(value)) => option.value_name(*value).num_args(1),
                (_, Some(value)) => {
                    option.value_name(*value).num_args(0..=1).require_equals(true).default_missing_value("")
                }
                (_, None) => option.num_args(0).default_missing_value(""),
            }
        });
        command.arg(names).args(options)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Starts {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let mut found = BTreeMap::new();
        let mut collect = |id: &str, start: &dyn Fn(String) -> Start| {
            let values = matches.get_many::<String>(id).into_iter().flatten().cloned();
            found.extend(matches.indices_of(id).into_iter().flatten().zip(values.map(start)));
        };
        collect("revisions", &Start::Name);
        START_OPTIONS.iter().for_each(|(name, start, ..)| collect(name, start));
        Ok(Starts(found.into_values().collect()))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Does `--max-count` or a range come after `--no-walk`? Then, as in Git, the history is followed again.
#[derive(Debug, Clone, Default)]
pub struct WalksAgain(pub bool);

impl Args for WalksAgain {
    fn augment_args(command: Command) -> Command {
        command
    }

    fn augment_args_for_update(command: Command) -> Command {
        command
    }
}

impl FromArgMatches for WalksAgain {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let last = |id: &str| matches.indices_of(id).and_then(Iterator::max);
        let names = matches.get_many::<String>("revisions").into_iter().flatten().cloned().map(Start::Name);
        let places = matches.indices_of("revisions").into_iter().flatten();
        let ranges = places.zip(names).filter(|(_, name)| name.leaves_out()).map(|(place, _)| place);
        Ok(WalksAgain(ranges.max().max(last("max_count")).max(last("not")) > last("no_walk")))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Which commits.
#[derive(Args, Debug, Default)]
pub struct Choice {
    // (This has to be read before the options that it is about.)
    #[command(flatten)]
    pub walks_again: WalksAgain,
    #[command(flatten)]
    pub starts: Starts,
    /// Only the first <n> commits (also accepts -<n>, e.g. -2).
    #[arg(short = 'n', long, value_name = "n", overrides_with = "max_count", allow_negative_numbers = true)]
    pub max_count: Option<i64>,
    /// Leave out the first <n> commits.
    #[arg(long, value_name = "n", overrides_with = "skip", allow_negative_numbers = true)]
    pub skip: Option<i64>,
    /// Only commits after this time, such as 2026-12-24, yesterday or "2 weeks ago".
    #[arg(long, visible_alias = "after", value_name = "date", overrides_with = "since")]
    pub since: Option<String>,
    /// Only commits up to this time.
    #[arg(long, visible_alias = "before", value_name = "date", overrides_with = "until")]
    pub until: Option<String>,
    /// The same as --since and --until, in seconds since 1970.
    #[arg(long, hide = true, value_name = "seconds", overrides_with_all = ["since", "max_age"])]
    pub max_age: Option<i64>,
    #[arg(long, hide = true, value_name = "seconds", overrides_with_all = ["until", "min_age"])]
    pub min_age: Option<i64>,
    /// Only commits whose author's name or address matches. Of several patterns, one is enough.
    #[arg(long, value_name = "pattern")]
    pub author: Vec<String>,
    /// The same for who made the commit from the change.
    #[arg(long, value_name = "pattern")]
    pub committer: Vec<String>,
    /// Only commits with a line in the message that matches.
    #[arg(long, value_name = "pattern")]
    pub grep: Vec<String>,
    /// Of several --grep, all have to match.
    #[arg(long)]
    pub all_match: bool,
    /// Only commits with a message that --grep doesn't find.
    #[arg(long)]
    pub invert_grep: bool,
    /// Upper and lower case are the same for --grep, --author and --committer.
    #[arg(short = 'i', long)]
    pub regexp_ignore_case: bool,
    /// Patterns are basic ones, as in Git: + ? | ( ) { are plain characters.
    #[arg(long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub basic_regexp: bool,
    /// Patterns are extended ones: + ? | ( ) { have a meaning.
    #[arg(short = 'E', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub extended_regexp: bool,
    /// Patterns are plain text.
    #[arg(short = 'F', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub fixed_strings: bool,
    /// Patterns are Perl's.
    #[arg(short = 'P', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub perl_regexp: bool,
    /// Only merges.
    #[arg(long)]
    pub merges: bool,
    /// No merges.
    #[arg(long)]
    pub no_merges: bool,
    /// Only commits with at least <n> parents.
    #[arg(long, value_name = "n", overrides_with = "min_parents", allow_negative_numbers = true)]
    pub min_parents: Option<i64>,
    /// Only commits with at most <n> parents.
    #[arg(long, value_name = "n", overrides_with = "max_parents", allow_negative_numbers = true)]
    pub max_parents: Option<i64>,
    #[arg(long, hide = true, overrides_with_all = ["min_parents", "merges"])]
    pub no_min_parents: bool,
    #[arg(long, hide = true, overrides_with_all = ["max_parents", "no_merges"])]
    pub no_max_parents: bool,
    /// Of merges, follow only the first parent: the branch into which the others were merged.
    #[arg(long)]
    pub first_parent: bool,
    /// Only the commits that are named, and not their history: sorted by time, or as they are given with =unsorted.
    #[arg(long, value_name = "sorted|unsorted", num_args = 0..=1, require_equals = true, default_missing_value = "sorted",
          value_parser = ["sorted", "unsorted"], overrides_with_all = ["no_walk", "do_walk"])]
    pub no_walk: Option<String>,
    #[arg(long, hide = true, overrides_with_all = ["no_walk", "do_walk"])]
    pub do_walk: bool,
    /// The oldest commit first.
    #[arg(long)]
    pub reverse: bool,
    /// No commit before its children, and otherwise the newest first.
    #[arg(long, overrides_with_all = ["date_order", "author_date_order", "topo_order"])]
    pub date_order: bool,
    /// The same with the time when the change was made.
    #[arg(long, overrides_with_all = ["date_order", "author_date_order", "topo_order"])]
    pub author_date_order: bool,
    /// No commit before its children, and the commits of a branch stay together.
    #[arg(long, overrides_with_all = ["date_order", "author_date_order", "topo_order"])]
    pub topo_order: bool,
    /// For A...B, show with < and > on which side a commit is.
    #[arg(long)]
    pub left_right: bool,
    /// For A...B, only the commits of A.
    #[arg(long, conflicts_with_all = ["right_only", "cherry"])]
    pub left_only: bool,
    /// For A...B, only the commits of B.
    #[arg(long)]
    pub right_only: bool,
    /// For A...B, leave out commits that make the same change as one on the other side.
    #[arg(long, conflicts_with = "cherry_mark")]
    pub cherry_pick: bool,
    /// For A...B, mark commits that make the same change as one on the other side with =, and others with +.
    #[arg(long)]
    pub cherry_mark: bool,
    /// Short for --right-only --cherry-mark --no-merges.
    #[arg(long)]
    pub cherry: bool,
    /// Then show the parents of the last commits, too, marked with -.
    #[arg(long)]
    pub boundary: bool,
    /// Only commits between A and B in A..B: those that have A in their history. Or what has to do with the commit given here.
    #[arg(long, value_name = "commit", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub ancestry_path: Vec<String>,
}

/// The patterns of `--author`, `--committer` and `--grep`.
pub struct Filter {
    searched: Rc<Searched>,
    all: bool,
    invert: bool,
    /// The names to look for are those from `.mailmap`.
    mailmap: Option<gix::mailmap::Snapshot>,
}

impl Filter {
    fn new(repo: &Repo, choice: &Choice, mailmap: bool) -> Result<Option<Filter>> {
        let syntax = match () {
            _ if choice.basic_regexp => Syntax::Basic,
            _ if choice.extended_regexp => Syntax::Extended,
            _ if choice.fixed_strings => Syntax::Fixed,
            _ if choice.perl_regexp => Syntax::Perl,
            _ => repo.pattern_syntax()?.unwrap_or(Syntax::Basic),
        };
        let patterns = |texts: &[String]| -> Result<Vec<Pattern>> {
            texts.iter().map(|text| Pattern::new(text, syntax, choice.regexp_ignore_case, false)).collect()
        };
        let filter = Filter {
            searched: Rc::new(Searched {
                author: patterns(&choice.author)?,
                committer: patterns(&choice.committer)?,
                message: patterns(&choice.grep)?,
            }),
            all: choice.all_match,
            invert: choice.invert_grep,
            mailmap: mailmap.then(|| repo.git().open_mailmap()),
        };
        let Searched { author, committer, message } = filter.searched.as_ref();
        let is_empty = [author, committer, message].iter().all(|patterns| patterns.is_empty());
        Ok((!is_empty).then_some(filter))
    }

    /// What it looks for.
    pub fn searched(&self) -> Rc<Searched> {
        self.searched.clone()
    }

    /// `notes` gives the notes of a commit, if they are shown.
    pub fn passes(&self, commit: &CommitInfo, notes: &dyn Fn(ObjectId) -> Result<String>) -> Result<bool> {
        let Searched { author, committer, message } = self.searched.as_ref();
        let is_person = |patterns: &[Pattern], name: &str, email: &str| -> Result<bool> {
            if patterns.is_empty() {
                return Ok(true);
            }
            let person = gix::actor::SignatureRef { name: name.into(), email: email.into(), time: "0 +0000" };
            let line = match self.mailmap.as_ref().and_then(|mailmap| mailmap.try_resolve(person)) {
                Some(new) => format!("{} <{}>", new.name, new.email),
                None => format!("{name} <{email}>"),
            };
            any(patterns, |pattern| pattern.is_match(&line))
        };
        let notes = if message.is_empty() { String::new() } else { notes(commit.id)? };
        let is_found =
            |pattern: &Pattern| any(commit.message.lines().chain(notes.lines()), |line| pattern.is_match(line));
        let has_message = match message.is_empty() {
            true => true,
            // (As in Git, `--invert-grep` leaves out what any of them finds.)
            false if self.all && !self.invert => !any(message, |pattern| Ok(!is_found(pattern)?))?,
            false => any(message, is_found)? != self.invert,
        };
        Ok(has_message
            && is_person(author, &commit.author_name, &commit.author_email)?
            && is_person(committer, &commit.committer_name, &commit.committer_email)?)
    }
}

/// `Iterator::any` for a test that can fail.
/// As in Git, a number below zero stands for nothing.
fn from_zero(n: Option<i64>) -> Option<usize> {
    n.and_then(|n| usize::try_from(n).ok())
}

/// The value of `--abbrev`: 0 stands for Git's choice, which is without a number, and `usize::MAX` for the whole id.
fn digits(text: &str) -> Result<usize, std::num::ParseIntError> {
    let n = if text.is_empty() { Some(0) } else { from_zero(Some(text.parse()?)).map(|n| n.max(4)) };
    Ok(n.unwrap_or(usize::MAX))
}

fn any<T>(items: impl IntoIterator<Item = T>, mut test: impl FnMut(T) -> Result<bool>) -> Result<bool> {
    for item in items {
        if test(item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the command line asks for.
pub struct Asked {
    /// The revisions, or `None` if nothing says where to start.
    pub revisions: Option<Revisions>,
    /// The names of the `tips`, and after them those of the `hidden` commits.
    pub sources: Vec<String>,
    /// Files and folders of a commit, such as `HEAD:src`, with their paths. `true`: they are to be left out.
    pub objects: Vec<(names::Named, BString, bool)>,
    pub paths: Vec<String>,
}

/// The names of the commits for which `spec` stands, first of the `tips` and then of the `hidden` ones: `B` and `A` for `A..B`.
pub fn sources_of(spec: &str, commits: &Revisions) -> [Vec<String>; 2] {
    let or_head = |name: &str| if name.is_empty() { "HEAD".to_owned() } else { name.to_owned() };
    let Revisions { tips, hidden, .. } = commits;
    let spec = spec.trim_start_matches('^');
    match spec.split_once("..") {
        // Nobody named the commits where the two sides part.
        Some((from, to)) if to.starts_with('.') && tips.len() == 2 => {
            [vec![or_head(from), or_head(&to[1..])], hidden.iter().map(|id| id.to_string()).collect()]
        }
        Some((from, to)) if (tips.len(), hidden.len()) == (1, 1) => [vec![or_head(to)], vec![or_head(from)]],
        _ => {
            let end = ["^!", "^@"].iter().find_map(|end| spec.strip_suffix(end));
            let name = end.or(spec.rsplit_once("^-").map(|(name, _)| name)).unwrap_or(spec);
            [tips, hidden].map(|commits| vec![name.to_owned(); commits.len()])
        }
    }
}

impl Choice {
    pub fn asked(&self, ctx: &Ctx, repo: &Repo, after_dashes: &[String]) -> Result<Asked> {
        let names: Vec<String> = self
            .starts
            .0
            .iter()
            .filter_map(|start| match start {
                Start::Name(name) => Some(name.clone()),
                _ => None,
            })
            .collect();
        let mut found = Vec::new();
        let paths = super::history::names_then_paths(ctx, &names, after_dashes, |name| {
            // `^` before a commit is read together with it, but not before a file.
            let (is_hidden, spec) = match name.strip_prefix('^') {
                Some(spec) if spec.contains([':', '{']) => (true, spec),
                _ => (false, name),
            };
            found.push(match repo.named(&ctx.cwd, spec)? {
                names::Named::Commits(revisions) => {
                    let revisions = if is_hidden { revisions.negated() } else { revisions };
                    (name.to_owned(), revisions, None)
                }
                object => (name.to_owned(), Revisions::default(), Some((object, is_hidden))),
            });
            Ok(())
        })?;
        let mut found = found.into_iter();
        let mut all: Option<Revisions> = None;
        let (mut sources, mut sources_of_hidden, mut objects) = (Vec::new(), Vec::new(), Vec::new());
        let (mut is_negated, mut excluded) = (false, Vec::new());
        for start in &self.starts.0 {
            let revisions = match start {
                Start::Not => {
                    is_negated = !is_negated;
                    continue;
                }
                Start::Exclude(pattern) => {
                    excluded.push(pattern.clone());
                    continue;
                }
                Start::Name(_) => match found.next() {
                    Some((name, revisions, object)) => {
                        let [mut tips, mut hidden] = sources_of(&name, &revisions);
                        let mut revisions = revisions;
                        if is_negated {
                            std::mem::swap(&mut tips, &mut hidden);
                            revisions = revisions.negated();
                        }
                        sources.extend(tips);
                        sources_of_hidden.extend(hidden);
                        if let Some((object, is_hidden)) = object {
                            let path = names::split_path(&name).map_or("", |(_, path)| path);
                            objects.push((object, path.into(), is_hidden != is_negated));
                        }
                        revisions
                    }
                    // It's a path, and so is everything after it.
                    None => continue,
                },
                _ => {
                    let (names, tips): (Vec<String>, _) =
                        refs(repo, start, &std::mem::take(&mut excluded))?.into_iter().unzip();
                    let revisions = Revisions { tips, ..Default::default() };
                    if is_negated {
                        sources_of_hidden.extend(names);
                        revisions.negated()
                    } else {
                        sources.extend(names);
                        revisions
                    }
                }
            };
            all.get_or_insert_default().extend(revisions);
        }
        sources.extend(sources_of_hidden);
        Ok(Asked { revisions: all, sources, objects, paths })
    }

    /// The tag objects among what the command line names, each once and with the name that is in it: also those that a tag points to.
    pub fn tags(&self, repo: &Repo) -> Result<Vec<(ObjectId, BString)>> {
        let (mut is_negated, mut excluded, mut found) = (false, Vec::new(), Vec::new());
        for start in &self.starts.0 {
            let ids: Vec<ObjectId> = match start {
                Start::Not => {
                    is_negated = !is_negated;
                    continue;
                }
                Start::Exclude(pattern) => {
                    excluded.push(pattern.clone());
                    continue;
                }
                // (Ranges and paths aren't tags.)
                Start::Name(name) => repo.rev_parse(name).into_iter().collect(),
                _ => targets(repo, start, &std::mem::take(&mut excluded))?.into_iter().map(|(_, id)| id).collect(),
            };
            for mut id in ids.into_iter().filter(|_| !is_negated) {
                while let Ok(tag) = repo.git().find_tag(id) {
                    let tag = tag.decode()?;
                    if !found.iter().any(|(known, _)| *known == id) {
                        found.push((id, tag.name.to_owned()));
                    }
                    id = tag.target();
                }
            }
        }
        Ok(found)
    }

    /// The patterns, if there are any. `mailmap`: do they look at the names from `.mailmap`?
    pub fn filter(&self, repo: &Repo, mailmap: bool) -> Result<Option<Filter>> {
        Filter::new(repo, self, mailmap)
    }

    /// The other conditions. `revisions` and `paths` are left to the caller.
    pub fn query(&self, repo: &Repo) -> Result<LogQuery<'_>> {
        let time = |text: &Option<String>| text.as_deref().map(dates::parse);
        let ancestry =
            self.ancestry_path.iter().filter(|name| !name.is_empty()).map(|name| repo.rev_parse_commit(name));
        let ancestry = ancestry.collect::<Result<Vec<_>>>()?;
        Ok(LogQuery {
            // As in Git, a number below zero is no limit.
            skip: from_zero(self.skip).unwrap_or(0),
            limit: from_zero(self.max_count),
            reverse: self.reverse,
            order: match () {
                _ if self.topo_order => Order::Topological,
                _ if self.date_order => Order::Date,
                _ if self.author_date_order => Order::AuthorDate,
                _ => Order::Newest,
            },
            no_walk: self.no_walk.as_deref().filter(|_| !self.walks_again.0).map(|how| how == "sorted"),
            first_parent: self.first_parent,
            min_parents: match self.min_parents {
                None if self.merges => 2,
                least => from_zero(least).unwrap_or(0),
            },
            max_parents: match self.max_parents {
                None => (self.no_merges || self.cherry).then_some(1),
                most => from_zero(most),
            },
            since: self.max_age.or(time(&self.since)),
            until: self.min_age.or(time(&self.until)),
            side: match () {
                _ if self.left_only => Some(veyra_core::log::Mark::Left),
                _ if self.right_only || self.cherry => Some(veyra_core::log::Mark::Right),
                _ => None,
            },
            same: match () {
                _ if self.cherry_pick => Same::LeaveOut,
                _ if self.cherry_mark || self.cherry => Same::Mark,
                _ => Same::Show,
            },
            ancestry: (!self.ancestry_path.is_empty()).then_some(ancestry),
            boundary: self.boundary,
            ..LogQuery::default()
        })
    }
}

/// The commits of those refs that `start` names, without what `excluded` matches.
fn refs(repo: &Repo, start: &Start, excluded: &[String]) -> Result<Vec<(String, ObjectId)>> {
    // (A tag can also stand for something else than a commit.)
    let commit = |(name, id)| Some((name, repo.peel_to_commit(id).ok()?));
    let mut tips: Vec<_> = targets(repo, start, excluded)?.into_iter().filter_map(commit).collect();
    if *start == Start::All {
        tips.extend(repo.head_commit_id()?.map(|id| ("HEAD".to_owned(), id)));
    }
    Ok(tips)
}

/// All refs and what they point to, also those that stand for another ref, such as `refs/remotes/origin/HEAD`.
fn names_of_refs(repo: &Repo) -> Result<BTreeMap<String, ObjectId>> {
    let mut refs = repo.read_refs()?;
    for (name, target) in &refs.symbolic {
        if let Some(id) = refs.plain.get(target).copied() {
            refs.plain.insert(name.clone(), id);
        }
    }
    Ok(refs.plain)
}

/// The refs that `start` names, and what they point to.
fn targets(repo: &Repo, start: &Start, excluded: &[String]) -> Result<Vec<(String, ObjectId)>> {
    let (dir, pattern) = match start {
        Start::Branches(pattern) => ("refs/heads/", pattern.clone()),
        Start::Tags(pattern) => ("refs/tags/", pattern.clone()),
        Start::Remotes(pattern) => ("refs/remotes/", pattern.clone()),
        Start::Glob(pattern) => {
            ("", if pattern.starts_with("refs/") { pattern.clone() } else { format!("refs/{pattern}") })
        }
        _ => ("", String::new()),
    };
    // Without wildcards, it is a folder.
    let pattern = match pattern.is_empty() || has_wildcards(&pattern) {
        true => pattern,
        false => format!("{}/*", pattern.trim_end_matches('/')),
    };
    let is_wanted = |name: &str| {
        let short = name.strip_prefix(dir)?;
        let is_chosen = pattern.is_empty() || matches(&pattern, short);
        (is_chosen && !excluded.iter().any(|exclude| matches(exclude, short))).then(|| short.to_owned())
    };
    Ok(names_of_refs(repo)?.into_iter().filter_map(|(name, id)| Some((is_wanted(&name)?, id))).collect())
}

fn has_wildcards(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// Does `pattern` match all of `name`? `*` also stands for text with a `/`.
fn matches(pattern: &str, name: &str) -> bool {
    use veyra_core::gix::glob::wildmatch;
    wildmatch(pattern.into(), name.into(), wildmatch::Mode::empty())
}

/// `--pretty`, `--format` and `--oneline`: the last one counts.
#[derive(Debug, Clone, Default)]
pub struct Pretty {
    pub format: Option<String>,
    /// `--oneline` shortens the ids, too, unless `--no-abbrev-commit` comes after it.
    pub oneline: bool,
}

impl Args for Pretty {
    fn augment_args(command: Command) -> Command {
        let pretty = Arg::new("pretty")
            .long("pretty")
            .visible_alias("format")
            .action(ArgAction::Append)
            .value_name("format")
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("medium")
            .help("Write commits as oneline, short, medium, full, fuller, reference, email or raw, as a format from the settings (pretty.<name>), or with placeholders, such as --format='%h %an: %s'");
        let oneline = Arg::new("oneline")
            .long("oneline")
            .action(ArgAction::Append)
            .num_args(0)
            .default_missing_value("oneline")
            .help("Each commit in one line, with a short id");
        command.arg(pretty).arg(oneline)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Pretty {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let values = |id: &str| -> Vec<(usize, String)> {
            let values = matches.get_many::<String>(id).into_iter().flatten().cloned();
            matches.indices_of(id).into_iter().flatten().zip(values).collect()
        };
        let oneline = values("oneline");
        let is_given = matches.value_source("no_abbrev_commit") == Some(ValueSource::CommandLine);
        let whole_ids = matches.indices_of("no_abbrev_commit").filter(|_| is_given).and_then(Iterator::max);
        let is_oneline = oneline.iter().map(|(at, _)| *at).max() > whole_ids;
        let last = values("pretty").into_iter().chain(oneline).max_by_key(|(at, _)| *at);
        Ok(Pretty { format: last.map(|(_, format)| format), oneline: is_oneline })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// How the commits are written.
#[derive(Args, Debug, Default)]
pub struct Look {
    #[command(flatten)]
    pub pretty: Pretty,
    /// Write dates as default, short, iso, iso-strict, rfc, relative, human, unix or raw, with -local in the time zone of this
    /// computer, or as --date=format:'%d.%m.%Y'.
    #[arg(long, value_name = "format", overrides_with = "date")]
    pub date: Option<String>,
    /// Short for --date=relative.
    #[arg(long, hide = true, conflicts_with = "date")]
    pub relative_date: bool,
    /// Short ids.
    #[arg(long, overrides_with = "no_abbrev_commit")]
    pub abbrev_commit: bool,
    /// Whole ids.
    #[arg(long, overrides_with = "abbrev_commit")]
    pub no_abbrev_commit: bool,
    /// How many digits short ids have at least.
    #[arg(long, value_name = "n", num_args = 0..=1, require_equals = true, default_missing_value = "", value_parser = digits, overrides_with_all = ["abbrev", "no_abbrev"])]
    pub abbrev: Option<usize>,
    #[arg(long, hide = true, overrides_with_all = ["abbrev", "no_abbrev"])]
    pub no_abbrev: bool,
    /// Show the branches and tags that stand for a commit: short, full (refs/heads/main), auto (only on a terminal) or no.
    #[arg(long, value_name = "how", num_args = 0..=1, require_equals = true, default_missing_value = "short", overrides_with_all = ["decorate", "no_decorate"])]
    pub decorate: Option<String>,
    #[arg(long, overrides_with_all = ["decorate", "no_decorate"])]
    pub no_decorate: bool,
    /// Of the branches and tags, show only those that match, such as refs/tags or 'refs/heads/fix/*'.
    #[arg(long, value_name = "pattern")]
    pub decorate_refs: Vec<String>,
    /// Don't show the branches and tags that match.
    #[arg(long, value_name = "pattern")]
    pub decorate_refs_exclude: Vec<String>,
    /// Check the signatures of the commits, and show what the program for that says.
    #[arg(long, overrides_with = "no_show_signature")]
    pub show_signature: bool,
    #[arg(long, hide = true, overrides_with = "show_signature")]
    pub no_show_signature: bool,
    /// Show the notes, also from another ref: --notes=build.
    #[arg(long, value_name = "ref", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub notes: Vec<String>,
    #[arg(long)]
    pub no_notes: bool,
    /// Show after each id which name on the command line led to the commit.
    #[arg(long)]
    pub source: bool,
    /// Use the names in .mailmap (the default), or not.
    #[arg(long, visible_alias = "use-mailmap", overrides_with = "no_mailmap")]
    pub mailmap: bool,
    #[arg(long, visible_alias = "no-use-mailmap", overrides_with = "mailmap")]
    pub no_mailmap: bool,
    /// Colours: always, never or auto (only on a terminal).
    #[arg(long, value_name = "when", num_args = 0..=1, require_equals = true, default_missing_value = "always", overrides_with_all = ["color", "no_color"])]
    pub color: Option<String>,
    #[arg(long, overrides_with_all = ["color", "no_color"])]
    pub no_color: bool,
}

/// Which settings a command follows for the look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settings {
    /// `format.pretty`, `log.date`, `log.decorate` and so on.
    All,
    /// The same without `format.pretty`.
    NotFormat,
    /// None, as it is for scripts: `rev-list`. There are also no notes, no names from `.mailmap`, and no other changes to what the
    /// commit says.
    None,
}

/// What a command does if nothing on the command line says otherwise.
pub struct Defaults {
    pub settings: Settings,
    pub format: Format,
    pub short_ids: bool,
}

impl Look {
    /// How to write the commits. `is_terminal`: is the output one?
    pub fn style(&self, repo: &Repo, defaults: Defaults, is_terminal: bool) -> Result<Style> {
        let is_for_scripts = defaults.settings == Settings::None;
        let setting = |key: &str| repo.config_get(key).filter(|_| !is_for_scripts);
        let is_set = |key: &str| !is_for_scripts && repo.config_bool(key) == Some(true);
        let alias = |name: &str| repo.config_get(&format!("pretty.{name}"));
        let asked = self.pretty.format.clone();
        let usual = || setting("format.pretty").filter(|_| defaults.settings == Settings::All);
        let format = match asked.clone().or_else(usual) {
            Some(text) => Format::parse(&text, &alias)?,
            None => defaults.format,
        };
        let date = match self.relative_date {
            true => Some("relative".to_owned()),
            false => self.date.clone().or_else(|| setting("log.date")),
        };
        let decorate = match (&self.decorate, self.no_decorate) {
            (_, true) => "no".to_owned(),
            (Some(how), _) if ["short", "full", "auto", "no"].contains(&how.as_str()) => how.clone(),
            (Some(how), _) => bail!("invalid --decorate option: '{how}' (it can be short, full, auto or no)"),
            (None, false) => match setting("log.decorate").as_deref() {
                None => "auto".into(),
                Some(how @ ("short" | "full" | "auto")) => how.into(),
                Some(_) => if is_set("log.decorate") { "short" } else { "no" }.into(),
            },
        };
        let colour = match (self.color.as_deref(), self.no_color) {
            (_, true) | (Some("never"), _) => false,
            (Some("always"), _) => true,
            (Some("auto"), _) => ui::has_colours(),
            // As for a diff, `color.diff` comes before `color.ui`.
            (None, _) => match setting("color.diff").or_else(|| setting("color.ui")).as_deref() {
                Some("always") => true,
                Some("never" | "false" | "no" | "off" | "0" | "") => false,
                _ => ui::has_colours(),
            },
            (Some(when), _) => bail!("invalid --color option: '{when}' (it can be always, never or auto)"),
        };
        let shows_labels = decorate != "no" && (decorate != "auto" || is_terminal);
        Ok(Style {
            // Placeholders such as %d show them also if nothing asked for them.
            labels: match shows_labels || matches!(&format, Format::Custom { text, .. } if has_labels(text)) {
                true => self.labels(repo, decorate == "full", is_for_scripts)?,
                false => HashMap::new(),
            },
            decorate: shows_labels,
            dates: date.as_deref().map(|date| DateFormat::parse(date, is_terminal)).transpose()?.unwrap_or_default(),
            has_dates: date.is_some(),
            short_ids: !self.no_abbrev
                && (self.abbrev_commit
                    || self.pretty.oneline
                    || !self.no_abbrev_commit && (defaults.short_ids || is_set("log.abbrevCommit"))),
            abbrev: if self.no_abbrev { usize::MAX } else { self.abbrev.unwrap_or(0) },
            colour,
            notes: if is_for_scripts { Vec::new() } else { self.notes_refs(repo, &format, asked.is_some())? },
            show_source: self.source,
            encodes_mails: !is_for_scripts,
            show_signature: !is_for_scripts
                && !self.no_show_signature
                && (self.show_signature || is_set("log.showSignature")),
            tabs: is_for_scripts.then_some(0),
            mailmap: !is_for_scripts && self.maps_names(repo),
            encoding: repo.config_get("i18n.logOutputEncoding").or_else(|| repo.config_get("i18n.commitEncoding")),
            searched: None,
            format,
        })
    }

    /// Are names replaced by those in `.mailmap`?
    pub fn maps_names(&self, repo: &Repo) -> bool {
        !self.no_mailmap && (self.mailmap || repo.config_bool("log.mailmap") != Some(false))
    }

    /// The refs of the notes to show, with the titles above them.
    fn notes_refs(&self, repo: &Repo, format: &Format, was_asked: bool) -> Result<Vec<(String, String)>> {
        let default = repo.notes_ref();
        let whole = |name: &str| match name {
            _ if name.starts_with("refs/notes/") => name.to_owned(),
            _ if name.starts_with("notes/") => format!("refs/{name}"),
            _ => format!("refs/notes/{name}"),
        };
        let is_plain =
            matches!(format, Format::Named(Named::Medium | Named::Full | Named::Fuller | Named::Raw | Named::Short));
        let wants_default = match self.notes.is_empty() {
            true if self.no_notes => false,
            true => match format {
                Format::Custom { text, .. } => has_notes(text),
                _ => is_plain && !was_asked,
            },
            false => self.notes.iter().any(String::is_empty),
        };
        let mut patterns: Vec<String> = Vec::new();
        if wants_default {
            patterns.push(default.clone());
            patterns.extend(repo.config_strings("notes.displayRef"));
        }
        patterns.extend(self.notes.iter().filter(|name| !name.is_empty()).map(|name| whole(name)));
        let mut found: Vec<(String, String)> = Vec::new();
        for pattern in patterns {
            let names: Vec<String> = match has_wildcards(&pattern) {
                true => repo.all_refs()?.into_keys().filter(|name| matches(&pattern, name)).collect(),
                false => vec![pattern],
            };
            for name in names {
                let title = match name.strip_prefix("refs/notes/") {
                    _ if name == "refs/notes/commits" => "Notes:".to_owned(),
                    Some(short) => format!("Notes ({short}):"),
                    None => format!("Notes ({name}):"),
                };
                if !found.iter().any(|(known, _)| *known == name) {
                    found.push((name, title));
                }
            }
        }
        Ok(found)
    }

    /// The names of the commits, in Git's order: HEAD, its branch, tags, the stash, remote branches, other refs, branches.
    fn labels(&self, repo: &Repo, whole: bool, all: bool) -> Result<HashMap<ObjectId, Vec<Label>>> {
        let hidden = if all { Vec::new() } else { repo.config_strings("log.excludeDecoration") };
        // As in Git, other refs are only shown if something says which refs to show, or if there are no settings.
        let has_choice =
            [&self.decorate_refs, &self.decorate_refs_exclude, &hidden].iter().any(|list| !list.is_empty());
        let is_shown = |name: &str| {
            let is_match = |pattern: &String| {
                let pattern = pattern.trim_end_matches('/');
                match has_wildcards(pattern) {
                    true => matches(pattern, name),
                    false => name.strip_prefix(pattern).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
                }
            };
            let is_asked = self.decorate_refs.iter().any(is_match);
            (is_asked || self.decorate_refs.is_empty())
                && !self.decorate_refs_exclude.iter().any(is_match)
                && (is_asked || !hidden.iter().any(is_match))
        };
        let head = repo.head_state()?;
        let mut found: HashMap<ObjectId, Vec<Label>> = HashMap::new();
        let mut add = |id: ObjectId, kind: LabelKind, name: &str, dir: &str| {
            let name = if whole { name } else { name.strip_prefix(dir).unwrap_or(name) };
            found.entry(id).or_default().push(Label { kind, name: name.to_owned() });
        };
        for (name, id) in names_of_refs(repo)?.into_iter().rev() {
            let (kind, dir) = match () {
                _ if name.starts_with("refs/heads/") => (LabelKind::Branch, "refs/heads/"),
                _ if name.starts_with("refs/tags/") => (LabelKind::Tag, "refs/tags/"),
                _ if name.starts_with("refs/remotes/") => (LabelKind::Remote, "refs/remotes/"),
                _ if name == "refs/stash" => (LabelKind::Stash, ""),
                _ if all || has_choice => (LabelKind::Other, ""),
                _ => continue,
            };
            if is_shown(&name)
                && let Ok(commit) = repo.peel_to_commit(id)
            {
                let is_current = matches!(&head, HeadState::Branch { name: branch, .. } if *branch == name);
                add(commit, if is_current { LabelKind::Current } else { kind }, &name, dir);
            }
        }
        if let Some(id) = head.commit().filter(|_| is_shown("HEAD")) {
            add(id, LabelKind::Head, "HEAD", "");
        }
        for labels in found.values_mut() {
            labels.sort_by_key(|label| match label.kind {
                LabelKind::Head => 0,
                LabelKind::Current => 1,
                // They are sorted already.
                _ => 2,
            });
        }
        Ok(found)
    }
}
