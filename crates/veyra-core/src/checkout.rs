//! Moving the index and worktree between trees: switch, reset and restore.
//!
//! These all share one planner that carries over local changes on paths the move doesn't
//! touch, and refuses (rather than silently overwriting) when a path it must touch has
//! local changes. Higher layers snapshot the worktree before calling any of this, so even
//! `--force` remains recoverable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::BString;
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::conflicts::{IndexConflicts, in_conflict};
use crate::flat::{self, FlatEntry, FlatTree, PathChange, ancestors};
use crate::marks::IndexMarks;
use crate::worktree::{AttributeSource, Pathspec, Snapshot, SnapshotOptions, is_attributes_file};

/// Why a path blocks a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    pub path: BString,
    pub reason: &'static str,
}

/// Raised when a checkout would overwrite local work.
#[derive(Debug)]
pub struct WouldOverwrite(pub Vec<Blocker>);

impl std::fmt::Display for WouldOverwrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "your local changes would be overwritten:")?;
        for b in self.0.iter().take(20) {
            writeln!(f, "    {}  ({})", b.path, b.reason)?;
        }
        if self.0.len() > 20 {
            writeln!(f, "    … and {} more", self.0.len() - 20)?;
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
        let head = self.flat_head()?;
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let target = self.flat_from_tree(target_tree)?;
        let conflicts = IndexConflicts::of(&index_file);
        if !conflicts.is_empty() && !force {
            if head == target {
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
        let moves = flat::diff(&head, &target);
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
                return Err(WouldOverwrite(blockers).into());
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
        let stats = self.write_worktree(&writes, AttributeSource::Target(&new_index))?;
        let marks = marks.carried_in_move(&index, &new_index);
        self.write_index_with_marks(&new_index, &stats, &marks, &IndexConflicts::default())?;
        Ok(count)
    }

    /// Switch to a branch (`refs/heads/<name>`) or detach at a commit. With `force`, that ends a merge,
    /// cherry-pick or revert that stopped, like `git checkout -f`.
    pub fn switch(&self, target: SwitchTarget, force: bool) -> Result<()> {
        let (commit, label) = match &target {
            SwitchTarget::Branch(full) => {
                let id = self.ref_target(full)?;
                (id, full.clone())
            }
            SwitchTarget::Detach(id) => (Some(*id), id.to_string()),
        };
        let tree = match commit {
            Some(c) => self.commit_tree_id(c)?,
            None => self.empty_tree_id(), // unborn branch
        };
        self.checkout_tree(tree, force)?;
        if force {
            self.clear_stopped_state()?;
        }
        let from = self.head_label()?;
        let reflog = format!("checkout: moving from {from} to {}", crate::refs::shorten(&label));
        match target {
            SwitchTarget::Branch(full) => self.set_head_symbolic(&full, &reflog)?,
            SwitchTarget::Detach(id) => self.set_head_detached(id, &reflog)?,
        }
        Ok(())
    }

    /// `git reset [--soft|--mixed|--hard] <commit>`. Except with `Soft`, that ends a merge, cherry-pick or
    /// revert that stopped: otherwise the next commit would conclude it, without its changes.
    pub fn reset(&self, commit: ObjectId, mode: ResetMode) -> Result<()> {
        let old = self.head_commit_id()?;
        let target_tree = self.commit_tree_id(commit)?;
        let target = self.flat_from_tree(target_tree)?;
        // Like in Git, the index has nothing but the target afterwards, so no intents to add.
        let marks_after = |index: &FlatTree| -> Result<IndexMarks> {
            Ok(self.index_marks()?.carried_in_move(index, &target).without_intents(|_| true))
        };
        if mode == ResetMode::Hard {
            let index = self.flat_index()?;
            let snapshot = self.snapshot(&SnapshotOptions::default())?;
            let conflicts = self.index_conflicts()?;
            let relevant: BTreeSet<&BString> = index.keys().chain(target.keys()).chain(conflicts.paths()).collect();
            let mut current: FlatTree =
                snapshot.flat.iter().filter(|(p, _)| relevant.contains(p)).map(|(p, e)| (p.clone(), *e)).collect();
            self.keep_marked_changes(&snapshot.marked, &index, &target, &mut current, true)?;
            let stats = self.apply_worktree(&current, &target, &target)?;
            self.write_index_with_marks(&target, &stats, &marks_after(&index)?, &IndexConflicts::default())?;
        } else if mode == ResetMode::Mixed {
            let marks = marks_after(&self.flat_index()?)?;
            self.write_index_with_marks(&target, &BTreeMap::new(), &marks, &IndexConflicts::default())?;
        }
        if mode != ResetMode::Soft {
            self.clear_stopped_state()?;
        }
        let reflog = format!("reset: moving to {}", crate::short(&commit));
        self.update_head_target(commit, old, &reflog)?;
        Ok(())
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
        let snapshot = self.snapshot(&SnapshotOptions::default())?;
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
        self.make_way_for_restored(&changes)?;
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
    /// that a snapshot with `options` doesn't have.
    pub fn restore_index_and_worktree(
        &self,
        spec: &Pathspec,
        source_tree: Option<ObjectId>,
        options: &SnapshotOptions,
    ) -> Result<Vec<BString>> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let source = match source_tree {
            Some(t) => self.flat_from_tree(t)?,
            None => self.flat_head()?,
        };
        let mut conflicts = IndexConflicts::of(&index_file);
        let selected = select_to_restore(spec, &index_file, &index, &source, &conflicts, true)?;

        // What excluded files contain is needed to tell if they were edited.
        let everything = SnapshotOptions { exclude: Vec::new(), ..options.clone() };
        let snapshot = self.snapshot(&everything)?;
        let pick =
            |t: &FlatTree| -> FlatTree { selected.iter().filter_map(|p| Some((p.clone(), *t.get(p)?))).collect() };
        let current = pick(&snapshot.flat);
        let target = pick(&source);
        let changes = flat::diff(&current, &target);
        self.refuse_unsaved(&selected, &changes, (&index, &source), &snapshot, options)?;
        self.keep_left_out(spec, target.keys(), &index)?;
        self.make_way_for_restored(&changes)?;

        let mut new_index = index.clone();
        for path in &selected {
            match target.get(path) {
                Some(entry) => new_index.insert(path.clone(), *entry),
                None => new_index.remove(path),
            };
        }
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

    /// Refuse if `changes`, which make what is `selected` like `source`, would overwrite or delete files in the
    /// worktree that a snapshot with `options` doesn't have: ignored, excluded and very large ones. `snapshot` is
    /// one that nothing is excluded from.
    fn refuse_unsaved(
        &self,
        selected: &BTreeSet<BString>,
        changes: &[PathChange],
        (index, source): (&FlatTree, &FlatTree),
        snapshot: &Snapshot,
        options: &SnapshotOptions,
    ) -> Result<()> {
        let workdir = self.workdir()?;
        let ignore_case = self.git.filesystem_options()?.ignore_case;
        let mut lost: BTreeSet<&BString> = BTreeSet::new();
        // (The snapshot has the staged version of a file that is too large, so that may not be in `changes`.)
        for path in snapshot.skipped.iter().filter(|p| selected.contains(*p)) {
            if !self.has_content(path, source.get(path))? {
                lost.insert(path);
            }
        }
        for path in changes.iter().map(|c| &c.path) {
            let there = workdir.join(crate::repo::fs_path(path.as_ref())?);
            if !there.symlink_metadata().is_ok_and(|md| !md.is_dir()) || self.is_through_link(path.as_ref())? {
                continue;
            }
            // The file there may be one with another spelling.
            let saved = snapshot
                .flat
                .get_key_value(path)
                .or_else(|| snapshot.flat.iter().filter(|_| ignore_case).find(|(p, _)| p.eq_ignore_ascii_case(path)));
            let is_saved = saved.is_some_and(|(p, e)| index.get(p) == Some(e) || !options.excludes(p.as_ref()));
            if !is_saved && !self.has_content(path, source.get(path))? {
                lost.insert(path);
            }
        }
        if lost.is_empty() {
            return Ok(());
        }
        let lost: Vec<String> = lost.iter().map(|p| p.to_string()).collect();
        bail!(
            "these files would be overwritten or deleted, and `veyra undo` couldn't bring them back, because \
             checkpoints don't have files that are ignored, excluded or very large:\n    {}\n  \
             hint: move them away first",
            lost.join("\n    ")
        );
    }

    /// Does the file `path` have the content of `entry`? Not if there is no entry.
    fn has_content(&self, path: &BString, entry: Option<&FlatEntry>) -> Result<bool> {
        let Some(entry) = entry else { return Ok(false) };
        let content = self.read_worktree_as_git(path.as_ref())?;
        let id = content.map(|c| gix::objs::compute_hash(self.object_hash(), gix::objs::Kind::Blob, &c));
        Ok(id.transpose()? == Some(entry.id))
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

    /// Refuse if one of `changes` writes a file where there is a directory with files that `changes` doesn't
    /// delete. Empty directories there are removed.
    fn make_way_for_restored(&self, changes: &[PathChange]) -> Result<()> {
        let workdir = self.workdir()?;
        let ignore_case = self.git.filesystem_options()?.ignore_case;
        let is_deleted = |file: &BString| {
            let mut deleted = changes.iter().filter(|c| c.new.is_none()).map(|c| &c.path);
            deleted.any(|p| p == file || (ignore_case && p.eq_ignore_ascii_case(file)))
        };
        let mut directories = Vec::new();
        for change in changes.iter().filter(|c| c.new.is_some_and(|e| e.kind != EntryKind::Commit)) {
            let path = &change.path;
            let there = workdir.join(crate::repo::fs_path(path.as_ref())?);
            if !there.symlink_metadata().is_ok_and(|md| md.is_dir()) || self.is_through_link(path.as_ref())? {
                continue;
            }
            let mut files = Vec::new();
            files_below(workdir, path, &mut files)?;
            if let Some(file) = files.iter().find(|f| !is_deleted(f)) {
                bail!("cannot replace the directory '{path}' by a file: '{file}' is in it\n  hint: move it away first");
            }
            directories.push(there);
        }
        directories.iter().for_each(|dir| remove_empty_directories(dir));
        Ok(())
    }

    /// `git checkout <tree> -- <paths>` — put the tree's version of files into the index and the worktree.
    /// Files that the tree doesn't have are left alone, unless they are in the way. Each argument must
    /// select something in the tree, or nothing is changed. Returns the paths that were changed.
    ///
    /// Without `force`, this refuses to overwrite files that a snapshot with `options` doesn't have:
    /// ignored ones and very large ones. A directory with such files is never deleted for a file.
    pub fn checkout_paths(
        &self,
        spec: &Pathspec,
        source_tree: ObjectId,
        options: &SnapshotOptions,
        force: bool,
    ) -> Result<Vec<BString>> {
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

        let options = SnapshotOptions { max_file_size: options.max_file_size, ..Default::default() };
        let snapshot = self.snapshot(&options)?;
        let writes: Vec<(BString, Option<FlatEntry>)> = target
            .iter()
            .filter(|(p, e)| {
                index.get(*p) != Some(*e) || snapshot.flat.get(*p) != Some(*e) || snapshot.skipped.contains(p)
            })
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
    /// would lose anything that `snapshot` doesn't have.
    fn make_way_for(
        &self,
        writes: &[(BString, Option<FlatEntry>)],
        snapshot: &Snapshot,
        force: bool,
    ) -> Result<Vec<BString>> {
        let workdir = self.workdir()?;
        let ignore_case = self.git.filesystem_options()?.ignore_case;
        let is_saved = |path: &BString| {
            let same = |p: &BString| p == path || (ignore_case && p.eq_ignore_ascii_case(path));
            !snapshot.skipped.iter().any(same)
                && (snapshot.flat.contains_key(path) || (ignore_case && snapshot.flat.keys().any(same)))
        };
        let metadata = |path: &BString| -> Result<Option<std::fs::Metadata>> {
            Ok(workdir.join(crate::repo::fs_path(path.as_ref())?).symlink_metadata().ok())
        };
        let mut in_the_way = Vec::new();
        let mut lost = BTreeSet::new();
        for (path, entry) in writes {
            let mut parents: Vec<BString> = ancestors(path).collect();
            parents.reverse();
            let mut blocked = false;
            for parent in parents {
                match metadata(&parent)? {
                    Some(md) if md.is_dir() => continue,
                    Some(md) => {
                        let full = workdir.join(crate::repo::fs_path(parent.as_ref())?);
                        if md.is_symlink() && !crate::repo::is_certainly_symlink(&full) {
                            bail!("cannot write below {}: a link or junction is in the way", full.display());
                        }
                        if !is_saved(&parent) {
                            lost.insert(parent);
                        }
                    }
                    None => {}
                }
                blocked = true; // There is nothing below.
                break;
            }
            if blocked {
                continue;
            }
            let Some(md) = metadata(path)? else { continue };
            if md.is_dir() {
                if entry.is_some_and(|e| e.kind == EntryKind::Commit) {
                    continue;
                }
                let mut files = Vec::new();
                files_below(workdir, path, &mut files)?;
                if let Some(file) = files.iter().find(|f| !is_saved(f)) {
                    bail!(
                        "cannot replace the directory '{path}' by a file: '{file}' in it is ignored, too large for a \
                         checkpoint, or in another repository\n  hint: move it away first"
                    );
                }
                in_the_way.extend(files);
            } else if !is_saved(path) && !self.has_content(path, entry.as_ref())? {
                lost.insert(path.clone());
            }
        }
        if !force && !lost.is_empty() {
            let lost: Vec<String> = lost.iter().map(|p| p.to_string()).collect();
            bail!(
                "these files would be overwritten, and `veyra undo` couldn't bring them back, because checkpoints \
                 don't have files that are ignored or very large:\n    {}\n  \
                 hint: move them away, or pass --force to overwrite them",
                lost.join("\n    ")
            );
        }
        Ok(in_the_way)
    }

    /// `git restore --staged [--source=<tree>] <paths>` — make index entries match HEAD (or a tree).
    /// With `reset`, it is `git reset [<tree>] -- <paths>`, which keeps skip-worktree marks and also forgets
    /// files in conflict that the tree doesn't have.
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
fn files_below(workdir: &Path, dir: &BString, out: &mut Vec<BString>) -> Result<()> {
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
fn remove_empty_directories(dir: &Path) {
    if dir.symlink_metadata().is_ok_and(|md| md.is_dir())
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            remove_empty_directories(&entry.path());
        }
        let _ = std::fs::remove_dir(dir);
    }
}

/// Where `switch` goes.
#[derive(Debug, Clone)]
pub enum SwitchTarget {
    /// A full branch name, e.g. `refs/heads/main`. May be unborn.
    Branch(String),
    /// Detach HEAD at a commit.
    Detach(ObjectId),
}
