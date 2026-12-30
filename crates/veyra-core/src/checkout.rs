//! Moving the index and worktree between trees: switch, reset and restore.
//!
//! These all share one planner that carries over local changes on paths the move doesn't
//! touch, and refuses (rather than silently overwriting) when a path it must touch has
//! local changes. Higher layers snapshot the worktree before calling any of this, and what the
//! snapshot lacks is saved before it is overwritten (see [`crate::saving`]), so even `--force`
//! remains recoverable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::BString;
use gix::objs::tree::EntryKind;

use crate::conflicts::{IndexConflicts, in_conflict};
use crate::flat::{self, FlatEntry, FlatTree, ancestors};
use crate::marks::IndexMarks;
use crate::progress::Stopped;
use crate::saving::{Loss, Unsaved, WHY_NOT, list};
use crate::worktree::{AttributeSource, Pathspec, WorktreeState, is_attributes_file};
use crate::{HeadState, Repo};

/// Why a path blocks a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    pub path: BString,
    pub reason: &'static str,
}

/// Raised when a checkout would overwrite local work.
#[derive(Debug)]
pub struct WouldOverwrite {
    pub blockers: Vec<Blocker>,
    /// Those that couldn't be saved.
    pub lost: Vec<BString>,
}

impl std::fmt::Display for WouldOverwrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "your local changes would be overwritten:")?;
        for b in self.blockers.iter().take(20) {
            writeln!(f, "    {}  ({})", b.path, b.reason)?;
        }
        if self.blockers.len() > 20 {
            writeln!(f, "    … and {} more", self.blockers.len() - 20)?;
        }
        if !self.lost.is_empty() {
            return write!(
                f,
                "  hint: commit them first. With --force, `veyra undo` couldn't restore these, because {WHY_NOT}:{}",
                list(&self.lost)
            );
        }
        write!(
            f,
            "  hint: commit them first, or pass --force (your work is checkpointed first, and `veyra undo` brings it back)"
        )
    }
}

impl std::error::Error for WouldOverwrite {}

/// How `reset` treats the index and worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

impl Repo {
    /// Move index and worktree from HEAD's tree to `target_tree`, carrying over unrelated local
    /// changes (like `git switch`). HEAD itself is not changed.
    ///
    /// With files in conflict this refuses, unless both trees are the same, so that nothing has to
    /// be moved. `force` gives those files the target's version.
    pub fn checkout_tree(&self, target_tree: ObjectId, force: bool) -> Result<usize> {
        self.checkout_from(&self.flat_head()?, target_tree, force)
    }

    /// [`Self::checkout_tree`] from the tree `from` instead of HEAD's: what is staged beyond it is a local change.
    pub(crate) fn checkout_from(&self, from: &FlatTree, target_tree: ObjectId, force: bool) -> Result<usize> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let target = self.flat_from_tree(target_tree)?;
        let conflicts = IndexConflicts::of(&index_file);
        if !conflicts.is_empty() && !force {
            if *from == target {
                return Ok(0);
            }
            self.refuse_conflicts("move to another commit")?;
        }
        let changes = self.worktree_changes()?;
        let dirty: BTreeSet<BString> = changes.dirty_tracked();
        // A file that is only going to be added is as untracked as the others: nothing has its content.
        let mut untracked: BTreeSet<BString> = changes.untracked.iter().cloned().collect();
        let marks = self.marks_of(&index_file)?;
        untracked.extend(marks.intents().map(|(p, _)| p.clone()));
        let moves = flat::diff(from, &target);
        let moved: BTreeSet<&BString> = moves.iter().map(|c| &c.path).collect();
        let marked = self.changed_marked_files(&index_file, |p| moved.contains(&p.to_owned()))?;
        let sparse = self.sparse()?;

        let mut new_index = index.clone();
        let mut writes = Vec::new();
        let mut blockers = Vec::new();
        for change in &moves {
            let p = &change.path;
            let staged = index.get(p).copied();
            if staged != change.old {
                if staged == change.new {
                    continue; // already staged exactly what the target has
                }
                blockers.push(Blocker { path: p.clone(), reason: "staged changes" });
                continue;
            }
            if dirty.contains(p) {
                blockers.push(Blocker { path: p.clone(), reason: "local changes" });
                continue;
            }
            // (What the sparse checkout leaves out isn't written, only deleted.)
            let left_out = change.new.is_some() && sparse.as_ref().is_some_and(|s| !s.includes(p.as_ref()));
            if marked.get(p).is_some_and(|m| !m.deleted) && !left_out {
                blockers.push(Blocker {
                    path: p.clone(),
                    reason: "local changes; the file is marked assume-unchanged or skip-worktree",
                });
                continue;
            }
            if change.old.is_none() && change.new.is_some() {
                if untracked.contains(p) {
                    blockers.push(Blocker { path: p.clone(), reason: "untracked file would be overwritten" });
                    continue;
                }
                let mut prefix = p.clone();
                prefix.push(b'/');
                if untracked.iter().any(|u| u.starts_with(prefix.as_slice())) {
                    blockers.push(Blocker { path: p.clone(), reason: "untracked files in the way" });
                    continue;
                }
                if let Some(parent) = ancestors(p).find(|a| untracked.contains(a)) {
                    blockers.push(Blocker { path: parent, reason: "untracked file in the way" });
                    continue;
                }
            }
            match change.new {
                Some(e) => new_index.insert(p.clone(), e),
                None => new_index.remove(p),
            };
            writes.push((p.clone(), change.new));
        }
        if !blockers.is_empty() {
            if !force {
                let paths: Vec<BString> = blockers.iter().map(|b| b.path.clone()).collect();
                return Err(WouldOverwrite { lost: self.would_lose(&paths)?, blockers }.into());
            }
            for b in &blockers {
                let entry = target.get(&b.path).copied();
                match entry {
                    Some(e) => new_index.insert(b.path.clone(), e),
                    None => new_index.remove(&b.path),
                };
                writes.push((b.path.clone(), entry));
            }
        }
        for path in conflicts.paths() {
            let entry = target.get(path).copied();
            if let Some(e) = entry {
                new_index.insert(path.clone(), e);
            }
            if !writes.iter().any(|(p, _)| p == path) {
                writes.push((path.clone(), entry));
            }
        }
        let count = writes.len();
        let written = writes.iter().map(|(p, _)| p).filter(|p| new_index.contains_key(*p));
        flat::refuse_file_and_directory(&new_index, written)?;
        self.before_overwriting(&writes, sparse.as_ref(), if force { Loss::Allow } else { Loss::Refuse })?;
        let stats = self.write_worktree(&writes, AttributeSource::Target(&new_index))?;
        let marks = marks.carried_in_move(&index, &new_index);
        self.write_index_with_marks(&new_index, &stats, &marks, &IndexConflicts::default())?;
        Ok(count)
    }

    /// Switch to a branch (`refs/heads/<name>`) or detach at a commit. Like `git switch`, this refuses while something
    /// is in progress that would be left behind or taken along, unless `force` is given.
    pub fn switch(&self, target: SwitchTarget, force: bool) -> Result<()> {
        self.switch_with(target, force, OnStopped::Refuse)
    }

    /// [`Self::switch`], with a choice of what becomes of a merge, cherry-pick or revert that stopped. With `force`, it
    /// is over, like with `git checkout -f`. What a merge that is over had put aside goes into the stash list.
    pub fn switch_with(&self, target: SwitchTarget, force: bool, stopped: OnStopped) -> Result<()> {
        let (commit, label) = match &target {
            SwitchTarget::Branch(full) => {
                let id = self.ref_target(full)?;
                (id, full.clone())
            }
            SwitchTarget::Detach(id) => (Some(*id), id.to_string()),
        };
        match stopped {
            _ if force => {}
            OnStopped::GoOn if commit == self.head_commit_id()? => {}
            OnStopped::GoOn | OnStopped::Refuse => self.refuse_while_stopped("switch branch")?,
            // (Otherwise nothing would tell what the files in conflict come from.)
            OnStopped::End => self.refuse_conflicts("move to another commit")?,
        }
        let tree = match commit {
            Some(c) => self.commit_tree_id(c)?,
            None => self.empty_tree_id(), // unborn branch
        };
        self.checkout_tree(tree, force).map_err(can_be_forced)?;
        // (Files may still be in conflict after a stash was applied. They keep what is noted about them.)
        if force || (stopped != OnStopped::GoOn && self.index_conflicts()?.is_empty()) {
            self.clear_stopped_state()?;
        }
        // (Git takes `@{-1}` from this, so a detached HEAD is its commit.)
        let from = match self.head_state()? {
            HeadState::Detached(id) => id.to_string(),
            HeadState::Branch { .. } => self.head_label()?,
        };
        let reflog = format!("checkout: moving from {from} to {}", crate::refs::shorten(&label));
        match target {
            SwitchTarget::Branch(full) => self.set_head_symbolic(&full, &reflog)?,
            SwitchTarget::Detach(id) => self.set_head_detached(id, &reflog)?,
        }
        if self.merge_head()?.is_none() {
            self.end_merge_autostash(false)?;
        }
        Ok(())
    }

    /// `git reset [--soft|--mixed|--hard] <commit>`; with `None`, HEAD stays on a branch without commits. That ends a merge, cherry-pick or revert that stopped: otherwise
    /// the next commit would conclude it, without its changes, or together with others. What the merge had put aside
    /// goes into the stash list. `Soft` keeps what is staged, so like Git, it refuses to leave the commit during a
    /// merge, or with files in conflict. At the same commit, those stay as they are.
    pub fn reset(&self, commit: impl Into<Option<ObjectId>>, mode: ResetMode) -> Result<()> {
        let commit = commit.into();
        let old = self.head_commit_id()?;
        let ends = mode != ResetMode::Soft || (self.merge_head()?.is_none() && self.index_conflicts()?.is_empty());
        if !ends && commit != old {
            self.refuse_conflicts("move to another commit")?;
            return Err(Stopped::Merge.refusal("do a soft reset"));
        }
        let target = match commit {
            Some(commit) => self.flat_from_tree(self.commit_tree_id(commit)?)?,
            None => FlatTree::default(),
        };
        // Like in Git, the index has nothing but the target afterwards, so no intents to add.
        let marks_after = |index: &FlatTree| -> Result<IndexMarks> {
            Ok(self.index_marks()?.carried_in_move(index, &target).without_intents(|_| true))
        };
        if mode == ResetMode::Hard {
            let index = self.flat_index()?;
            let state = self.worktree_state()?;
            let conflicts = self.index_conflicts()?;
            let relevant: BTreeSet<&BString> = index.keys().chain(target.keys()).chain(conflicts.paths()).collect();
            let mut current: FlatTree =
                state.flat.iter().filter(|(p, _)| relevant.contains(p)).map(|(p, e)| (p.clone(), *e)).collect();
            self.keep_marked_changes(&state.marked, &index, &target, &mut current, true)?;
            self.discard_changes(&current, &target)?;
            let stats = self.apply_worktree(&current, &target, &target)?;
            self.write_index_with_marks(&target, &stats, &marks_after(&index)?, &IndexConflicts::default())?;
        } else if mode == ResetMode::Mixed {
            let marks = marks_after(&self.flat_index()?)?;
            self.write_index_with_marks(&target, &BTreeMap::new(), &marks, &IndexConflicts::default())?;
        }
        if ends {
            self.clear_stopped_state()?;
        }
        if let Some(commit) = commit {
            let reflog = format!("reset: moving to {}", crate::short(&commit));
            self.update_head_target(commit, old, &reflog)?;
        }
        if ends {
            self.end_merge_autostash(false)?;
        }
        Ok(())
    }

    /// Note where HEAD is, so that `reset --hard ORIG_HEAD` goes back there. Git does that before a merge, rebase or
    /// reset, and also when it stashes, brings back what was staged, or gives up or skips something, because it resets then.
    pub fn note_orig_head(&self) -> Result<()> {
        let Some(head) = self.head_commit_id()? else { return Ok(()) };
        std::fs::write(self.git_dir().join("ORIG_HEAD"), format!("{head}\n")).context("could not write ORIG_HEAD")
    }

    /// What was checked out before the last switch, as HEAD's reflog says (`-`, or `@{-1}` in Git): the name of a branch, or
    /// the id of a commit.
    pub fn previous_checkout(&self) -> Result<String> {
        let prior = self.git.head()?.prior_checked_out_branches()?.unwrap_or_default();
        let Some((name, commit)) = prior.last() else {
            bail!("no previous branch: nothing else was checked out here before");
        };
        let name = name.to_string();
        // (Before 1.4, Veyra didn't note the commit of a detached HEAD as Git does.)
        if ObjectId::from_hex(name.as_bytes()).is_ok() || name.starts_with("HEAD (detached at ") {
            return Ok(commit.to_string());
        }
        if self.ref_target(&crate::refs::branch_full_name(&name)?)?.is_none() {
            bail!("the previous branch '{name}' doesn't exist anymore");
        }
        Ok(name)
    }

    /// Before the working tree is changed from `current` to `target`: changes of tracked files may be lost, others not.
    pub(crate) fn discard_changes(&self, current: &FlatTree, target: &FlatTree) -> Result<()> {
        let changes: Vec<_> = flat::diff(current, target).into_iter().map(|c| (c.path, c.new)).collect();
        self.before_overwriting(&changes, self.sparse()?.as_ref(), Loss::Tracked)
    }

    /// `git restore [--source=<tree>] <paths>` — make worktree files match the index (or a tree).
    /// Returns the paths that were rewritten or deleted. Each argument must select something, or nothing is
    /// changed.
    pub fn restore_worktree(&self, spec: &Pathspec, source_tree: Option<ObjectId>) -> Result<Vec<BString>> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let source = match source_tree {
            Some(t) => self.flat_from_tree(t)?,
            None => index.clone(),
        };
        let conflicts = IndexConflicts::of(&index_file);
        let selected = select_to_restore(spec, &index_file, &index, &source, &conflicts, false)?;
        let snapshot = self.worktree_state()?;
        // Changes to a file that is marked as not being in the worktree are left alone.
        let edited = |p: &BString| snapshot.marked.get(p).is_some_and(|m| m.marks.skip_worktree);
        if let Some(arg) = spec.args.iter().filter(|arg| !arg.path.is_empty()).find(|arg| {
            let mut paths = selected.iter().filter(|p| arg.matches(p.as_ref())).peekable();
            paths.peek().is_some() && paths.all(edited)
        }) {
            return Err(kept_by_mark(&arg.text));
        }
        let pick = |t: &FlatTree| -> FlatTree {
            let picked = selected.iter().filter(|p| !edited(p));
            picked.filter_map(|p| Some((p.clone(), *t.get(p)?))).collect()
        };
        let current = pick(&snapshot.flat);
        let target = pick(&source);
        let changes = flat::diff(&current, &target);
        self.keep_left_out(spec, changes.iter().filter(|c| c.new.is_some()).map(|c| &c.path), &FlatTree::new())?;
        self.discard_changes(&current, &target)?;
        let changed: Vec<BString> = changes.into_iter().map(|c| c.path).collect();
        let on_disk = |p: &BString| snapshot.flat.contains_key(p) && !current.contains_key(p);
        let attributes = attributes_after_restore(&index, on_disk, &target);
        let stats = self.apply_worktree(&current, &target, &attributes)?;
        // Refresh stat info for files that now match the index exactly.
        if source_tree.is_none() && !stats.is_empty() {
            self.put_index_entries(index_file, &target, &stats)?;
        }
        Ok(changed)
    }

    /// `git restore --staged --worktree [--source=<tree>] <paths>` — make the index and the worktree match HEAD
    /// (or a tree). Files in the index that the source doesn't have are deleted; those that aren't in the index
    /// stay, except where the source has a file. Returns the paths that were changed in either place.
    ///
    /// Each argument must select something, or nothing is changed. This also refuses if it would lose anything
    /// that can't be saved.
    pub fn restore_index_and_worktree(&self, spec: &Pathspec, source_tree: Option<ObjectId>) -> Result<Vec<BString>> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let source = match source_tree {
            Some(t) => self.flat_from_tree(t)?,
            None => self.flat_head()?,
        };
        let mut conflicts = IndexConflicts::of(&index_file);
        let selected = select_to_restore(spec, &index_file, &index, &source, &conflicts, true)?;

        let snapshot = self.worktree_state()?;
        let pick =
            |t: &FlatTree| -> FlatTree { selected.iter().filter_map(|p| Some((p.clone(), *t.get(p)?))).collect() };
        let current = pick(&snapshot.flat);
        let target = pick(&source);
        let changes = flat::diff(&current, &target);
        self.keep_left_out(spec, target.keys(), &index)?;
        let writes: Vec<_> = changes.iter().map(|c| (c.path.clone(), c.new)).collect();
        let mut new_index = index.clone();
        for path in &selected {
            match target.get(path) {
                Some(entry) => new_index.insert(path.clone(), *entry),
                None => new_index.remove(path),
            };
        }
        flat::refuse_file_and_directory(&new_index, target.keys())?;
        self.before_overwriting(&writes, self.sparse()?.as_ref(), Loss::Refuse)?;

        let marks = self.marks_of(&index_file)?;
        let mut changed: BTreeSet<BString> = flat::diff(&index, &new_index).into_iter().map(|c| c.path).collect();
        changed.extend(
            marks.intents().map(|(p, _)| p).chain(conflicts.paths()).filter(|p| selected.contains(*p)).cloned(),
        );
        changed.extend(changes.into_iter().map(|c| c.path));
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let marks = marks.carried(&index, &new_index).without_intents(|p| selected.contains(p));
        for path in &selected {
            conflicts.remove(path);
        }
        let on_disk = |p: &BString| snapshot.flat.contains_key(p) && !current.contains_key(p);
        let attributes = attributes_after_restore(&new_index, on_disk, &target);
        let stats = self.apply_worktree(&current, &target, &attributes)?;
        self.write_index_with_marks(&new_index, &stats, &marks, &conflicts)?;
        Ok(changed.into_iter().collect())
    }

    /// Refuse if writing the files `written` into the worktree, and into `index`, would need the place of a file
    /// that `spec` leaves out. (Git deletes such a file.)
    pub fn keep_left_out<'a>(
        &self,
        spec: &Pathspec,
        written: impl Iterator<Item = &'a BString> + Clone,
        index: &FlatTree,
    ) -> Result<()> {
        if !spec.has_exclusions() {
            return Ok(());
        }
        let mut there: BTreeSet<BString> = index.keys().cloned().collect();
        let workdir = self.workdir()?;
        for path in written.clone() {
            let metadata = |p: &BString| -> Result<_> {
                Ok(workdir.join(crate::repo::fs_path(p.as_ref())?).symlink_metadata().ok())
            };
            for dir in ancestors(path) {
                if metadata(&dir)?.is_some_and(|md| !md.is_dir()) {
                    there.insert(dir);
                }
            }
            if metadata(path)?.is_some_and(|md| md.is_dir()) && !self.is_through_link(path.as_ref())? {
                let mut files = Vec::new();
                files_below(workdir, path, &mut files)?;
                there.extend(files);
            }
        }
        crate::index::refuse_to_replace_left_out(spec, written, &there)
    }

    /// `git checkout <tree> -- <paths>` — put the tree's version of files into the index and the worktree.
    /// Files that the tree doesn't have are left alone, unless they are in the way. Each argument must
    /// select something in the tree, or nothing is changed. Returns the paths that were changed.
    ///
    /// Without `force`, this refuses to overwrite files that the checkpoint doesn't have: ignored,
    /// excluded and very large ones. A directory with such files is never deleted for a file.
    pub fn checkout_paths(&self, spec: &Pathspec, source_tree: ObjectId, force: bool) -> Result<Vec<BString>> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let marks = IndexMarks::of(&index_file);
        let source = self.flat_from_tree(source_tree)?;
        // Like in Git, a file that is marked as not being in the worktree stays so while the index has
        // this version of it already.
        let left_alone = |p: &BString, e: &FlatEntry| index.get(p) == Some(e) && marks.get(p).skip_worktree;
        let mut target = FlatTree::new();
        for arg in &spec.args {
            let mut left_out = false;
            let mut matched = false;
            // (Unlike elsewhere, it is a mistake in Git to name what is left out.)
            for (path, entry) in source.iter().filter(|(p, _)| arg.matches(p.as_ref()) && spec.matches(p.as_ref())) {
                if left_alone(path, entry) {
                    left_out = true;
                } else {
                    matched = true;
                    target.insert(path.clone(), *entry);
                }
            }
            if !matched && left_out {
                return Err(kept_by_mark(&arg.text));
            } else if !matched {
                bail!("pathspec '{}' did not match any file in that commit, so nothing was changed", arg.text);
            }
        }

        let snapshot = self.worktree_state()?;
        let writes: Vec<(BString, Option<FlatEntry>)> = target
            .iter()
            .filter(|(p, e)| index.get(*p) != Some(*e) || snapshot.flat.get(*p) != Some(*e))
            .map(|(p, e)| (p.clone(), Some(*e)))
            .collect();
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        self.keep_left_out(spec, writes.iter().map(|(p, _)| p), &index)?;
        let in_the_way = self.make_way_for(&writes, &snapshot, force)?;
        self.delete_from_worktree(&in_the_way)?;
        for (path, _) in writes.iter().filter(|(_, e)| e.is_some_and(|e| e.kind != EntryKind::Commit)) {
            remove_empty_directories(&self.workdir()?.join(crate::repo::fs_path(path.as_ref())?));
        }

        let attributes = attributes_after_restore(&index, |p| snapshot.flat.contains_key(p), &target);
        // What is named is also written where the sparse checkout has nothing, and is then not marked.
        let stats = self.write_worktree_with(&writes, AttributeSource::Target(&attributes), None)?;
        self.put_index_entries(index_file, &target, &stats)?;
        Ok(writes.into_iter().map(|(p, _)| p).collect())
    }

    /// The files to delete because they are in a directory where `writes` has a file. Fails if writing
    /// would lose anything that the checkpoint doesn't have.
    fn make_way_for(
        &self,
        writes: &[(BString, Option<FlatEntry>)],
        snapshot: &WorktreeState,
        force: bool,
    ) -> Result<Vec<BString>> {
        let workdir = self.workdir()?;
        let ignore_case = self.git.filesystem_options()?.ignore_case;
        let metadata = |path: &BString| -> Result<Option<std::fs::Metadata>> {
            Ok(workdir.join(crate::repo::fs_path(path.as_ref())?).symlink_metadata().ok())
        };
        let mut in_the_way = Vec::new();
        for (path, entry) in writes {
            let is_dir = metadata(path)?.is_some_and(|md| md.is_dir()) && !self.is_through_link(path.as_ref())?;
            if !is_dir || entry.is_some_and(|e| e.kind == EntryKind::Commit) {
                continue;
            }
            let mut files = Vec::new();
            files_below(workdir, path, &mut files)?;
            let deletions: Vec<_> = files.iter().map(|f| (f.clone(), None)).collect();
            let known = |f: &BString| {
                snapshot.flat.contains_key(f)
                    || (ignore_case && snapshot.flat.keys().any(|p| p.eq_ignore_ascii_case(f)))
            };
            let unsaved = self.not_in_checkpoint(&deletions)?;
            if let Some(file) = files.iter().find(|f| !known(f) || unsaved.contains(f)) {
                bail!(
                    "cannot replace the directory '{path}' by a file: '{file}' in it is ignored, excluded from \
                     checkpoints, too large for one, or in another repository\n  hint: move it away first"
                );
            }
            in_the_way.extend(files);
        }
        let changes: Vec<_> = in_the_way.iter().map(|p| (p.clone(), None)).chain(writes.iter().cloned()).collect();
        if !force {
            let unsaved = self.not_in_checkpoint(&changes)?;
            if !unsaved.is_empty() {
                let lost = self.would_lose(&unsaved)?;
                bail!(
                    "these files would be overwritten, and the checkpoint before this command doesn't have them, because \
                     they are ignored, excluded or very large:{}\n  hint: move them away, or pass --force to \
                     overwrite them{}",
                    list(&unsaved),
                    if lost.is_empty() {
                        ", which saves them first".to_owned()
                    } else {
                        format!(". `veyra undo` couldn't restore these, because {WHY_NOT}:{}", list(&lost))
                    }
                );
            }
        }
        self.before_overwriting(&changes, None, Loss::Allow)?;
        Ok(in_the_way)
    }

    /// `git restore --staged [--source=<tree>] <paths>` — make index entries match HEAD (or a tree).
    /// With `reset`, it is `git reset [<tree>] -- <paths>`, which keeps skip-worktree marks, forgets files in
    /// conflict that the tree doesn't have, and puts a file in the place of what is staged where it needs a directory,
    /// or the other way round.
    ///
    /// Unlike `reset`, `restore` refuses if an argument selects nothing.
    pub fn restore_staged(&self, spec: &Pathspec, source_tree: Option<ObjectId>, reset: bool) -> Result<Vec<BString>> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let source = match source_tree {
            Some(t) => self.flat_from_tree(t)?,
            None => self.flat_head()?,
        };
        let mut conflicts = IndexConflicts::of(&index_file);
        let selected = match reset {
            true => None,
            false => Some(select_to_restore(spec, &index_file, &index, &source, &conflicts, true)?),
        };
        let is_selected = |p: &BString| match &selected {
            Some(selected) => selected.contains(p),
            None => spec.matches(p.as_ref()),
        };
        if spec.has_exclusions() {
            let there: BTreeSet<BString> = index.keys().chain(conflicts.paths()).cloned().collect();
            crate::index::refuse_to_replace_left_out(spec, source.keys().filter(|p| is_selected(p)), &there)?;
        }
        let mut new_index = index.clone();
        let mut changed = Vec::new();
        for change in flat::diff(&index, &source) {
            if !is_selected(&change.path) {
                continue;
            }
            match change.new {
                Some(e) => new_index.insert(change.path.clone(), e),
                None => new_index.remove(&change.path),
            };
            changed.push(change.path);
        }
        if reset {
            let new_files: BTreeSet<&BString> = changed.iter().filter(|p| new_index.contains_key(*p)).collect();
            let new_dirs: BTreeSet<BString> = new_files.iter().flat_map(|p| ancestors(p)).collect();
            let in_the_way = |p: &&BString| new_dirs.contains(*p) || ancestors(p).any(|dir| new_files.contains(&dir));
            let replaced: Vec<BString> = new_index.keys().filter(in_the_way).cloned().collect();
            for path in replaced {
                new_index.remove(&path);
                changed.push(path);
            }
        }
        // A file in conflict gets the source's version. If the source doesn't have it, `reset` forgets the file.
        // (`restore` refused.)
        let resolved: Vec<BString> = conflicts.paths().filter(|p| is_selected(p)).cloned().collect();
        for path in resolved {
            conflicts.remove(&path);
            if !new_index.contains_key(&path) {
                changed.push(path);
            }
        }
        let marks = self.marks_of(&index_file)?;
        let marks = if reset { marks.carried_in_move(&index, &new_index) } else { marks.carried(&index, &new_index) };
        // An intent to add is something staged that the source doesn't have.
        let forgotten: BTreeSet<BString> = marks.intents().map(|(p, _)| p.clone()).filter(|p| is_selected(p)).collect();
        changed.extend(forgotten.iter().filter(|p| !new_index.contains_key(*p)).cloned());
        if !changed.is_empty() {
            flat::refuse_file_and_directory(&new_index, changed.iter().filter(|p| new_index.contains_key(*p)))?;
            let marks = marks.without_intents(|p| forgotten.contains(p));
            self.write_index_with_marks(&new_index, &BTreeMap::new(), &marks, &conflicts)?;
        }
        Ok(changed)
    }
}

/// The paths that `restore` with these arguments is about: those in the index, its conflicts or `source` that `spec`
/// selects. Fails if an argument selects none, naming all such arguments.
///
/// As in Git, a file that is marked as not being in the worktree is none of them while the index has the source's
/// version of it already, or the source doesn't have it. With `staged`, the index is restored, so a file in conflict
/// gets the source's version; if there is none, this fails.
fn select_to_restore(
    spec: &Pathspec,
    index_file: &gix::index::State,
    index: &FlatTree,
    source: &FlatTree,
    conflicts: &IndexConflicts,
    staged: bool,
) -> Result<BTreeSet<BString>> {
    let marks = IndexMarks::of(index_file);
    let left_alone = |p: &BString| marks.get(p).skip_worktree && source.get(p).is_none_or(|e| index.get(p) == Some(e));
    // A file that is only going to be added is in the index without content. That isn't what its owner wants back.
    let intents = marks.intents().map(|(p, _)| p).filter(|_| staged);
    let tracked = index.keys().chain(source.keys()).chain(intents);
    // Naming a file and leaving it out is no mistake.
    let mut selected: BTreeSet<&BString> = tracked.filter(|p| spec.selects(p.as_ref())).collect();
    selected.extend(conflicts.paths().filter(|p| spec.leaves_out(p.as_ref())));
    let mut found: BTreeSet<&BString> = selected.iter().copied().filter(|p| spec.matches(p.as_ref())).collect();
    let in_conflict_here = |p: &&BString| spec.matches(p.as_ref()) && (staged || !source.contains_key(*p));
    let unmerged: BTreeSet<&BString> = conflicts.paths().filter(in_conflict_here).collect();
    if staged {
        if let Some(path) = unmerged.iter().find(|p| !source.contains_key(**p)) {
            return Err(in_conflict(path));
        }
        found.extend(&unmerged);
    }
    let mut unmatched = Vec::new();
    // (`.` in the top directory is everything, even if that is nothing.)
    for arg in spec.args.iter().filter(|arg| !arg.path.is_empty()) {
        let mut paths = found.iter().filter(|p| arg.matches(p.as_ref())).peekable();
        if paths.peek().is_none() {
            if let Some(path) = unmerged.iter().find(|p| arg.matches(p.as_ref())) {
                return Err(in_conflict(path));
            }
            if !selected.iter().any(|p| spec.leaves_out(p.as_ref()) && arg.matches(p.as_ref())) {
                unmatched.push(format!("'{}'", arg.text));
            }
        } else if paths.all(|p| left_alone(p)) {
            return Err(kept_by_mark(&arg.text));
        }
    }
    if !unmatched.is_empty() {
        let word = if unmatched.len() == 1 { "pathspec" } else { "pathspecs" };
        bail!("{word} {} did not match any tracked file, so nothing was changed", unmatched.join(", "));
    }
    Ok(found.into_iter().filter(|p| !left_alone(p)).cloned().collect())
}

/// The command that failed with `err` has a `--force` for losing files.
fn can_be_forced(mut err: anyhow::Error) -> anyhow::Error {
    if let Some(unsaved) = err.downcast_mut::<Unsaved>() {
        unsaved.can_force = true;
    }
    err
}

fn kept_by_mark(arg: &str) -> anyhow::Error {
    anyhow!(
        "'{arg}' is marked skip-worktree (as files outside the sparse checkout are), so it is left alone\n  \
         hint: `git update-index --no-skip-worktree <file>` takes the mark off"
    )
}

/// The `.gitattributes` to write files from `target` with, for [`AttributeSource::Target`]. Unlike a
/// checkout of a whole tree, restoring files follows those on disk (as they are once it is done, so
/// including restored ones), then those in the index. `on_disk` tells which of these files stay on disk.
fn attributes_after_restore(index: &FlatTree, on_disk: impl Fn(&BString) -> bool, target: &FlatTree) -> FlatTree {
    let staged = index.iter().filter(|(p, _)| !on_disk(p));
    staged.chain(target).filter(|(p, _)| is_attributes_file(p.as_ref())).map(|(p, e)| (p.clone(), *e)).collect()
}

/// Add the files and links below the directory `dir` in `workdir` to `out`. Links are not followed.
pub(crate) fn files_below(workdir: &Path, dir: &BString, out: &mut Vec<BString>) -> Result<()> {
    let full = workdir.join(crate::repo::fs_path(dir.as_ref())?);
    for entry in std::fs::read_dir(&full).with_context(|| format!("could not read {}", full.display()))? {
        let entry = entry?;
        let mut path = dir.clone();
        path.push(b'/');
        path.extend_from_slice(&gix::path::os_string_into_bstring(entry.file_name())?);
        let md = entry.path().symlink_metadata()?;
        if md.is_dir() { files_below(workdir, &path, out)? } else { out.push(path) }
    }
    Ok(())
}

/// Delete `dir` if it is a directory (not a link to one) without files, also in its subdirectories.
pub(crate) fn remove_empty_directories(dir: &Path) {
    if dir.symlink_metadata().is_ok_and(|md| md.is_dir())
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            remove_empty_directories(&entry.path());
        }
        let _ = std::fs::remove_dir(dir);
    }
}

/// What becomes of a merge, cherry-pick or revert that stopped, when HEAD goes to another branch or commit. The next
/// commit must not conclude it there: it began at another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnStopped {
    /// HEAD stays. Also during a rebase or `git am`.
    Refuse,
    /// It is over, as with `git checkout`. What is staged stays staged, and a rebase goes on.
    End,
    /// It goes on, if HEAD stays at the same commit, as for a new branch. Otherwise like `Refuse`.
    GoOn,
}

/// Where `switch` goes.
#[derive(Debug, Clone)]
pub enum SwitchTarget {
    /// A full branch name, e.g. `refs/heads/main`. May be unborn.
    Branch(String),
    /// Detach HEAD at a commit.
    Detach(ObjectId),
}
