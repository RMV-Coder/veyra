//! `stash` (alias `shelve`), compatible with Git's `refs/stash`.
//!
//! A stash entry is Git's structure, so `git stash list/apply` and `veyra stash list/apply`
//! are interchangeable:
//!
//! ```text
//!   W  "WIP on main: abc1234 subject"     tree = tracked files as in the worktree
//!   ├─ parent 1: HEAD at stash time
//!   ├─ parent 2: I  "index on main: …"     tree = the index
//!   └─ parent 3: U  "untracked files on …" tree = untracked files (only with -u)
//! ```
//!
//! The list of entries is the reflog of `refs/stash` (newest = `stash@{0}`), see [`StashLog`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::merge::tree::TreatAsUnresolved;

use crate::Repo;
use crate::flat::{self, FlatEntry, FlatTree};
use crate::semantic::StructuralPass;
use crate::worktree::AttributeSource;

pub const STASH_REF: &str = "refs/stash";

/// One stash entry.
#[derive(Debug, Clone)]
pub struct StashEntry {
    /// 0 = newest (`stash@{0}`).
    pub index: usize,
    pub commit: ObjectId,
    pub message: String,
    pub time: i64,
}

/// What applying a stash did.
#[derive(Debug, Clone)]
pub enum StashApply {
    Applied { paths: usize },
    Conflicts(Vec<BString>),
}

/// The stash entries, as the reflog of `refs/stash` has them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StashLog {
    /// Oldest first, as in the file.
    lines: Vec<LogLine>,
}

/// One line of the reflog: `<old> <new> <identity> <time> <tz>\t<message>`. `old` is always the commit of the line
/// before, so it isn't kept.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LogLine {
    commit: ObjectId,
    /// All that follows the ids.
    rest: BString,
}

impl LogLine {
    fn new(commit: ObjectId, who: &gix::actor::Signature, message: &str) -> Result<LogLine> {
        let mut rest = Vec::new();
        who.write_to(&mut rest)?;
        rest.push(b'\t');
        // As in Git, it stays on one line, whatever the message is.
        rest.extend_from_slice(message.split_ascii_whitespace().collect::<Vec<_>>().join(" ").as_bytes());
        Ok(LogLine { commit, rest: rest.into() })
    }

    fn parse(line: &[u8]) -> Option<LogLine> {
        let mut parts = line.splitn(3, |b| *b == b' ');
        ObjectId::from_hex(parts.next()?).ok()?;
        let commit = ObjectId::from_hex(parts.next()?).ok().filter(|id| !id.is_null())?;
        Some(LogLine { commit, rest: parts.next()?.into() })
    }

    fn message(&self) -> &BStr {
        self.rest.split_once_str("\t").map_or(&b""[..], |(_, m)| m).as_bstr()
    }

    fn time(&self) -> i64 {
        let who = self.rest.split_once_str("\t").map_or(self.rest.as_slice(), |(who, _)| who);
        let time = who.rsplit_once_str(">").and_then(|(_, t)| t.to_str().ok()?.split_whitespace().next());
        time.and_then(|t| t.parse().ok()).unwrap_or(0)
    }
}

impl StashLog {
    /// Read a reflog. Lines that aren't entries are left out, as in Git.
    pub fn parse(raw: &[u8]) -> StashLog {
        StashLog { lines: raw.split(|b| *b == b'\n').filter_map(LogLine::parse).collect() }
    }

    /// The reflog with these entries.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut last = None;
        for line in &self.lines {
            let old = last.replace(line.commit).unwrap_or_else(|| ObjectId::null(line.commit.kind()));
            out.extend_from_slice(format!("{old} {} ", line.commit).as_bytes());
            out.extend_from_slice(&line.rest);
            out.push(b'\n');
        }
        out
    }

    /// The entries, newest first.
    pub fn entries(&self) -> Vec<StashEntry> {
        let entry = |(index, line): (usize, &LogLine)| StashEntry {
            index,
            commit: line.commit,
            message: line.message().to_str_lossy().into_owned(),
            time: line.time(),
        };
        self.lines.iter().rev().enumerate().map(entry).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The commit of `stash@{0}`, to which `refs/stash` points.
    pub fn newest(&self) -> Option<ObjectId> {
        self.lines.last().map(|line| line.commit)
    }

    pub fn contains(&self, commit: ObjectId) -> bool {
        self.lines.iter().any(|line| line.commit == commit)
    }

    /// For each line, where `other` has it: the same lines in the same order. (Looking for a line isn't enough. Stashes
    /// that were made within a second can be one and the same commit, so it can be there twice.)
    fn places_in(&self, other: &StashLog) -> Vec<Option<usize>> {
        let mut places = vec![None; self.lines.len()];
        for op in similar::capture_diff_slices(similar::Algorithm::Myers, &self.lines, &other.lines) {
            if let similar::DiffOp::Equal { old_index, new_index, len } = op {
                (0..len).for_each(|i| places[old_index + i] = Some(new_index + i));
            }
        }
        places
    }

    /// The entries that `other` doesn't have, newest first.
    pub fn without(&self, other: &StashLog) -> Vec<StashEntry> {
        let places = self.places_in(other);
        let mut entries = self.entries();
        entries.retain(|entry| places[places.len() - 1 - entry.index].is_none());
        entries
    }

    /// The list without these of its entries.
    pub fn after_dropping(&self, entries: &[StashEntry]) -> StashLog {
        let mut lines = self.lines.clone();
        let mut index = lines.len();
        lines.retain(|_| {
            index -= 1;
            entries.iter().all(|entry| entry.index != index)
        });
        StashLog { lines }
    }

    /// Make the change `from → to` in `current`. What was added or dropped since stays so. An entry that comes back goes
    /// above the one that it was above.
    pub fn three_way(from: &StashLog, to: &StashLog, current: &StashLog) -> StashLog {
        /// In the place of one in `from`, for a line of `current` that belongs to one of `to` already.
        const TAKEN: Option<usize> = Some(usize::MAX);
        let places = to.places_in(from);
        let mut lines: Vec<_> = current.places_in(from).into_iter().zip(&current.lines).collect();
        lines.retain(|(place, _)| place.is_none() || places.contains(place));
        let mut next = 0;
        for (place, line) in places.iter().zip(&to.lines) {
            // One that comes back may be there already.
            match lines.iter().position(|(other, l)| other == place && *l == line) {
                Some(at) => next = at,
                None if place.is_none() => lines.insert(next, (TAKEN, line)),
                None => continue,
            }
            lines[next].0 = TAKEN;
            next += 1;
        }
        StashLog { lines: lines.into_iter().map(|(_, line)| line.clone()).collect() }
    }
}

/// What is in a stash commit, as trees.
struct Stash {
    /// HEAD when it was made.
    base: ObjectId,
    /// What was staged.
    index: ObjectId,
    /// The tracked files.
    files: ObjectId,
    untracked: Option<ObjectId>,
}

/// The changes of a stash, merged with something else.
enum StashMerge<'repo> {
    Clean(ObjectId),
    Conflicts {
        outcome: Box<gix::merge::tree::Outcome<'repo>>,
        merged: ObjectId,
        /// The files that were merged structurally.
        resolved: Vec<(BString, FlatEntry)>,
    },
}

/// The lock file of `path`, which is replaced once that is committed.
fn lock(path: &Path) -> Result<gix::lock::File> {
    gix::lock::File::acquire_to_update_resource(
        path,
        gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(2)),
        None,
        0,
    )
    .map_err(|e| anyhow!("could not lock the stash list ({e})\n  hint: another git or veyra command is running"))
}

impl Repo {
    fn stash_log_path(&self) -> PathBuf {
        self.common_dir().join("logs").join("refs").join("stash")
    }

    /// The list of stash entries. (Without `refs/stash` there are none, whatever its reflog says.)
    pub fn stash_log(&self) -> Result<StashLog> {
        let Some(newest) = self.ref_target(STASH_REF)? else { return Ok(StashLog::default()) };
        let mut log = match std::fs::read(self.stash_log_path()) {
            Ok(raw) => StashLog::parse(&raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StashLog::default(),
            Err(e) => return Err(e).context("could not read the stash reflog"),
        };
        // Up to 1.3.37, `undo` brought back the reference of an entry, but not its line.
        if !log.contains(newest)
            && let Ok(line) = self.stash_line(newest)
        {
            log.lines.push(line);
        }
        Ok(log)
    }

    /// Change the list of stash entries. No other program can do so in the meantime, because Git takes the same lock.
    pub fn edit_stash_log(&self, edit: impl FnOnce(&mut StashLog) -> Result<()>) -> Result<()> {
        let mut lock_of_ref = lock(&self.common_dir().join(STASH_REF))?;
        let current = self.stash_log()?;
        let mut log = current.clone();
        edit(&mut log)?;
        if log == current {
            return Ok(());
        }
        let old = self.ref_target(STASH_REF)?;
        let Some(newest) = log.newest() else {
            // This takes the lock itself, and fails if there is another entry by then.
            drop(lock_of_ref);
            return old.map_or(Ok(()), |old| self.delete_ref(STASH_REF, Some(old)));
        };
        let path = self.stash_log_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = lock(&path)?;
        file.write_all(&log.to_bytes()).context("could not write the stash reflog")?;
        file.commit().map_err(|e| anyhow!("could not write the stash reflog: {}", e.error))?;
        if old != Some(newest) {
            lock_of_ref.write_all(format!("{newest}\n").as_bytes()).context("could not write refs/stash")?;
            lock_of_ref.commit().map_err(|e| anyhow!("could not write refs/stash: {}", e.error))?;
        }
        Ok(())
    }

    /// The line for the stash `commit` that Git wrote when it was made.
    fn stash_line(&self, commit: ObjectId) -> Result<LogLine> {
        let committer = self.git.find_commit(commit)?.committer()?.to_owned()?;
        LogLine::new(commit, &committer, self.commit_info(commit)?.summary())
    }

    /// What `log` becomes when `refs/stash` moves to `newest`: the entries above that one go. If the list doesn't have it,
    /// or if this is known to `add` an entry, it goes on top instead. This is for operations that Veyra recorded before
    /// 1.3.38, without the list.
    pub fn stash_log_up_to(&self, log: &StashLog, newest: Option<ObjectId>, add: bool) -> Result<StashLog> {
        let Some(newest) = newest else { return Ok(StashLog::default()) };
        let mut lines = log.lines.clone();
        match lines.iter().rposition(|line| line.commit == newest).filter(|_| !add) {
            Some(i) => lines.truncate(i + 1),
            None => lines.push(self.stash_line(newest)?),
        }
        Ok(StashLog { lines })
    }

    /// Put the stash `commit` on top of the list, unless it is there already, as in Git. (Further down doesn't count.)
    pub fn stash_store(&self, commit: ObjectId, message: &str) -> Result<()> {
        let committer = match self.git.committer() {
            Some(committer) => committer?.to_owned()?,
            // (Git makes up an identity here, so that this can't fail.)
            None => gix::actor::Signature {
                time: gix::date::Time::now_local_or_utc(),
                ..self.git.find_commit(commit)?.committer()?.to_owned()?
            },
        };
        let line = LogLine::new(commit, &committer, message)?;
        self.edit_stash_log(|log| {
            if log.newest() != Some(commit) {
                log.lines.push(line);
            }
            Ok(())
        })
    }

    /// Stash entries, newest first.
    pub fn stash_list(&self) -> Result<Vec<StashEntry>> {
        Ok(self.stash_log()?.entries())
    }

    /// Resolve `stash@{n}` / `n` / `None` (= 0) to an entry.
    pub fn stash_entry(&self, spec: Option<&str>) -> Result<StashEntry> {
        let n = match spec {
            None => 0,
            Some(s) => {
                let inner = s.strip_prefix("stash@{").and_then(|r| r.strip_suffix('}')).unwrap_or(s);
                inner
                    .parse::<usize>()
                    .map_err(|_| anyhow!("'{s}' is not a stash entry (use a number or stash@{{n}})"))?
            }
        };
        let list = self.stash_list()?;
        if list.is_empty() {
            bail!("no stash entries");
        }
        list.into_iter().nth(n).ok_or_else(|| anyhow!("stash@{{{n}}} does not exist"))
    }

    fn stash_commit(&self, tree: ObjectId, parents: &[ObjectId], message: &str) -> Result<ObjectId> {
        let committer: gix::actor::Signature =
            self.git.committer().ok_or_else(|| anyhow!("no committer identity"))??.to_owned()?;
        let author: gix::actor::Signature =
            self.git.author().ok_or_else(|| anyhow!("no author identity"))??.to_owned()?;
        let commit = gix::objs::Commit {
            message: format!("{message}\n").as_str().into(),
            tree,
            author,
            committer,
            encoding: None,
            parents: parents.iter().copied().collect(),
            extra_headers: Default::default(),
        };
        Ok(self.git.write_object(&commit)?.detach())
    }

    /// Save local changes to a new stash entry and reset them away. Returns the stash commit,
    /// or `None` if there was nothing to save.
    ///
    /// That ends a merge, cherry-pick or revert: the next commit would conclude it, without its changes. What the
    /// merge had put aside gets an entry of its own.
    pub fn stash_push(
        &self,
        message: Option<&str>,
        include_untracked: bool,
        keep_index: bool,
    ) -> Result<Option<ObjectId>> {
        self.require_identity()?;
        let head = self.head_commit_id()?.context("you do not have the initial commit yet")?;
        let index_file = self.load_index()?;
        if index_file.entries().iter().any(|e| e.stage_raw() != 0) {
            bail!("cannot stash: there are unresolved conflicts");
        }
        let head_flat = self.flat_from_commit(head)?;
        let index = flat::flat_from_index_state(&index_file);
        let mut snapshot = self.snapshot_to_stash(include_untracked)?;
        // Changes that the status doesn't show stay where they are.
        let target_index = if keep_index { index.clone() } else { head_flat.clone() };
        self.keep_marked_changes(&snapshot.marked, &index, &target_index, &mut snapshot.flat, false)?;
        let tracked: FlatTree =
            snapshot.flat.iter().filter(|(p, _)| index.contains_key(*p)).map(|(p, e)| (p.clone(), *e)).collect();
        let untracked: FlatTree =
            snapshot.flat.iter().filter(|(p, _)| !index.contains_key(*p)).map(|(p, e)| (p.clone(), *e)).collect();
        let has_untracked = include_untracked && !untracked.is_empty();
        if tracked == head_flat && index == head_flat && !has_untracked {
            return Ok(None);
        }

        let info = self.commit_info(head)?;
        let branch = match self.head_state()? {
            crate::HeadState::Branch { name, .. } => crate::refs::shorten(&name.to_str_lossy()).to_owned(),
            crate::HeadState::Detached(_) => "(no branch)".into(),
        };
        let subject = format!("{} {}", crate::short(&head), info.summary());
        let i = self.stash_commit(self.write_flat(&index)?, &[head], &format!("index on {branch}: {subject}"))?;
        let mut parents = vec![head, i];
        if has_untracked {
            let u = self.stash_commit(
                self.write_flat(&untracked)?,
                &[],
                &format!("untracked files on {branch}: {subject}"),
            )?;
            parents.push(u);
        }
        let label = match message {
            Some(m) => format!("On {branch}: {m}"),
            None => format!("WIP on {branch}: {subject}"),
        };
        let w = self.stash_commit(self.write_flat(&tracked)?, &parents, &label)?;

        self.stash_store(w, &label)?;

        // Reset the changes away (keeping the index with --keep-index). Only tracked paths, plus
        // untracked files that went into the stash, are touched; other untracked files stay.
        let relevant: BTreeSet<&BString> = head_flat.keys().chain(index.keys()).collect();
        let mut current: FlatTree =
            snapshot.flat.iter().filter(|(p, _)| relevant.contains(p)).map(|(p, e)| (p.clone(), *e)).collect();
        if has_untracked {
            current.extend(untracked.iter().map(|(p, e)| (p.clone(), *e)));
        }
        let stats = self.apply_worktree(&current, &target_index, &target_index)?;
        let marks = self.index_marks()?.carried_in_move(&index, &target_index);
        let marks = marks.without_intents(|p| has_untracked && untracked.contains_key(p));
        self.write_index_with_marks(&target_index, &stats, &marks, &Default::default())?;
        self.clear_stopped_state()?;
        self.end_merge_autostash(false)?;
        Ok(Some(w))
    }

    /// What is in the stash `commit`. Fails if it isn't one.
    fn stash(&self, commit: ObjectId) -> Result<Stash> {
        let info = self.commit_info(commit)?;
        let (base, index, untracked) = match info.parents.as_slice() {
            [b, i] => (b, i, None),
            [b, i, u] => (b, i, Some(self.commit_tree_id(*u)?)),
            _ => bail!("{} is not a stash commit", crate::short(&commit)),
        };
        Ok(Stash {
            base: self.commit_tree_id(*base)?,
            index: self.commit_tree_id(*index)?,
            files: info.tree,
            untracked,
        })
    }

    /// Is `commit` a stash?
    pub fn is_stash(&self, commit: ObjectId) -> bool {
        self.stash(commit).is_ok()
    }

    /// The untracked files in the stash `commit`.
    pub fn stash_untracked(&self, commit: ObjectId) -> Result<FlatTree> {
        self.stash(commit)?.untracked.map_or(Ok(FlatTree::new()), |tree| self.flat_from_tree(tree))
    }

    fn merge_stash(&self, stash: &Stash, ours: ObjectId) -> Result<StashMerge<'_>> {
        let labels = gix::merge::blob::builtin_driver::text::Labels {
            ancestor: Some("stash base".into()),
            current: Some("Updated upstream".into()),
            other: Some("Stashed changes".into()),
        };
        self.ensure_merge_blobs(stash.base, ours, stash.files)?;
        let mut outcome = self
            .git
            .merge_trees(stash.base, ours, stash.files, labels, self.git.tree_merge_options()?)
            .map_err(|e| anyhow!("could not apply the stash: {e}"))?;
        let merged = outcome.tree.write()?.detach();
        if !outcome.has_unresolved_conflicts(TreatAsUnresolved::git()) {
            return Ok(StashMerge::Clean(merged));
        }
        Ok(match self.structural_pass(&outcome, stash.base, ours, stash.files, merged)? {
            StructuralPass::Clean(merged, _) => StashMerge::Clean(merged),
            StructuralPass::Partial(resolved) => StashMerge::Conflicts { outcome: Box::new(outcome), merged, resolved },
        })
    }

    /// `files` with the changes of the stash `commit` to tracked files, unless there are conflicts. Nothing on disk
    /// changes.
    pub fn with_stash(&self, files: &FlatTree, commit: ObjectId) -> Result<Option<FlatTree>> {
        let stash = self.stash(commit)?;
        // What is merged structurally here is no news to the user yet.
        let notes = self.take_auto_resolutions();
        let merge = self.merge_stash(&stash, self.write_flat(files)?);
        *self.auto_resolutions.lock().unwrap_or_else(|e| e.into_inner()) = notes;
        match merge? {
            StashMerge::Clean(merged) => Ok(Some(self.flat_from_tree(merged)?)),
            StashMerge::Conflicts { .. } => Ok(None),
        }
    }

    /// The index `ours` with what was staged when `stash` was made.
    fn with_stashed_index(&self, stash: &Stash, ours: ObjectId) -> Result<FlatTree> {
        self.ensure_merge_blobs(stash.base, ours, stash.index)?;
        let mut outcome = self
            .git
            .merge_trees(stash.base, ours, stash.index, Default::default(), self.git.tree_merge_options()?)
            .map_err(|e| anyhow!("could not apply the stash: {e}"))?;
        if outcome.has_unresolved_conflicts(TreatAsUnresolved::git()) {
            bail!("the staged changes in the stash conflict with the index\n  hint: try without --index");
        }
        let merged = outcome.tree.write()?.detach();
        self.flat_from_tree(merged)
    }

    /// Apply a stash entry to the worktree (and the index, with `restore_index`). If it refuses, nothing was changed.
    pub fn stash_apply(&self, commit: ObjectId, restore_index: bool) -> Result<StashApply> {
        let stash = self.stash(commit)?;
        if !self.index_conflicts()?.is_empty() {
            bail!("cannot apply a stash while there are unresolved conflicts");
        }
        // Untracked files must not overwrite anything.
        let untracked = self.stash_untracked(commit)?;
        let workdir = self.workdir()?.to_owned();
        for p in untracked.keys() {
            if workdir.join(crate::repo::fs_path(p.as_ref())?).exists() {
                bail!(
                    "{p} already exists, so the stash's untracked files can't be restored\n  hint: move it away and try again"
                );
            }
        }
        self.refuse_to_lose(untracked.keys())?;

        // As in Git, what is staged is merged with, not HEAD.
        let index = self.flat_index()?;
        let ours = self.write_flat(&index)?;
        let merge = self.merge_stash(&stash, ours)?;
        let (StashMerge::Clean(merged) | StashMerge::Conflicts { merged, .. }) = &merge;
        let merged_flat = self.flat_from_tree(*merged)?;
        let changes = flat::diff(&index, &merged_flat);
        if let Some(sparse) = self.sparse()? {
            let changed = changes.iter().map(|c| &c.path).chain(untracked.keys());
            let outside: Vec<BString> = changed.filter(|p| !sparse.includes(p.as_bstr())).cloned().collect();
            if !outside.is_empty() {
                bail!(
                    "the stash changes files outside the sparse checkout, where nothing is written:{}\n  \
                     hint: add their directories with `veyra sparse add`, or everything with `veyra sparse disable`",
                    crate::saving::list(&outside)
                );
            }
        }
        // Changes come back unstaged, except new files (which would be untracked).
        let new_index = if restore_index {
            self.with_stashed_index(&stash, ours)?
        } else {
            let added = changes.iter().filter(|c| c.old.is_none()).filter_map(|c| Some((&c.path, c.new?)));
            flat::with_files(&index, added)
        };

        let applied = match merge {
            StashMerge::Conflicts { outcome, merged, resolved } => {
                StashApply::Conflicts(self.write_conflicted_result(&outcome, &index, merged, &resolved)?)
            }
            StashMerge::Clean(merged) => {
                self.checkout_from(&index, merged, false)?;
                let paths = changes.len() + untracked.len();
                // What comes back has to show in the status, so without marks (as in Git).
                let mut marks = self.index_marks()?.carried(&merged_flat, &new_index);
                for change in changes {
                    marks.set(change.path, Default::default());
                }
                self.write_index_with_marks(&new_index, &BTreeMap::new(), &marks, &Default::default())?;
                StashApply::Applied { paths }
            }
        };
        if !untracked.is_empty() {
            let writes: Vec<_> = untracked.iter().map(|(p, e)| (p.clone(), Some(*e))).collect();
            self.write_worktree(&writes, AttributeSource::Target(&untracked))?;
        }
        Ok(applied)
    }

    /// Remove a stash entry.
    pub fn stash_drop(&self, entry: &StashEntry) -> Result<()> {
        self.edit_stash_log(|log| {
            if log.entries().get(entry.index).is_none_or(|now| now.commit != entry.commit) {
                bail!("the stash list was changed by another program, so nothing was dropped");
            }
            *log = log.after_dropping(std::slice::from_ref(entry));
            Ok(())
        })
    }

    /// Delete all stash entries.
    pub fn stash_clear(&self) -> Result<usize> {
        let mut n = 0;
        self.edit_stash_log(|log| {
            n = log.lines.len();
            *log = StashLog::default();
            Ok(())
        })?;
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::commit::CommitRequest;
    use crate::worktree::Pathspec;

    /// A repository with a commit of the files `a` and `k`, which are both "base".
    pub(crate) struct Fixture {
        dir: tempfile::TempDir,
        pub(crate) repo: Repo,
    }

    impl Fixture {
        pub(crate) fn new() -> Fixture {
            Self::with_config(&[])
        }

        fn with_config(config: &[(&str, &str)]) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let mut repo = Repo::init(dir.path(), Some("main")).unwrap();
            let file = repo.config_path(crate::config::Scope::Local).unwrap();
            for (key, value) in
                [("user.name", "T"), ("user.email", "t@e"), ("core.autocrlf", "false")].iter().chain(config)
            {
                crate::config::set_in_file(&file, key, value).unwrap();
            }
            repo.reload().unwrap();
            let fx = Fixture { dir, repo };
            fx.commit(&[("a", "base\n"), ("k", "base\n")]);
            fx
        }

        pub(crate) fn write(&self, file: &str, content: &str) {
            std::fs::write(self.dir.path().join(file), content).unwrap();
        }

        pub(crate) fn read(&self, file: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(file)).unwrap()
        }

        pub(crate) fn commit(&self, files: &[(&str, &str)]) {
            for (file, content) in files {
                self.write(file, content);
            }
            self.repo.add(&Pathspec::all(), false).unwrap();
            self.repo.commit(&CommitRequest { message: "commit\n".into(), ..Default::default() }).unwrap();
        }

        pub(crate) fn stash(&self, message: &str) -> ObjectId {
            self.repo.stash_push(Some(message), false, false).unwrap().unwrap()
        }

        /// The messages of all entries, newest first.
        pub(crate) fn messages(&self) -> Vec<String> {
            self.repo.stash_list().unwrap().into_iter().map(|e| e.message).collect()
        }
    }

    /// An entry for each letter, oldest first.
    fn log(entries: &str) -> StashLog {
        let line = |c: char| LogLine {
            commit: ObjectId::from_hex(c.to_string().repeat(40).as_bytes()).unwrap(),
            rest: format!("Ada <ada@x> 1792483200 +0800\t{c}").into(),
        };
        StashLog { lines: entries.chars().map(line).collect() }
    }

    /// Otherwise the next commit would conclude the merge, without its changes.
    #[test]
    fn a_stash_ends_a_merge() {
        let fx = Fixture::new();
        let head = fx.repo.head_commit_id().unwrap().unwrap();
        let merge = |changes: &[&str]| {
            for file in ["MERGE_HEAD", "MERGE_MSG", "SQUASH_MSG"] {
                std::fs::write(fx.repo.git_dir().join(file), format!("{head}\n")).unwrap();
            }
            changes.iter().for_each(|file| fx.write(file, "merged\n"));
            fx.repo.add(&Pathspec::all(), false).unwrap();
            assert_eq!(fx.repo.merge_head().unwrap(), Some(head));
        };
        let notes = || fx.repo.progress().unwrap().into_keys().collect::<Vec<_>>();
        merge(&["a", "new"]);
        fx.stash("all");
        assert_eq!((fx.read("a").as_str(), notes()), ("base\n", vec![]));
        // What stays in the index is no merge either.
        merge(&["a"]);
        fx.repo.stash_push(None, false, true).unwrap().unwrap();
        assert_eq!((fx.read("a").as_str(), notes()), ("merged\n", vec![]));
        fx.repo.reset(head, crate::checkout::ResetMode::Hard).unwrap();
        // There is nothing to put away, so it goes on.
        merge(&[]);
        assert_eq!(fx.repo.stash_push(None, false, false).unwrap(), None);
        assert_eq!(notes(), ["MERGE_HEAD", "MERGE_MSG", "SQUASH_MSG"]);
    }

    #[test]
    fn the_reflog_is_read_and_written() {
        let raw = "0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 Ada <ada@x> 1792483200 +0800\tWIP on main: abc subject\n1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 Ada <ada@x> 1792483201 +0800\tOn main: \u{e9}\tx\n";
        let log = StashLog::parse(raw.as_bytes());
        let entries: Vec<_> = log.entries().into_iter().map(|e| (e.index, e.message, e.time)).collect();
        assert_eq!(
            entries,
            [
                (0, "On main: \u{e9}\tx".to_owned(), 1_792_483_201),
                (1, "WIP on main: abc subject".to_owned(), 1_792_483_200)
            ]
        );
        assert_eq!(log.to_bytes(), raw.as_bytes());
        // What isn't an entry is left out, and the lines after it still follow each other.
        let broken = raw.replacen('\n', "\nsecond line of a message\n", 1);
        assert_eq!(StashLog::parse(broken.as_bytes()), log);
        assert_eq!(StashLog::parse(b""), StashLog::default());
    }

    #[test]
    fn a_message_stays_on_one_line() {
        let who = gix::actor::Signature { name: "Ada".into(), email: "ada@x".into(), time: Default::default() };
        let line = LogLine::new(ObjectId::null(gix::hash::Kind::Sha1), &who, " On main: x  y\r\n z\n").unwrap();
        assert_eq!(line.rest, "Ada <ada@x> 0 +0000\tOn main: x y z");
    }

    #[test]
    fn changes_are_made_to_the_list_as_it_is_now() {
        for (from, to, current, expected) in [
            // Dropped entries come back to their places.
            ("ab", "abc", "ab", "abc"),
            ("ac", "abc", "ac", "abc"),
            ("", "abc", "", "abc"),
            // Added ones go.
            ("abc", "ab", "abc", "ab"),
            ("abc", "", "abc", ""),
            // It is like that already.
            ("ab", "a", "a", "a"),
            ("a", "ab", "ab", "ab"),
            // Others were added or dropped since.
            ("ab", "abc", "abd", "abcd"),
            ("", "abc", "d", "abcd"),
            ("c", "abc", "cd", "abcd"),
            ("ac", "abc", "cd", "bcd"),
            ("abc", "ab", "abcd", "abd"),
            ("abc", "", "bcd", "d"),
            // The same one is there twice: it is the place that counts.
            ("aba", "ab", "aba", "ab"),
            ("aba", "ba", "aba", "ba"),
            ("aba", "aa", "aba", "aa"),
            ("aba", "", "aba", ""),
            ("ab", "aba", "ab", "aba"),
            ("ba", "aba", "ba", "aba"),
            ("aa", "aba", "aa", "aba"),
            ("", "aba", "", "aba"),
            ("", "aba", "c", "abac"),
            ("aba", "ab", "abac", "abc"),
            ("aba", "ba", "abac", "bac"),
            ("ab", "aba", "abc", "abac"),
            ("ba", "aba", "bac", "abac"),
            ("aba", "ab", "ab", "ab"),
            ("ab", "aba", "aba", "aba"),
        ] {
            assert_eq!(
                StashLog::three_way(&log(from), &log(to), &log(current)),
                log(expected),
                "{from}, {to}, {current}"
            );
        }
        let dropped = |list: &str, other: &str| -> Vec<usize> {
            log(list).without(&log(other)).into_iter().map(|entry| entry.index).collect()
        };
        assert_eq!((dropped("aba", "ab"), dropped("aba", "ba"), dropped("aba", "aa")), (vec![0], vec![2], vec![1]));
        assert_eq!((dropped("abc", ""), dropped("abc", "abcd")), (vec![0, 1, 2], vec![]));
        for (entries, left) in [(&[][..], "aba"), (&[0], "ab"), (&[2], "ba"), (&[0, 1], "a"), (&[0, 1, 2], "")] {
            let all = log("aba").entries();
            let dropped: Vec<StashEntry> = entries.iter().map(|i: &usize| all[*i].clone()).collect();
            assert_eq!(log("aba").after_dropping(&dropped), log(left));
        }
    }

    /// As in Git, a stash gets another entry if it isn't on top already. For an autostash, one anywhere is enough.
    #[test]
    fn the_same_stash_can_have_two_entries() {
        let fx = Fixture::new();
        fx.write("a", "1\n");
        let one = fx.stash("one");
        fx.write("a", "2\n");
        let two = fx.stash("two");
        fx.repo.stash_store(two, "again").unwrap();
        assert_eq!(fx.messages(), ["On main: two", "On main: one"]);
        fx.repo.store_autostash(one).unwrap();
        assert_eq!(fx.messages(), ["On main: two", "On main: one"]);
        fx.repo.stash_store(one, "again").unwrap();
        fx.repo.store_autostash(two).unwrap();
        assert_eq!(fx.messages(), ["again", "On main: two", "On main: one"]);
        fx.repo.stash_drop(&fx.repo.stash_entry(Some("2")).unwrap()).unwrap();
        assert_eq!(fx.messages(), ["again", "On main: two"]);
    }

    #[test]
    fn entries_are_added_and_dropped() {
        // The list is written even where reflogs are off, as by Git.
        let fx = Fixture::with_config(&[("core.logAllRefUpdates", "false")]);
        let mut commits = Vec::new();
        for i in 0..4 {
            fx.write("a", &format!("{i}\n"));
            commits.push(fx.stash(&format!("m{i}\n")));
        }
        assert_eq!(fx.messages(), ["On main: m3", "On main: m2", "On main: m1", "On main: m0"]);
        let entry = |i: &str| fx.repo.stash_entry(Some(i)).unwrap();
        let old = entry("stash@{2}");
        fx.repo.stash_drop(&entry("0")).unwrap();
        fx.repo.stash_drop(&entry("1")).unwrap();
        assert_eq!(fx.messages(), ["On main: m2", "On main: m0"]);
        assert_eq!(fx.repo.ref_target(STASH_REF).unwrap(), Some(commits[2]));
        assert!(fx.repo.stash_drop(&old).is_err(), "there is another one in its place");
        assert_eq!(fx.repo.stash_clear().unwrap(), 2);
        assert_eq!(fx.repo.ref_target(STASH_REF).unwrap(), None);
        assert!(fx.messages().is_empty() && !fx.repo.stash_log_path().exists());
        assert_eq!(fx.repo.stash_clear().unwrap(), 0);
    }

    #[test]
    fn no_other_program_changes_the_list_meanwhile() {
        let fx = Fixture::new();
        fx.write("a", "1\n");
        let commit = fx.stash("one");
        let lock = fx.repo.common_dir().join("refs/stash.lock");
        std::fs::write(&lock, "").unwrap();
        let err = fx.repo.stash_clear().unwrap_err().to_string();
        assert!(err.contains("could not lock the stash list"), "{err}");
        std::fs::remove_file(&lock).unwrap();
        let is_locked = |_: &mut StashLog| {
            assert!(lock.exists());
            Ok(())
        };
        fx.repo.edit_stash_log(is_locked).unwrap();
        assert!(!lock.exists());
        assert_eq!(fx.repo.stash_log().unwrap().newest(), Some(commit));
    }

    #[test]
    fn a_reference_without_its_reflog_is_an_entry() {
        let fx = Fixture::new();
        fx.write("a", "1\n");
        fx.stash("one");
        std::fs::remove_file(fx.repo.stash_log_path()).unwrap();
        assert_eq!(fx.messages(), ["On main: one"]);
        fx.write("a", "2\n");
        fx.stash("two");
        assert_eq!(fx.messages(), ["On main: two", "On main: one"]);
        assert_eq!(std::fs::read_to_string(fx.repo.stash_log_path()).unwrap().lines().count(), 2);
    }

    #[test]
    fn the_list_can_follow_the_reference() {
        let fx = Fixture::new();
        let mut commits = Vec::new();
        for i in 0..3 {
            fx.write("a", &format!("{i}\n"));
            commits.push(fx.stash(&format!("m{i}")));
        }
        let log = fx.repo.stash_log().unwrap();
        let up_to = |log: &StashLog, newest: Option<usize>| -> StashLog {
            fx.repo.stash_log_up_to(log, newest.map(|i| commits[i]), false).unwrap()
        };
        let one = up_to(&log, Some(0));
        assert_eq!(one.entries().len(), 1);
        assert_eq!(up_to(&log, Some(2)), log);
        assert_eq!(up_to(&log, None), StashLog::default());
        let messages = |log: StashLog| -> Vec<String> { log.entries().into_iter().map(|e| e.message).collect() };
        assert_eq!(messages(up_to(&one, Some(2))), ["On main: m2", "On main: m0"]);
        // It was there twice.
        let again = fx.repo.stash_log_up_to(&log, Some(commits[1]), true).unwrap();
        assert_eq!(messages(again), ["On main: m1", "On main: m2", "On main: m1", "On main: m0"]);
    }

    #[test]
    fn a_stash_is_applied_to_what_is_staged() {
        let fx = Fixture::new();
        fx.write("a", "edited\n");
        let commit = fx.stash("one");
        // The same change is staged already, but not in the file. Another one is staged, too.
        for (file, content) in [("a", "edited\n"), ("k", "staged\n")] {
            fx.write(file, content);
        }
        fx.repo.add(&Pathspec::all(), false).unwrap();
        fx.write("a", "base\n");
        let staged = fx.repo.flat_index().unwrap();
        assert!(matches!(fx.repo.stash_apply(commit, false).unwrap(), StashApply::Applied { paths: 0 }));
        assert_eq!(fx.repo.flat_index().unwrap(), staged);
        assert_eq!((fx.read("a"), fx.read("k")), ("base\n".into(), "staged\n".into()));
    }

    #[test]
    fn what_was_staged_comes_back_to_another_commit() {
        let fx = Fixture::new();
        fx.write("a", "staged\n");
        fx.repo.add(&Pathspec::all(), false).unwrap();
        fx.write("k", "edited\n");
        let commit = fx.stash("one");
        fx.commit(&[("other", "x\n")]);
        let before = fx.repo.flat_index().unwrap();
        fx.repo.stash_apply(commit, true).unwrap();
        let changed: Vec<BString> =
            flat::diff(&before, &fx.repo.flat_index().unwrap()).into_iter().map(|c| c.path).collect();
        assert_eq!(changed, ["a"]);
        assert_eq!(fx.read("k"), "edited\n");
        // With a conflict in the index, nothing is changed.
        fx.repo.reset(fx.repo.head_commit_id().unwrap().unwrap(), crate::checkout::ResetMode::Hard).unwrap();
        fx.commit(&[("a", "different\n")]);
        let err = fx.repo.stash_apply(commit, true).unwrap_err().to_string();
        assert!(err.contains("try without --index"), "{err}");
        assert_eq!((fx.read("a"), fx.read("k")), ("different\n".into(), "base\n".into()));
    }

    #[test]
    fn what_a_stash_would_change_is_known_beforehand() {
        let fx = Fixture::new();
        fx.write("a", "edited\n");
        let commit = fx.stash("one");
        let head = fx.repo.flat_head().unwrap();
        let merged = fx.repo.with_stash(&head, commit).unwrap().unwrap();
        assert_eq!(fx.repo.read_blob(merged[&BString::from("a")].id).unwrap(), b"edited\n");
        assert_eq!(fx.read("a"), "base\n");
        fx.commit(&[("a", "different\n")]);
        assert_eq!(fx.repo.with_stash(&fx.repo.flat_head().unwrap(), commit).unwrap(), None);
        assert!(!fx.repo.is_stash(fx.repo.head_commit_id().unwrap().unwrap()));
    }
}
