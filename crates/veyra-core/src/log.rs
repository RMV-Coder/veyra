//! What `log` shows: ranges of revisions, the order of the commits, and which of them change a path.
//!
//! The rules are those of Git's documentation: gitrevisions(7), and "Commit Ordering" and "History
//! Simplification" in git-log(1).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteVec};
use gix::objs::WriteTo;

use crate::Repo;
use crate::commit::CommitInfo;
use crate::diff::NewSide;
use crate::worktree::Pathspec;

/// A set of commits: those that can be reached from `tips`, but not from `hidden`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Revisions {
    /// Where the history starts, in the order of the command line.
    pub tips: Vec<ObjectId>,
    /// These commits are left out, and everything before them.
    pub hidden: Vec<ObjectId>,
    /// Commits that were read to find the `hidden` ones of `A...B`. What is known before the walk can
    /// decide which side of a merge it follows, see `Walk::simplify`.
    pub read: Vec<ObjectId>,
    /// The `A` of each `A...B`. They are among the `tips`, too.
    pub left: Vec<ObjectId>,
}

impl Revisions {
    /// Add `other`, as if it came next on the command line.
    pub fn extend(&mut self, other: Revisions) {
        self.tips.extend(other.tips);
        self.hidden.extend(other.hidden);
        self.read.extend(other.read);
        self.left.extend(other.left);
    }

    /// The same revisions, but what was asked for is hidden and the other way round, as after `--not`.
    pub fn negated(self) -> Revisions {
        Revisions { tips: self.hidden, hidden: self.tips, read: self.read, left: Vec::new() }
    }
}

/// The order in which [`Repo::log_query`] gives the commits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// The newest first, as the walk comes across them. If a clock was wrong, a commit can come before its child.
    #[default]
    Newest,
    /// `--date-order`: the newest first, but no commit before its children.
    Date,
    /// `--author-date-order`: the same with the time when the change was made.
    AuthorDate,
    /// `--topo-order`: no commit before its children, and the commits of a branch stay together.
    Topological,
}

/// How [`Repo::log_query`] treats commits of one side of `A...B` that make the same change as one of the other side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Same {
    #[default]
    Show,
    /// `--cherry-mark`
    Mark,
    /// `--cherry-pick`
    LeaveOut,
}

/// What is special about a commit in the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mark {
    /// Nothing. In `A...B` it is on the side of `B`.
    #[default]
    Right,
    /// In `A...B`, it is on the side of `A`.
    Left,
    /// There is one with the same change on the other side.
    Same,
    /// It isn't in the range, but a parent of a commit that is. In `A...B`, it can also be on the side of `A`.
    Boundary { is_left: bool },
}

/// What [`LogEntry::links`] has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Links {
    /// Nothing.
    #[default]
    None,
    /// The commits with which a graph connects this one: its parents, as far as they are shown.
    Lines,
    /// All parents, also those that aren't shown.
    Parents,
    /// The commits of which this one is a parent, the oldest first, also those that aren't shown.
    Children,
}

/// Is this commit one of those that are asked for?
pub type CommitFilter<'a> = dyn Fn(&CommitInfo) -> Result<bool> + 'a;

/// What [`Repo::log_query`] looks for.
#[derive(Default)]
pub struct LogQuery<'a> {
    pub revisions: Revisions,
    /// Only commits that change something in these paths.
    pub paths: Option<&'a Pathspec>,
    /// Only commits for which this is true.
    pub filter: Option<&'a CommitFilter<'a>>,
    /// Leave out this many commits at the start, and give at most `limit` of the others.
    pub skip: usize,
    pub limit: Option<usize>,
    /// The other way round, once `skip` and `limit` have chosen the commits.
    pub reverse: bool,
    pub order: Order,
    /// Only the commits that are given, and not their history. Without `Order`s, they come as they are given if this is
    /// `Some(false)`, and sorted if it is `Some(true)`. Those that are hidden are left out.
    pub no_walk: Option<bool>,
    /// Follow only the first parent of merges.
    pub first_parent: bool,
    /// Only commits with at least and with at most so many parents.
    pub min_parents: usize,
    pub max_parents: Option<usize>,
    /// Stop at commits that are older than this.
    pub since: Option<i64>,
    /// Only commits that aren't newer than this.
    pub until: Option<i64>,
    /// Only the commits of this side of `A...B`, [`Mark::Left`] or [`Mark::Right`].
    pub side: Option<Mark>,
    pub same: Same,
    /// Only commits that are an ancestor or a descendant of one of these. If there are none here, of what is hidden.
    pub ancestry: Option<Vec<ObjectId>>,
    /// Then give the parents of the commits, too, as far as they aren't among them.
    pub boundary: bool,
    /// What to find out for [`LogEntry::links`].
    pub links: Links,
}

/// A commit that [`Repo::log_query`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub id: ObjectId,
    /// Its parents or children, see [`LogQuery::links`]. Instead of a parent that doesn't change the paths, it's the next one
    /// that does.
    pub links: Vec<ObjectId>,
    pub mark: Mark,
    /// Which revision led to this commit: its place among the `tips`, or after all of them among the `hidden`.
    pub source: Option<usize>,
}

impl Repo {
    /// The commits that `spec` stands for: a revision, `^A`, `A..B`, `A...B`, `A^@`, `A^!` or `A^-<n>`.
    pub fn revisions(&self, spec: &str) -> Result<Revisions> {
        // `..` alone is a path.
        let Some((from, to)) = spec.split_once("..").filter(|_| spec != "..") else {
            return self.revisions_without_range(spec);
        };
        let commit = |end: &str| -> Result<ObjectId> {
            let end = if end.is_empty() { "HEAD" } else { end };
            match self.revisions_without_range(end)? {
                Revisions { tips, hidden, .. } if tips.len() == 1 && hidden.is_empty() => Ok(tips[0]),
                _ => bail!("'{end}' can't be the start or the end of a range"),
            }
        };
        let range = || -> Result<Revisions> {
            let Some(to) = to.strip_prefix('.') else {
                return Ok(Revisions { hidden: vec![commit(from)?], tips: vec![commit(to)?], ..Default::default() });
            };
            let tips = vec![commit(from)?, commit(to)?];
            let commit_graph = self.git.commit_graph_if_enabled()?;
            let mut commits = self.git.revision_graph(commit_graph.as_ref());
            let bases = self.git.merge_bases_many_with_graph(tips[0], &tips[1..], &mut commits)?;
            let hidden = bases.into_iter().map(|id| id.detach()).collect();
            let left = vec![tips[0]];
            Ok(Revisions { tips, hidden, read: commits.detach().into_keys().collect(), left })
        };
        // The dots can also be in the text that a commit is searched by, as in `:/wait... what`.
        range().or_else(|err| self.revisions_without_range(spec).map_err(|_| anyhow!("{err} (in '{spec}')")))
    }

    fn revisions_without_range(&self, spec: &str) -> Result<Revisions> {
        let (negated, spec) = spec.strip_prefix('^').map_or((false, spec), |spec| (true, spec));
        let with_parents = |spec: &str| -> Result<(ObjectId, Vec<ObjectId>)> {
            let id = self.rev_parse_commit(spec)?;
            let parents = match self.shallow_boundary()?.contains(&id) {
                true => Vec::new(),
                false => self.git.find_commit(id)?.parent_ids().map(|id| id.detach()).collect(),
            };
            Ok((id, parents))
        };
        let (tips, hidden) = if let Some(spec) = spec.strip_suffix("^@") {
            (with_parents(spec)?.1, Vec::new())
        } else if let Some(spec) = spec.strip_suffix("^!") {
            let (id, parents) = with_parents(spec)?;
            (vec![id], parents)
        } else if let Some((spec, n)) = split_parent_number(spec) {
            let (id, parents) = with_parents(spec)?;
            let parent = n.checked_sub(1).and_then(|i| parents.get(i));
            (vec![id], vec![*parent.with_context(|| format!("'{spec}' has no parent {n}"))?])
        } else {
            (vec![self.rev_parse_commit(spec)?], Vec::new())
        };
        let (tips, hidden) = if negated { (hidden, tips) } else { (tips, hidden) };
        Ok(Revisions { tips, hidden, ..Default::default() })
    }

    /// The commits where the history of a shallow clone ends. Their parents are missing.
    pub fn shallow_boundary(&self) -> Result<HashSet<ObjectId>> {
        Ok(self.git.shallow_commits()?.map(|commits| commits.iter().copied().collect()).unwrap_or_default())
    }

    /// The commits that `query` asks for, in the order in which `log` shows them.
    pub fn log_query(&self, query: &LogQuery) -> Result<Vec<LogEntry>> {
        let commit_graph = self.git.commit_graph_if_enabled()?;
        let mut walk = Walk::new(self, commit_graph.as_ref(), query)?;
        let limit = query.limit.unwrap_or(usize::MAX);
        let mut left = HashSet::new();
        let mut same = HashSet::new();
        let mut order = Vec::new();
        let mut ends = vec![None; walk.nodes.len()];

        let given = query.no_walk;
        let needs_all = match query.links {
            Links::None => false,
            Links::Parents => query.paths.is_some(),
            Links::Lines | Links::Children => true,
        };
        let is_simple =
            query.revisions.left.is_empty() && query.side != Some(Mark::Left) && query.ancestry.is_none() && !needs_all;
        let has_start = given.is_some() || !query.revisions.hidden.is_empty();
        if query.ancestry.as_ref().is_some_and(Vec::is_empty) && !has_start {
            bail!("--ancestry-path needs a commit where the range starts, such as A in A..B");
        }
        let mut children: HashMap<usize, Vec<ObjectId>> = HashMap::new();
        let mut chosen = Vec::new();
        if let Some(sorted) = given {
            order = walk.given(&query.revisions.tips, sorted)?;
            order.retain(|n| !query.revisions.hidden.contains(&walk.nodes[*n].id));
        } else if query.revisions.hidden.is_empty() && is_simple && query.order == Order::Newest {
            // The walk comes across the commits in the order that is asked for, so it can stop at the limit.
            let mut skip = query.skip;
            while chosen.len() < limit
                && let Some(n) = walk.next()?
            {
                if walk.passes(n, query)? {
                    match skip.checked_sub(1) {
                        Some(rest) => skip = rest,
                        None => chosen.push(n),
                    }
                }
            }
        } else {
            while let Some(n) = walk.next()? {
                order.push(n);
            }
            // If a clock was wrong, the walk can come across a commit before it knows that it is hidden.
            order.retain(|n| !walk.nodes[*n].hidden);
            if let Some(relatives) = &query.ancestry {
                walk.keep_relatives(
                    &mut order,
                    if relatives.is_empty() { &query.revisions.hidden } else { relatives },
                )?;
            }
            left = walk.reachable(&query.revisions.left);
            if query.same != Same::Show && !left.is_empty() {
                same = walk.same_changes(&order, &left, query.paths)?;
            }
            order = walk.sorted(&order, query.order)?;
            for n in order.iter().rev().filter(|_| query.links == Links::Children) {
                for parent in walk.linked_parents(*n) {
                    children.entry(*parent).or_default().push(walk.nodes[*n].id);
                }
            }
        }
        if chosen.is_empty() {
            let mark = |n: &usize| if left.contains(n) { Mark::Left } else { Mark::Right };
            let mut passing = HashSet::new();
            for n in &order {
                // (Commits that are only named have no side.)
                let is_wanted = given.is_some()
                    || query.side.is_none_or(|side| side == mark(n))
                        && !(query.same == Same::LeaveOut && same.contains(n));
                if is_wanted && walk.passes(*n, query)? {
                    passing.insert(*n);
                }
            }
            if query.links == Links::Lines {
                // Where the lines of a graph end that lead to a commit.
                ends = vec![None; walk.nodes.len()];
                for n in walk.sorted(&order, Order::Topological)?.into_iter().rev() {
                    ends[n] = match walk.followed(n) {
                        _ if walk.nodes[n].shown => passing.contains(&n).then_some(n),
                        [parent] => ends[*parent],
                        _ => None,
                    };
                }
            }
            chosen = order.into_iter().filter(|n| passing.contains(n)).skip(query.skip).take(limit).collect();
        }

        let mut entries = Vec::with_capacity(chosen.len());
        let mut boundary: Vec<usize> = Vec::new();
        let mut known_boundary = HashSet::new();
        let shown: HashSet<usize> = chosen.iter().copied().collect();
        for n in chosen {
            let mut links = Vec::new();
            let parents = match query.links {
                Links::Parents | Links::Children => walk.next_parents(n),
                Links::None | Links::Lines => walk.parents(n).to_vec(),
            };
            for parent in &parents {
                // (Lines also lead to commits that the limit leaves out: without them, a merge would look like any other commit.)
                let end = ends.get(*parent).copied().flatten();
                let is_shown = shown.contains(parent) || end.is_some_and(|end| shown.contains(&end));
                let outside = (query.boundary && !is_shown).then_some(*parent);
                if let Some(outside) = outside.filter(|outside| known_boundary.insert(*outside)) {
                    boundary.push(outside);
                }
                if let Some(end) = outside.or(end.filter(|_| walk.followed(n).contains(parent)))
                    && query.links == Links::Lines
                    && !links.contains(&walk.nodes[end].id)
                {
                    links.push(walk.nodes[end].id);
                }
            }
            let mark = match () {
                _ if same.contains(&n) => Mark::Same,
                _ if left.contains(&n) => Mark::Left,
                _ => Mark::Right,
            };
            entries.push(LogEntry { id: walk.nodes[n].id, links, mark, source: walk.nodes[n].source });
        }
        boundary.reverse();
        // What both sides lead to counts as left.
        let behind_left: HashSet<usize> =
            left.iter().filter(|n| !walk.nodes[**n].hidden).flat_map(|n| walk.counted_parents(*n)).copied().collect();
        let by = if query.order == Order::Newest { Order::Topological } else { query.order };
        for n in walk.sorted(&boundary, by)? {
            let Node { id, source, .. } = walk.nodes[n];
            let is_left = behind_left.contains(&n) || query.revisions.left.contains(&id);
            entries.push(LogEntry { id, links: Vec::new(), mark: Mark::Boundary { is_left }, source });
        }
        for entry in &mut entries {
            match query.links {
                Links::None | Links::Lines => {}
                Links::Parents => {
                    let parents = walk.numbers.get(&entry.id).map(|n| walk.next_parents(*n)).unwrap_or_default();
                    entry.links = parents.into_iter().map(|n| walk.nodes[n].id).collect();
                }
                Links::Children => {
                    let children = walk.numbers.get(&entry.id).and_then(|n| children.remove(n));
                    entry.links = children.unwrap_or_default();
                }
            }
        }
        if query.reverse {
            entries.reverse();
        }
        Ok(entries)
    }

    /// The hidden commits right behind those of the range, whatever the filter and the limit of `query` leave out.
    pub fn commits_behind(&self, query: &LogQuery) -> Result<Vec<ObjectId>> {
        let commit_graph = self.git.commit_graph_if_enabled()?;
        let mut walk = Walk::new(self, commit_graph.as_ref(), query)?;
        let mut order = Vec::new();
        while let Some(n) = walk.next()? {
            order.push(n);
        }
        let in_range = order.into_iter().filter(|n| !walk.nodes[*n].hidden);
        let behind = in_range.flat_map(|n| walk.followed(n)).filter(|n| walk.nodes[**n].hidden);
        let mut found: Vec<ObjectId> = behind.map(|n| walk.nodes[*n].id).collect();
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// Does `commit` change something in `paths`? For a merge: compared with all of its parents.
    pub fn changes_paths(&self, commit: &CommitInfo, paths: &Pathspec) -> Result<bool> {
        let new = self.flat_from_tree(commit.tree)?;
        let differs = |old: &crate::FlatTree| {
            crate::flat::diff(old, &new).iter().any(|change| paths.matches(change.path.as_ref()))
        };
        if commit.parents.is_empty() || self.shallow_boundary()?.contains(&commit.id) {
            return Ok(differs(&crate::FlatTree::new()));
        }
        for parent in &commit.parents {
            if !differs(&self.flat_from_commit(*parent)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A name for the change that a commit makes: the same one for commits that make the same change to the same files. As
    /// in `git patch-id`, line numbers and white space don't count.
    fn change_id(&self, commit: ObjectId, paths: Option<&Pathspec>) -> Result<ObjectId> {
        let parent = self.git.find_commit(commit)?.parent_ids().next().map(|id| id.detach());
        let old = parent.map(|parent| self.flat_from_commit(parent)).transpose()?.unwrap_or_default();
        let mut changes = crate::flat::diff(&old, &self.flat_from_commit(commit)?);
        changes.retain(|change| paths.is_none_or(|paths| paths.matches(change.path.as_ref())));
        let mut text = Vec::new();
        for file in self.diff_changes(&changes, NewSide::Objects, 3)? {
            let kind = |entry: Option<crate::FlatEntry>| entry.map_or("", |entry| crate::diff::mode_str(entry.kind));
            text.push_str(format!("{}\0{} {}\0", file.path, kind(file.old), kind(file.new)));
            if file.binary {
                let id = |entry: Option<crate::FlatEntry>| entry.map_or(String::new(), |entry| entry.id.to_string());
                text.push_str(format!("{} {}\0", id(file.old), id(file.new)));
            }
            for line in file.hunks.lines().filter(|line| !line.starts_with("@@")) {
                text.extend(line.bytes().filter(|c| !c.is_ascii_whitespace()));
                text.push(b'\n');
            }
        }
        self.hash_blob(&text)
    }

    /// The commits that can be reached from `tips`, but not from `hidden`, the newest first.
    ///
    /// Where one commit too many would be wrong, `with_hidden` of gitoxide isn't enough: it can miss that a commit is hidden if
    /// that one is as new as what came after it, or newer. After a rebase, many commits have the same second.
    pub fn commits_since(&self, tips: &[ObjectId], hidden: &[ObjectId]) -> Result<Vec<ObjectId>> {
        let revisions = Revisions { tips: tips.to_vec(), hidden: hidden.to_vec(), ..Default::default() };
        let entries = self.log_query(&LogQuery { revisions, ..Default::default() })?;
        Ok(entries.into_iter().map(|entry| entry.id).collect())
    }

    /// The history of `tips`, the newest commit first. `limit` caps the count.
    pub fn log(&self, tips: &[ObjectId], limit: Option<usize>) -> Result<Vec<CommitInfo>> {
        let revisions = Revisions { tips: tips.to_vec(), ..Default::default() };
        let entries = self.log_query(&LogQuery { revisions, limit, ..Default::default() })?;
        entries.into_iter().map(|entry| self.commit_info(entry.id)).collect()
    }
}

/// Is `spec` short for a range, like `^A`, `A^@`, `A^!` and `A^-<n>`?
pub(crate) fn is_shorthand(spec: &str) -> bool {
    spec.starts_with('^') || spec.ends_with("^@") || spec.ends_with("^!") || split_parent_number(spec).is_some()
}

/// `A^-<n>` → (A, n), and `A^-` → (A, 1).
fn split_parent_number(spec: &str) -> Option<(&str, usize)> {
    let (spec, n) = spec.rsplit_once("^-")?;
    let n = match n {
        "" => 1,
        _ if n.starts_with('+') => return None,
        _ => n.parse().ok()?,
    };
    Some((spec, n))
}

/// A commit that the walk came across.
struct Node {
    id: ObjectId,
    /// When it was committed, and its parents. `None` until the commit is read.
    commit: Option<(i64, Vec<usize>)>,
    /// It is to be left out, as far as that is known by now.
    hidden: bool,
    /// A range starts right after this commit (`A` in `A..B`).
    start: bool,
    /// It is in the queue, or was.
    queued: bool,
    /// It was taken from the queue.
    visited: bool,
    /// It changes something in the paths. (Always true without paths.)
    shown: bool,
    /// With paths: the only parent with which the history goes on.
    only_parent: Option<usize>,
    /// With paths: what they select in its tree (see [`Selection::of`]). `None` until that is needed.
    content: Option<Option<ObjectId>>,
    /// Which revision led to it, as far as that is known by now: see [`LogEntry::source`].
    source: Option<usize>,
}

/// Goes through the history from the newest commit to the oldest, and finds out on the way what is hidden.
struct Walk<'a> {
    repo: &'a Repo,
    commits: gix::revwalk::Graph<'a, 'a, ()>,
    shallow: HashSet<ObjectId>,
    selection: Option<Selection<'a>>,
    nodes: Vec<Node>,
    numbers: HashMap<ObjectId, usize>,
    /// The commits to visit: the newest first, and of the same second the one that has waited longest.
    queue: BinaryHeap<(i64, Reverse<usize>, usize)>,
    /// How many commits were put in the queue so far.
    queued: usize,
    /// How many commits in the queue are not hidden.
    visible: usize,
    /// The time of the oldest commit that was visited and wasn't hidden.
    oldest: Option<i64>,
    /// How many commits were visited since only hidden ones are left in the queue.
    surplus: usize,
    first_parent: bool,
    /// See [`Walk::simplify`].
    all_sides: bool,
    since: Option<i64>,
}

impl<'a> Walk<'a> {
    fn new(
        repo: &'a Repo,
        commit_graph: Option<&'a gix::commitgraph::Graph>,
        query: &LogQuery<'a>,
    ) -> Result<Walk<'a>> {
        let mut walk = Walk {
            repo,
            commits: repo.git.revision_graph(commit_graph),
            shallow: repo.shallow_boundary()?,
            selection: query.paths.map(|paths| Selection { repo, paths, known: HashMap::new() }),
            nodes: Vec::new(),
            numbers: HashMap::new(),
            queue: BinaryHeap::new(),
            queued: 0,
            visible: 0,
            oldest: None,
            surplus: 0,
            first_parent: query.first_parent,
            all_sides: query.ancestry.is_some(),
            since: query.since,
        };
        let Revisions { tips, hidden, read, .. } = &query.revisions;
        for id in hidden.iter().chain(tips).chain(read) {
            let n = walk.number(*id);
            walk.read(n)?;
        }
        for (i, id) in tips.iter().enumerate() {
            let n = walk.number(*id);
            walk.nodes[n].source.get_or_insert(i);
        }
        for (i, id) in hidden.iter().enumerate() {
            let n = walk.number(*id);
            walk.nodes[n].source.get_or_insert(tips.len() + i);
            walk.nodes[n].start = true;
            walk.hide_with_parents(n)?;
        }
        for id in hidden.iter().chain(tips) {
            let n = walk.number(*id);
            walk.enqueue(n)?;
        }
        Ok(walk)
    }

    fn number(&mut self, id: ObjectId) -> usize {
        *self.numbers.entry(id).or_insert_with(|| {
            self.nodes.push(Node {
                id,
                commit: None,
                hidden: false,
                start: false,
                queued: false,
                visited: false,
                shown: false,
                only_parent: None,
                content: None,
                source: None,
            });
            self.nodes.len() - 1
        })
    }

    /// Read a commit, unless that was done before, and return its time.
    fn read(&mut self, n: usize) -> Result<i64> {
        if let Some((time, _)) = self.nodes[n].commit {
            return Ok(time);
        }
        let id = self.nodes[n].id;
        let commit = self.commits.lookup(&id).and_then(|commit| commit.to_owned(|| ()));
        let commit = commit.with_context(|| format!("could not read commit {id}"))?;
        let parents = if self.shallow.contains(&id) { Default::default() } else { commit.parents };
        let parents = parents.into_iter().map(|parent| self.number(parent)).collect();
        self.nodes[n].commit = Some((commit.commit_time, parents));
        Ok(commit.commit_time)
    }

    /// The parents, if the commit was read.
    fn parents(&self, n: usize) -> &[usize] {
        self.nodes[n].commit.as_ref().map_or(&[], |(_, parents)| parents)
    }

    /// The parents that are looked at if the commit isn't hidden.
    fn counted_parents(&self, n: usize) -> &[usize] {
        let parents = self.parents(n);
        if self.first_parent { &parents[..parents.len().min(1)] } else { parents }
    }

    /// The parents with which the history goes on.
    fn followed(&self, n: usize) -> &[usize] {
        match &self.nodes[n].only_parent {
            Some(parent) => std::slice::from_ref(parent),
            None => self.counted_parents(n),
        }
    }

    /// The parents that `--parents` and `--children` know: all of them, unless one alone explains the content of the paths.
    fn linked_parents(&self, n: usize) -> &[usize] {
        self.nodes[n].only_parent.as_ref().map_or(self.parents(n), std::slice::from_ref)
    }

    /// The parents of a commit. Instead of one that doesn't change the paths, it's the next commit that does or that is hidden.
    fn next_parents(&self, n: usize) -> Vec<usize> {
        let mut found = Vec::new();
        for (i, parent) in self.linked_parents(n).iter().enumerate() {
            let mut end = Some(*parent);
            while let Some(at) = end
                && self.selection.is_some()
                && (i == 0 || !self.first_parent)
                && !self.nodes[at].hidden
                && !self.nodes[at].shown
            {
                end = match self.followed(at) {
                    [] => None,
                    [parent] => Some(*parent),
                    _ => break,
                };
            }
            found.extend(end.filter(|end| !found.contains(end)));
        }
        found
    }

    /// The time when a commit was made, if it was read.
    fn time(&self, n: usize) -> i64 {
        self.nodes[n].commit.as_ref().map_or(0, |(time, _)| *time)
    }

    /// Does the query ask for this commit? (Its place in the history aside.)
    fn passes(&self, n: usize, query: &LogQuery) -> Result<bool> {
        let Node { id, shown, .. } = self.nodes[n];
        let (time, parents) = (self.time(n), self.parents(n).len());
        let is_wanted = shown
            && query.until.is_none_or(|until| time <= until)
            && query.since.is_none_or(|since| time >= since)
            && parents >= query.min_parents
            && query.max_parents.is_none_or(|max| parents <= max);
        Ok(is_wanted && query.filter.map_or(Ok(true), |filter| filter(&self.repo.commit_info(id)?))?)
    }

    /// The commits `ids`, each one once: as given, or the newest first.
    fn given(&mut self, ids: &[ObjectId], sorted: bool) -> Result<Vec<usize>> {
        let mut found = Vec::new();
        for id in ids {
            let n = self.number(*id);
            if !found.contains(&n) {
                self.simplify(n)?;
                found.push(n);
            }
        }
        if sorted {
            found.sort_by_key(|n| Reverse(self.time(*n)));
        }
        Ok(found)
    }

    /// The commits that were visited and can be reached from `ids`.
    fn reachable(&self, ids: &[ObjectId]) -> HashSet<usize> {
        let mut todo: Vec<usize> = ids.iter().filter_map(|id| self.numbers.get(id).copied()).collect();
        let mut found = HashSet::new();
        while let Some(n) = todo.pop() {
            if self.nodes[n].visited && found.insert(n) {
                todo.extend(self.counted_parents(n));
            }
        }
        found
    }

    /// Keep only what is an ancestor or a descendant of one of `ids` in `order`.
    fn keep_relatives(&mut self, order: &mut Vec<usize>, ids: &[ObjectId]) -> Result<()> {
        let among: HashSet<usize> = order.iter().copied().collect();
        let is_given = |n: &usize| ids.contains(&self.nodes[*n].id);
        let given: Vec<ObjectId> =
            ids.iter().copied().filter(|id| self.numbers.get(id).is_some_and(|n| among.contains(n))).collect();
        let mut related = self.reachable(&given);
        // The descendants: the parents come first in the topological order that is turned round.
        let mut descendants: HashSet<usize> = HashSet::new();
        for n in self.topological(order).into_iter().rev() {
            if is_given(&n)
                || self.counted_parents(n).iter().any(|parent| is_given(parent) || descendants.contains(parent))
            {
                descendants.insert(n);
            }
        }
        related.extend(descendants);
        order.retain(|n| related.contains(n));

        // Merges are now only compared with the parents that are left, if there are any.
        let left: HashSet<usize> = order.iter().copied().collect();
        let has_paths = self.selection.is_some();
        for n in order.iter().copied().filter(|_| has_paths) {
            let mut parents = self.counted_parents(n).to_vec();
            if parents.len() < 2 {
                continue;
            }
            let is_left = |parent: &usize| left.contains(parent) || self.nodes[*parent].start;
            if parents.iter().any(is_left) {
                parents.retain(is_left);
            }
            let content = self.content(n)?;
            let mut shown = false;
            for parent in parents {
                shown |= self.content(parent)? != content;
            }
            self.nodes[n].shown = shown;
        }
        Ok(())
    }

    /// The commits in `order` that make the same change as one of the other side. Merges make none.
    fn same_changes(&self, order: &[usize], left: &HashSet<usize>, paths: Option<&Pathspec>) -> Result<HashSet<usize>> {
        let mut changes: HashMap<ObjectId, [Vec<usize>; 2]> = HashMap::new();
        for n in order.iter().filter(|n| self.parents(**n).len() < 2) {
            let change = self.repo.change_id(self.nodes[*n].id, paths)?;
            changes.entry(change).or_default()[usize::from(left.contains(n))].push(*n);
        }
        let on_both_sides = changes.into_values().filter(|sides| sides.iter().all(|side| !side.is_empty()));
        Ok(on_both_sides.flatten().flatten().collect())
    }

    /// The commits `order`, which are as they were visited, in another order.
    fn sorted(&self, order: &[usize], by: Order) -> Result<Vec<usize>> {
        let time = |n: usize| match by {
            Order::AuthorDate => self.repo.commit_info(self.nodes[n].id).map(|info| info.author_time),
            _ => Ok(self.time(n)),
        };
        if by == Order::Newest {
            return Ok(order.to_vec());
        }
        if by == Order::Topological {
            return Ok(self.topological(order));
        }
        let mut children = self.children(order);
        let mut ready = BinaryHeap::new();
        let mut added = 0;
        for n in order.iter().copied().filter(|n| children[*n] == Some(0)) {
            ready.push((time(n)?, Reverse(added), n));
            added += 1;
        }
        let mut sorted = Vec::with_capacity(order.len());
        while let Some((_, _, n)) = ready.pop() {
            sorted.push(n);
            for parent in self.linked_parents(n) {
                if let Some(children) = &mut children[*parent] {
                    *children -= 1;
                    if *children == 0 {
                        ready.push((time(*parent)?, Reverse(added), *parent));
                        added += 1;
                    }
                }
            }
        }
        Ok(sorted)
    }

    /// How many children each commit has in `order`. `None` for those that aren't in it.
    ///
    /// As in Git, a merge comes before all of its parents, also if only the first one was followed and another tip led to them.
    fn children(&self, order: &[usize]) -> Vec<Option<usize>> {
        let mut children = vec![None; self.nodes.len()];
        for n in order {
            children[*n] = Some(0);
        }
        for parent in order.iter().flat_map(|n| self.linked_parents(*n)) {
            if let Some(children) = &mut children[*parent] {
                *children += 1;
            }
        }
        children
    }

    /// Hide a commit, and everything before it as far as it was read.
    fn hide(&mut self, n: usize) {
        let mut todo = vec![n];
        while let Some(n) = todo.pop() {
            let node = &mut self.nodes[n];
            if !std::mem::replace(&mut node.hidden, true) {
                self.visible -= usize::from(node.queued && !node.visited);
                todo.extend(self.parents(n));
            }
        }
    }

    fn hide_with_parents(&mut self, n: usize) -> Result<()> {
        self.read(n)?;
        self.hide(n);
        for parent in self.parents(n).to_vec() {
            self.hide(parent);
        }
        Ok(())
    }

    fn enqueue(&mut self, n: usize) -> Result<()> {
        if !self.nodes[n].queued {
            let time = self.read(n)?;
            self.nodes[n].queued = true;
            self.queue.push((time, Reverse(self.queued), n));
            self.queued += 1;
            self.visible += usize::from(!self.nodes[n].hidden);
        }
        Ok(())
    }

    /// The next commit that isn't hidden, as far as that is known by now.
    fn next(&mut self) -> Result<Option<usize>> {
        while let Some((time, _, n)) = self.queue.pop() {
            self.nodes[n].visited = true;
            if !self.nodes[n].hidden {
                self.visible -= 1;
                if self.since.is_some_and(|since| time < since) {
                    // As in Git, the history ends here, even if a clock was wrong and there are newer ones behind it.
                    continue;
                }
                self.oldest = Some(self.oldest.map_or(time, |oldest| oldest.min(time)));
                self.simplify(n)?;
                for parent in self.followed(n).to_vec() {
                    self.nodes[parent].source = self.nodes[parent].source.or(self.nodes[n].source);
                    self.enqueue(parent)?;
                }
                return Ok(Some(n));
            }
            if self.visible == 0 && self.is_settled(time) {
                break;
            }
            for parent in self.parents(n).to_vec() {
                self.hide_with_parents(parent)?;
                self.enqueue(parent)?;
            }
        }
        Ok(None)
    }

    /// Only hidden commits are left in the queue. Can they still lead to a commit that was visited?
    /// Only if a commit is older than its parent, because a clock was wrong. To notice that, go on for
    /// some more commits, and until they are a day older than everything that was visited.
    fn is_settled(&mut self, time: i64) -> bool {
        const COMMITS: usize = 100;
        const SECONDS: i64 = 24 * 60 * 60;
        self.surplus += 1;
        self.oldest.is_none_or(|oldest| self.surplus > COMMITS && time < oldest.saturating_sub(SECONDS))
    }

    /// Find out whether a commit changes the paths, and with which parents the history goes on.
    ///
    /// If a merge has the same content in the paths as one of its parents, the history goes on with that
    /// one only: the others didn't add anything that is still there. A hidden parent doesn't count for
    /// this, or it would hide what the other parents changed in the range. But the commit where the
    /// range starts does count: compared with that one, nothing changed.
    ///
    /// With `all_sides`, the history goes on with all of them, and a merge is shown if it differs from any.
    fn simplify(&mut self, n: usize) -> Result<()> {
        if self.selection.is_none() {
            self.nodes[n].shown = true;
            return Ok(());
        }
        let content = self.content(n)?;
        let mut parents = Vec::new();
        for parent in self.counted_parents(n).to_vec() {
            self.read(parent)?;
            let counts = !self.nodes[parent].hidden || self.nodes[parent].start;
            parents.push((parent, counts, self.content(parent)? == content));
        }
        let same = parents.iter().find(|(_, counts, same)| *counts && *same && !self.all_sides);
        let shown = match parents[..] {
            [] => content.is_some(), // compared with an empty tree
            [(_, _, same)] => !same,
            _ if same.is_some() => false,
            _ if self.all_sides => parents.iter().any(|(_, _, same)| !same),
            _ => parents.iter().any(|(_, counts, same)| *counts || !same),
        };
        self.nodes[n].only_parent = same.map(|(parent, ..)| *parent);
        self.nodes[n].shown = shown;
        Ok(())
    }

    /// What the paths select in the tree of a commit.
    fn content(&mut self, n: usize) -> Result<Option<ObjectId>> {
        if let Some(content) = self.nodes[n].content {
            return Ok(content);
        }
        let content = match &mut self.selection {
            Some(selection) => selection.of(BString::default(), self.repo.commit_tree_id(self.nodes[n].id)?)?,
            None => None,
        };
        self.nodes[n].content = Some(content);
        Ok(content)
    }

    /// Sort `order`, the commits as they were visited, so that no commit comes before its children. A
    /// branch is followed as far as possible, and after a merge its last parent comes first.
    fn topological(&self, order: &[usize]) -> Vec<usize> {
        let mut children = self.children(order);
        let mut ready: Vec<usize> = order.iter().rev().copied().filter(|n| children[*n] == Some(0)).collect();
        let mut sorted = Vec::with_capacity(order.len());
        while let Some(n) = ready.pop() {
            sorted.push(n);
            for parent in self.linked_parents(n) {
                if let Some(children) = &mut children[*parent] {
                    *children -= 1;
                    if *children == 0 {
                        ready.push(*parent);
                    }
                }
            }
        }
        sorted
    }
}

/// Finds out what paths select in trees.
struct Selection<'a> {
    repo: &'a Repo,
    paths: &'a Pathspec,
    /// What was found so far for a directory (with a slash at the end) and its tree.
    known: HashMap<(BString, ObjectId), Option<ObjectId>>,
}

impl Selection<'_> {
    /// The id that `tree`, the one of the directory `dir`, would have with only the selected paths in it,
    /// or `None` if there are none. If it is the same for two trees, the paths are the same in both.
    fn of(&mut self, dir: BString, tree: ObjectId) -> Result<Option<ObjectId>> {
        let key = (dir, tree);
        if let Some(known) = self.known.get(&key) {
            return Ok(*known);
        }
        let mut selected = gix::objs::Tree::empty();
        let mut path = key.0.clone();
        for entry in self.repo.read_tree(tree)?.iter() {
            let entry = entry?;
            path.truncate(key.0.len());
            path.push_str(entry.filename());
            let id = entry.oid().to_owned();
            let id = if self.paths.covers(path.as_ref()) {
                Some(id)
            } else if !entry.mode().is_tree() {
                self.paths.matches(path.as_ref()).then_some(id)
            } else if self.paths.reaches_into(path.as_ref()) {
                path.push(b'/');
                self.of(path.clone(), id)?
            } else {
                None
            };
            if let Some(oid) = id.filter(|id| !id.is_empty_tree()) {
                let filename = entry.filename().to_owned();
                selected.entries.push(gix::objs::tree::Entry { mode: entry.mode(), filename, oid });
            }
        }
        let known = if selected.entries.is_empty() {
            None
        } else {
            let mut data = Vec::new();
            selected.write_to(&mut data)?;
            Some(gix::objs::compute_hash(tree.kind(), gix::objs::Kind::Tree, &data)?)
        };
        self.known.insert(key, known);
        Ok(known)
    }
}

#[cfg(test)]
mod tests {
    use gix::objs::tree::EntryKind;
    use proptest::prelude::*;
    use proptest::sample::Index;

    use super::*;
    use crate::flat::{FlatEntry, FlatTree};

    /// A repository with commits that are only in memory. They are called `c0`, `c1` and so on.
    struct History {
        repo: Repo,
        commits: Vec<ObjectId>,
        dir: tempfile::TempDir,
    }

    impl History {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let git = Repo::init(dir.path(), Some("main")).unwrap().git.with_object_memory();
            History { repo: Repo::from_gix(git), commits: Vec::new(), dir }
        }

        /// Add a commit: its time, the numbers of its parents, and its files with what is in them.
        fn commit(&mut self, time: i64, parents: &[usize], files: &[(&str, &str)]) -> usize {
            let mut flat = FlatTree::new();
            for (path, content) in files {
                let id = self.repo.write_blob(content.as_bytes()).unwrap();
                flat.insert((*path).into(), FlatEntry::new(EntryKind::Blob, id));
            }
            let time = gix::date::Time { seconds: time, offset: 0 };
            let who = gix::actor::Signature { name: "T".into(), email: "t@example.com".into(), time };
            let number = self.commits.len();
            let commit = gix::objs::Commit {
                tree: self.repo.write_flat(&flat).unwrap(),
                parents: parents.iter().map(|n| self.commits[*n]).collect(),
                author: who.clone(),
                committer: who,
                encoding: None,
                message: format!("c{number}.. and so on").into(),
                extra_headers: Vec::new(),
            };
            self.commits.push(self.repo.git.write_object(commit).unwrap().detach());
            number
        }

        fn number(&self, id: ObjectId) -> usize {
            self.commits.iter().position(|commit| *commit == id).unwrap()
        }

        fn revisions(&self, tips: &[usize], hidden: &[usize]) -> Revisions {
            let ids = |numbers: &[usize]| numbers.iter().map(|n| self.commits[*n]).collect();
            Revisions { tips: ids(tips), hidden: ids(hidden), ..Default::default() }
        }

        fn log(&self, query: LogQuery) -> Vec<usize> {
            self.repo.log_query(&query).unwrap().into_iter().map(|entry| self.number(entry.id)).collect()
        }

        /// The commits that change `paths`, and what each is connected with in a graph.
        fn graph(&self, tips: &[usize], hidden: &[usize], paths: &[&str]) -> Vec<(usize, Vec<usize>)> {
            let paths = self.paths(paths);
            let revisions = self.revisions(tips, hidden);
            let query = LogQuery {
                revisions,
                paths: Some(&paths),
                order: Order::Topological,
                links: Links::Lines,
                ..Default::default()
            };
            let entries = self.repo.log_query(&query).unwrap().into_iter();
            entries.map(|e| (self.number(e.id), e.links.into_iter().map(|id| self.number(id)).collect())).collect()
        }

        fn paths(&self, paths: &[&str]) -> Pathspec {
            let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
            Pathspec::new(&self.repo, self.dir.path(), &paths).unwrap()
        }
    }

    #[test]
    fn revisions_and_ranges() {
        // c0 - c1 - c2 - c4 (HEAD)
        //         \ c3 /
        let mut history = History::new();
        for parents in [&[][..], &[0], &[1], &[1], &[2, 3]] {
            history.commit(0, parents, &[]);
        }
        let git_dir = history.repo.git_dir();
        for (n, id) in history.commits.iter().enumerate() {
            std::fs::write(git_dir.join(format!("refs/tags/c{n}")), format!("{id}\n")).unwrap();
        }
        std::fs::write(git_dir.join("HEAD"), format!("{}\n", history.commits[4])).unwrap();

        for (spec, expected) in [
            ("c1", "c1"),
            ("^c1", "^c1"),
            ("c1..c3", "c3 ^c1"),
            ("..c3", "c3 ^c4"),
            ("c3..", "c4 ^c3"),
            ("c2...c3", "c2 c3 ^c1"),
            ("c1...", "c1 c4 ^c1"),
            ("...", "c4 c4 ^c4"),
            ("c4^@", "c2 c3"),
            ("^c4^@", "^c2 ^c3"),
            ("c0^@", ""),
            ("c4^!", "c4 ^c2 ^c3"),
            ("c0^!", "c0"),
            ("c4^-", "c4 ^c2"),
            ("c4^-2", "c4 ^c3"),
            ("c4^2~1..c4~1", "c2 ^c1"),
            // Not a range, but the text of a message.
            (":/c1.. and", "c1"),
        ] {
            let found = history.repo.revisions(spec).unwrap_or_else(|err| panic!("{spec}: {err}"));
            let name = |id: &ObjectId| format!("c{}", history.number(*id));
            let hidden = found.hidden.iter().map(|id| format!("^{}", name(id)));
            let names: Vec<String> = found.tips.iter().map(name).chain(hidden).collect();
            assert_eq!(names.join(" "), expected, "{spec}");
        }

        for (spec, expected) in [
            ("nope", "unknown revision 'nope'"),
            ("^nope", "unknown revision 'nope'"),
            ("nope..c1", "unknown revision 'nope'"),
            ("c1..nope", "unknown revision 'nope'"),
            ("c1...nope", "unknown revision 'nope'"),
            ("nope^!", "unknown revision 'nope'"),
            ("c4^-3", "'c4' has no parent 3"),
            ("c4^-0", "'c4' has no parent 0"),
            ("c0^-", "'c0' has no parent 1"),
            ("^c1..c2", "'^c1' can't be the start or the end of a range"),
            ("c1..c2^!", "'c2^!' can't be the start or the end of a range"),
            ("c0..c1..c2", "is a range of commits, but a single revision is needed here"),
            ("..", "is a range of commits, but a single revision is needed here"),
        ] {
            let err = history.repo.revisions(spec).unwrap_err().to_string();
            assert!(err.contains(expected), "{spec}: {err}");
        }
    }

    #[test]
    fn a_range_with_a_wrong_clock() {
        // c0 is newer than everything after it, so the walk finds it before it knows that it is hidden.
        let mut history = History::new();
        let year = 365 * 24 * 60 * 60;
        history.commit(3 * year, &[], &[]);
        for n in 0..80 {
            history.commit(n, &[n as usize], &[]);
        }
        let other = history.commit(2 * year, &[0], &[]);
        assert_eq!(
            history.log(LogQuery { revisions: history.revisions(&[other], &[80]), ..Default::default() }),
            [other]
        );
    }

    /// What is on both sides is on neither, also if it is as new as what came after it, or newer.
    #[test]
    fn what_both_sides_have_does_not_depend_on_the_time() {
        for (base_time, times) in
            [(0, [0; 6]), (5, [4, 6, 7, 8, 9, 10]), (9, [1, 2, 3, 4, 5, 6]), (0, [1, 2, 3, 4, 5, 6])]
        {
            // base - one - two (side) - merge (HEAD)
            //     \ x - y - z ----------/
            let mut history = History::new();
            let base = history.commit(base_time, &[], &[]);
            let one = history.commit(times[0], &[base], &[]);
            let side = history.commit(times[1], &[one], &[]);
            let x = history.commit(times[2], &[base], &[]);
            let y = history.commit(times[3], &[x], &[]);
            let z = history.commit(times[4], &[y], &[]);
            let merge = history.commit(times[5], &[z, side], &[]);
            let (repo, id) = (&history.repo, |n: usize| history.commits[n]);
            std::fs::write(repo.git_dir().join("HEAD"), format!("{}\n", id(merge))).unwrap();

            let numbers = |ids: Vec<ObjectId>| ids.into_iter().map(|id| history.number(id)).collect::<Vec<_>>();
            let what = format!("{base_time} {times:?}");
            assert_eq!(numbers(repo.commits_to_replay(&[id(side)]).unwrap()), [x, y, z], "{what}");
            assert_eq!(repo.ahead_behind(id(merge), id(side)).unwrap(), (4, 0), "{what}");
            assert_eq!(repo.ahead_behind(id(z), id(side)).unwrap(), (3, 2), "{what}");
            assert_eq!(repo.release_entries(id(merge), Some(id(side))).unwrap().len(), 3, "{what}");
        }
    }

    #[test]
    fn a_merge_is_followed_to_the_side_with_the_same_content() {
        let mut history = History::new();
        let base = history.commit(0, &[], &[("a", "1")]);
        let main = history.commit(1, &[base], &[("a", "1"), ("b", "")]);
        let there = history.commit(2, &[base], &[("a", "2")]);
        let back = history.commit(3, &[there], &[("a", "1")]);
        let merge = history.commit(4, &[main, back], &[("a", "1"), ("b", "")]);
        let later = history.commit(5, &[main], &[("a", "1"), ("b", ""), ("c", "")]);
        let log = |tips: &[usize], hidden: &[usize]| {
            let shown = history.graph(tips, hidden, &["a"]);
            shown.into_iter().map(|(n, _)| n).collect::<Vec<_>>()
        };
        // The change on the side was taken back, so it doesn't explain the content.
        assert_eq!(log(&[merge], &[]), [base]);
        // Nothing changed since the start of the range.
        assert!(log(&[merge], &[main]).is_empty());
        assert!(log(&[merge], &[base]).is_empty());
        // The first parent is outside the range, but isn't its start. So this is about the other one.
        assert_eq!(log(&[merge], &[later]), [back, there]);
    }

    #[test]
    fn a_merge_of_changes_on_both_sides_is_shown() {
        let mut history = History::new();
        let base = history.commit(0, &[], &[("a", "1"), ("b", "1")]);
        let left = history.commit(1, &[base], &[("a", "2"), ("b", "1")]);
        let other = history.commit(2, &[left], &[("a", "2"), ("b", "1"), ("c", "")]);
        let right = history.commit(3, &[base], &[("a", "1"), ("b", "2")]);
        let merge = history.commit(4, &[other, right], &[("a", "2"), ("b", "2"), ("c", "")]);
        let same = history.commit(5, &[merge], &[("a", "2"), ("b", "2")]);
        // `other` and `same` don't change these files. The lines of the graph pass them.
        let shown = [(merge, vec![left, right]), (right, vec![base]), (left, vec![base]), (base, vec![])];
        assert_eq!(history.graph(&[same], &[], &["a", "b"]), shown);
        // Nothing leads out of a range.
        let shown = [(merge, vec![left]), (left, vec![])];
        assert_eq!(history.graph(&[same], &[right], &["a", "b"]), shown);
        assert_eq!(history.graph(&[same], &[other], &["a", "b"]), [(merge, vec![right]), (right, vec![])]);
    }

    #[test]
    fn a_filter_leaves_gaps_in_a_graph() {
        let mut history = History::new();
        for n in 0..4 {
            history.commit(n as i64, &(0..n).rev().take(1).collect::<Vec<_>>(), &[]);
        }
        let odd = |c: &CommitInfo| Ok(c.message.starts_with("c1") || c.message.starts_with("c3"));
        let query = |order| LogQuery {
            revisions: history.revisions(&[3], &[]),
            filter: Some(&odd),
            order,
            links: Links::Lines,
            ..Default::default()
        };
        assert_eq!(history.log(query(Order::Newest)), [3, 1]);
        let entries = history.repo.log_query(&query(Order::Topological)).unwrap();
        assert_eq!(entries.iter().map(|e| (history.number(e.id), e.links.len())).collect::<Vec<_>>(), [(3, 0), (1, 0)]);
    }

    /// Commits as their times and the numbers of their parents. A commit can be older than its parents.
    fn commits() -> impl Strategy<Value = Vec<(i64, Vec<usize>)>> {
        prop::collection::vec((0..8i64, prop::collection::vec(any::<Index>(), 0..4)), 1..14).prop_map(|commits| {
            let numbered = commits.into_iter().enumerate();
            let known = |n: usize, parents: Vec<Index>| {
                let mut known: Vec<usize> = parents.iter().filter(|_| n > 0).map(|i| i.index(n)).collect();
                known.sort_unstable();
                known.dedup();
                known
            };
            numbered.map(|(n, (time, parents))| (time, known(n, parents))).collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn ranges_select_and_sort_as_defined(
            commits in commits(),
            tips in prop::collection::vec(any::<Index>(), 0..4),
            hidden in prop::collection::vec(any::<Index>(), 0..3),
            limit in 0..12usize,
        ) {
            let mut history = History::new();
            for (time, parents) in &commits {
                history.commit(*time, parents, &[]);
            }
            let numbers = |picks: Vec<Index>| picks.iter().map(|i| i.index(commits.len())).collect::<Vec<_>>();
            let (tips, hidden) = (numbers(tips), numbers(hidden));
            let reachable = |from: &[usize]| {
                let mut found = std::collections::BTreeSet::new();
                let mut todo = from.to_vec();
                while let Some(n) = todo.pop() {
                    if found.insert(n) {
                        todo.extend(&commits[n].1);
                    }
                }
                found
            };
            let hidden_too = reachable(&hidden);
            let expected: Vec<usize> = reachable(&tips).difference(&hidden_too).copied().collect();

            for order in [Order::Newest, Order::Topological] {
                let query = |limit| LogQuery { revisions: history.revisions(&tips, &hidden), limit, order, ..Default::default() };
                let shown = history.log(query(None));
                let mut sorted = shown.clone();
                sorted.sort_unstable();
                prop_assert_eq!(&sorted, &expected);
                prop_assert_eq!(&history.log(query(Some(limit)))[..], &shown[..limit.min(shown.len())]);

                for (i, n) in shown.iter().enumerate() {
                    let (before, rest) = shown.split_at(i);
                    if order == Order::Topological {
                        prop_assert!(!before.iter().any(|child| commits[*n].1.contains(child)), "a parent before {n}: {shown:?}");
                    } else {
                        // It's the newest of those given, and of the parents of those already shown.
                        let waiting = |m: &&usize| tips.contains(m) || before.iter().any(|child| commits[*child].1.contains(m));
                        let newest = rest.iter().filter(waiting).map(|m| commits[*m].0).max();
                        prop_assert_eq!(newest, Some(commits[*n].0), "{} in {:?}", n, shown);
                    }
                }
            }
        }

        #[test]
        fn paths_select_the_commits_that_change_them(
            edits in prop::collection::vec((0..PATHS.len(), 0..3usize), 1..12),
            args in prop::sample::subsequence(ARGS.to_vec(), 1..3),
        ) {
            let mut history = History::new();
            let mut files = std::collections::BTreeMap::new();
            for (n, (path, content)) in edits.iter().enumerate() {
                match content {
                    0 => files.remove(PATHS[*path]),
                    _ => files.insert(PATHS[*path], ["", "x", "y"][*content]),
                };
                let files: Vec<(&str, &str)> = files.iter().map(|(path, content)| (*path, *content)).collect();
                history.commit(n as i64, &(0..n).rev().take(1).collect::<Vec<_>>(), &files);
            }
            let paths = history.paths(&args);
            let selected = |n: usize| {
                let mut files = history.repo.flat_from_commit(history.commits[n]).unwrap();
                files.retain(|path, _| paths.matches(path.as_ref()));
                files
            };
            let expected: Vec<usize> = (0..edits.len())
                .rev()
                .filter(|n| selected(*n) != n.checked_sub(1).map(selected).unwrap_or_default())
                .collect();
            let revisions = history.revisions(&[edits.len() - 1], &[]);
            prop_assert_eq!(history.log(LogQuery { revisions, paths: Some(&paths), ..Default::default() }), expected);
        }
    }

    const PATHS: [&str; 8] = ["a", "b/a", "b/c/a", "b/c/d", "b/cc", "bc/a", "bc/d/a", "d"];
    const ARGS: [&str; 14] =
        ["a", "b", "b/c", "b/c/a", "b*", "*a", "b?/a", "b/[c]/a", "b/c*", "b/*/d", "?", "[ab]*/a", "none", "b/none*"];
}
