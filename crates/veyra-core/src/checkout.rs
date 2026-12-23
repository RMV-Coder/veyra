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
use crate::flat::{self, FlatEntry, FlatTree, ancestors};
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
    /// Returns the paths that were rewritten or deleted.
    pub fn restore_worktree(&self, spec: &Pathspec, source_tree: Option<ObjectId>) -> Result<Vec<BString>> {
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let source = match source_tree {
            Some(t) => self.flat_from_tree(t)?,
            None => index.clone(),
        };
        let snapshot = self.snapshot(&SnapshotOptions::default())?;
        let tracked: BTreeSet<&BString> = index.keys().chain(source.keys()).collect();
        // Like in Git, files that are marked as not being in the worktree are left alone.
        let left_alone = |p: &BString| snapshot.marked.get(p).is_some_and(|m| m.marks.skip_worktree);
        let pick = |t: &FlatTree| -> FlatTree {
            t.iter()
                .filter(|(p, _)| tracked.contains(p) && spec.matches(p.as_ref()) && !left_alone(p))
                .map(|(p, e)| (p.clone(), *e))
                .collect()
        };
        let current = pick(&snapshot.flat);
        let target = pick(&source);
        if current.is_empty()
            && target.is_empty()
            && !spec.is_all()
            && let Some(arg) = spec.args.first()
        {
            if snapshot.marked.keys().any(|p| spec.matches(p.as_ref())) {
                return Err(kept_by_mark(&arg.text));
            }
            if let Some(path) = IndexConflicts::of(&index_file).paths().find(|p| spec.matches(p.as_ref())) {
                return Err(in_conflict(path));
            }
            bail!("pathspec '{}' did not match any tracked file", arg.text);
        }
        let changed: Vec<BString> = flat::diff(&current, &target).into_iter().map(|c| c.path).collect();
        let on_disk = |p: &BString| snapshot.flat.contains_key(p) && !current.contains_key(p);
        let attributes = attributes_after_restore(&index, on_disk, &target);
        let stats = self.apply_worktree(&current, &target, &attributes)?;
        // Refresh stat info for files that now match the index exactly.
        if source_tree.is_none() && !stats.is_empty() {
            self.put_index_entries(index_file, &target, &stats)?;
        }
        Ok(changed)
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
            for (path, entry) in source.iter().filter(|(p, _)| arg.matches(p.as_ref())) {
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
            } else if !is_saved(path) {
                let content = self.read_worktree_as_git(path.as_ref())?;
                let id = content.map(|c| gix::objs::compute_hash(self.object_hash(), gix::objs::Kind::Blob, &c));
                if id.transpose()? != entry.map(|e| e.id) {
                    lost.insert(path.clone());
                }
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
    pub fn restore_staged(&self, spec: &Pathspec, source_tree: Option<ObjectId>, reset: bool) -> Result<Vec<BString>> {
        let index = self.flat_index()?;
        let source = match source_tree {
            Some(t) => self.flat_from_tree(t)?,
            None => self.flat_head()?,
        };
        let mut new_index = index.clone();
        let mut changed = Vec::new();
        for change in flat::diff(&index, &source) {
            if !spec.matches(change.path.as_ref()) {
                continue;
            }
            match change.new {
                Some(e) => new_index.insert(change.path.clone(), e),
                None => new_index.remove(&change.path),
            };
            changed.push(change.path);
        }
        // A file in conflict gets the source's version. If the source doesn't have it, `reset` forgets the file,
        // and `restore` refuses, as in Git.
        let mut conflicts = self.index_conflicts()?;
        let resolved: Vec<BString> = conflicts.paths().filter(|p| spec.matches(p.as_ref())).cloned().collect();
        for path in resolved {
            conflicts.remove(&path);
            if !new_index.contains_key(&path) {
                if !reset {
                    return Err(in_conflict(&path));
                }
                changed.push(path);
            }
        }
        let marks = self.index_marks()?;
        let marks = if reset { marks.carried_in_move(&index, &new_index) } else { marks.carried(&index, &new_index) };
        // An intent to add is something staged that the source doesn't have.
        let forgotten: BTreeSet<BString> =
            marks.intents().map(|(p, _)| p.clone()).filter(|p| spec.matches(p.as_ref())).collect();
        changed.extend(forgotten.iter().filter(|p| !new_index.contains_key(*p)).cloned());
        if !changed.is_empty() {
            let marks = marks.without_intents(|p| forgotten.contains(p));
            self.write_index_with_marks(&new_index, &BTreeMap::new(), &marks, &conflicts)?;
        }
        Ok(changed)
    }
}

fn kept_by_mark(arg: &str) -> anyhow::Error {
    anyhow!(
        "'{arg}' is marked skip-worktree, so your version of it is kept\n  \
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
