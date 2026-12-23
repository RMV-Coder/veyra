//! Moving the index and worktree between trees: switch, reset and restore.
//!
//! These all share one planner that carries over local changes on paths the move doesn't
//! touch, and refuses (rather than silently overwriting) when a path it must touch has
//! local changes. Higher layers snapshot the worktree before calling any of this, so even
//! `--force` remains recoverable.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use gix::ObjectId;
use gix::bstr::BString;

use crate::Repo;
use crate::flat::{self, FlatTree, ancestors};
use crate::marks::IndexMarks;
use crate::worktree::{AttributeSource, Pathspec, SnapshotOptions, is_attributes_file};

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
    pub fn checkout_tree(&self, target_tree: ObjectId, force: bool) -> Result<usize> {
        let head = self.flat_head()?;
        let index_file = self.load_index()?;
        let index = flat::flat_from_index_state(&index_file);
        let target = self.flat_from_tree(target_tree)?;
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
        let count = writes.len();
        let stats = self.write_worktree(&writes, AttributeSource::Target(&new_index))?;
        self.write_index_with_marks(&new_index, &stats, &marks.carried_in_move(&index, &new_index))?;
        Ok(count)
    }

    /// Switch to a branch (`refs/heads/<name>`) or detach at a commit.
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
        let from = self.head_label()?;
        let reflog = format!("checkout: moving from {from} to {}", crate::refs::shorten(&label));
        match target {
            SwitchTarget::Branch(full) => self.set_head_symbolic(&full, &reflog)?,
            SwitchTarget::Detach(id) => self.set_head_detached(id, &reflog)?,
        }
        Ok(())
    }

    /// `git reset [--soft|--mixed|--hard] <commit>`.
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
            let relevant: BTreeSet<&BString> = index.keys().chain(target.keys()).collect();
            let mut current: FlatTree =
                snapshot.flat.iter().filter(|(p, _)| relevant.contains(p)).map(|(p, e)| (p.clone(), *e)).collect();
            self.keep_marked_changes(&snapshot.marked, &index, &target, &mut current, true)?;
            let stats = self.apply_worktree(&current, &target, &target)?;
            self.write_index_with_marks(&target, &stats, &marks_after(&index)?)?;
        } else if mode == ResetMode::Mixed {
            self.write_index_with_marks(&target, &BTreeMap::new(), &marks_after(&self.flat_index()?)?)?;
        }
        let reflog = format!("reset: moving to {}", crate::short(&commit));
        self.update_head_target(commit, old, &reflog)?;
        Ok(())
    }

    /// `git restore [--source=<tree>] <paths>` — make worktree files match the index (or a tree).
    /// Returns the paths that were rewritten or deleted.
    pub fn restore_worktree(&self, spec: &Pathspec, source_tree: Option<ObjectId>) -> Result<Vec<BString>> {
        let index = self.flat_index()?;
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
                bail!(
                    "'{}' is marked skip-worktree, so your version of it is kept\n  \
                     hint: `git update-index --no-skip-worktree <file>` takes the mark off",
                    arg.text
                );
            }
            bail!("pathspec '{}' did not match any tracked file", arg.text);
        }
        let changed: Vec<BString> = flat::diff(&current, &target).into_iter().map(|c| c.path).collect();
        // Unlike a checkout, a restore follows the `.gitattributes` on disk (as they are once it
        // is done, so including restored ones), then those in the index.
        let mut attributes: FlatTree = index
            .iter()
            .filter(|(p, _)| {
                is_attributes_file(p.as_ref()) && (!snapshot.flat.contains_key(*p) || current.contains_key(*p))
            })
            .map(|(p, e)| (p.clone(), *e))
            .collect();
        attributes.extend(target.iter().filter(|(p, _)| is_attributes_file(p.as_ref())).map(|(p, e)| (p.clone(), *e)));
        let stats = self.apply_worktree(&current, &target, &attributes)?;
        // Refresh stat info for files that now match the index exactly.
        if source_tree.is_none() && !stats.is_empty() {
            self.write_index_from_flat(&index, &stats)?;
        }
        Ok(changed)
    }

    /// `git restore --staged [--source=<tree>] <paths>` — make index entries match HEAD (or a tree).
    /// With `reset`, it is `git reset [<tree>] -- <paths>`, which keeps skip-worktree marks.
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
        let marks = self.index_marks()?;
        let marks = if reset { marks.carried_in_move(&index, &new_index) } else { marks.carried(&index, &new_index) };
        // An intent to add is something staged that the source doesn't have.
        let forgotten: BTreeSet<BString> =
            marks.intents().map(|(p, _)| p.clone()).filter(|p| spec.matches(p.as_ref())).collect();
        changed.extend(forgotten.iter().filter(|p| !new_index.contains_key(*p)).cloned());
        if !changed.is_empty() {
            let marks = marks.without_intents(|p| forgotten.contains(p));
            self.write_index_with_marks(&new_index, &BTreeMap::new(), &marks)?;
        }
        Ok(changed)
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
