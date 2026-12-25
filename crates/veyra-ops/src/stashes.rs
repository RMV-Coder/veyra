//! What undo, redo and restore do with stashes: the entries of the list, and what `--autostash` had put aside.
//!
//! The changes in them are the user's work, and may be nowhere else. So where one of them goes, its changes have to be in
//! the files. Otherwise it stays in the list, or gets there.

use std::collections::BTreeSet;

use anyhow::Result;
use veyra_core::gix::bstr::BString;
use veyra_core::stash::{StashEntry, StashLog};
use veyra_core::{FlatEntry, FlatTree, ObjectId, Repo, flat};

use crate::apply::{files_above, look_closer};
use crate::log::Transaction;
use crate::view::{HeadView, View};

/// Files to write (or to delete).
pub(crate) type Writes = Vec<(BString, Option<FlatEntry>)>;

/// What happened to a stash entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StashChange {
    /// It is in the list again.
    Back,
    /// It isn't in the list any more.
    Removed,
    /// It would not be in the list any more, but its changes aren't in the files and don't fit there, so it stays.
    Kept,
    /// It is new, because the changes that `--autostash` had put aside aren't anywhere else.
    New,
}

/// What an apply does around the stashes.
pub(crate) struct Change<'v> {
    pub from: &'v View,
    pub to: &'v View,
    /// The commit that HEAD is going to be at.
    pub head: Option<ObjectId>,
    /// What is in progress now, and what is going to be.
    pub progress: [&'v FlatTree; 2],
    /// It undoes an operation.
    pub is_undo: bool,
}

/// The stash list, now and after an apply.
pub(crate) struct Stashes {
    now: StashLog,
    then: StashLog,
    /// Entries that stay although `then` was to be without them.
    kept: Vec<StashEntry>,
    /// Stashes that get an entry.
    new: Vec<ObjectId>,
}

impl Stashes {
    /// The list after `from → to`. If they don't both have it, it follows `refs/stash`, if that has `moved`. (Known to
    /// `add` an entry, or not.)
    pub fn new(
        repo: &Repo,
        from: &View,
        to: &View,
        current: &View,
        moved: Option<Option<ObjectId>>,
        add: bool,
    ) -> Result<Stashes> {
        let now = match current.stashes(repo)? {
            Some(now) => now,
            // (It couldn't be read. That only matters if it has to change.)
            None if from.same_stashes(to) && moved.is_none() => StashLog::default(),
            None => repo.stash_log()?,
        };
        let then = match (from.stashes(repo)?, to.stashes(repo)?, moved) {
            (Some(from), Some(to), _) => StashLog::three_way(&from, &to, &now),
            (_, _, Some(newest)) => repo.stash_log_up_to(&now, newest, add)?,
            _ => now.clone(),
        };
        Ok(Stashes { now, then, kept: Vec::new(), new: Vec::new() })
    }

    /// See to it that no changes get lost with the stashes that go. `files` has the current ones, and `writes` what is
    /// going to be written to them.
    pub fn keep_changes(
        &mut self,
        tx: &Transaction<'_, '_>,
        change: &Change<'_>,
        files: &mut FlatTree,
        writes: &mut Writes,
    ) -> Result<()> {
        let repo = tx.repo();
        let [now, then] = change.progress;
        let (noted_now, noted_then) = (repo.autostashes_in(now)?, repo.autostashes_in(then)?);
        // An external operation doesn't say what was in the files. But if it made these stashes, they do.
        let is_external = change.from.worktree.is_none() || change.to.worktree.is_none();

        let put_aside: Vec<ObjectId> =
            noted_now.difference(&noted_then).filter(|commit| !self.then.contains(**commit)).copied().collect();
        let mut going = self.now.without(&self.then);
        going.retain(|entry| is_external && change.is_undo && !noted_then.contains(&entry.commit));
        if !put_aside.is_empty() || !going.is_empty() {
            let head = change.head.map_or(Ok(FlatTree::new()), |commit| repo.flat_from_commit(commit))?;
            for commit in put_aside {
                match missing(tx, &head, commit, files, writes)? {
                    Some(missing) if missing.is_empty() => {}
                    Some(missing) if is_external => add(writes, missing),
                    _ => self.new.push(commit),
                }
            }
            for entry in going.into_iter().rev() {
                let is_from_here = is_from(repo, entry.commit, change.from) || is_from(repo, entry.commit, change.to);
                match is_from_here.then(|| missing(tx, &head, entry.commit, files, writes)).transpose()?.flatten() {
                    Some(missing) => add(writes, missing),
                    None => self.kept.insert(0, entry),
                }
            }
            self.then = StashLog::three_way(&self.now.after_dropping(&self.kept), &self.then, &self.now);
        }
        if is_external {
            for commit in noted_then.difference(&noted_now) {
                take_out(tx, *commit, change.to, files, writes)?;
            }
        }
        Ok(())
    }

    /// Is `refs/stash` going to point to something else?
    pub fn move_the_reference(&self) -> bool {
        !self.new.is_empty() || self.now.newest() != self.then.newest()
    }

    /// What happens to which entries, by their messages.
    pub fn describe(&self) -> Vec<(StashChange, String)> {
        let mut out: Vec<(StashChange, String)> =
            self.new.iter().map(|_| (StashChange::New, "autostash".into())).collect();
        for (what, entries) in [
            (StashChange::Back, self.then.without(&self.now)),
            (StashChange::Removed, self.now.without(&self.then)),
            (StashChange::Kept, self.kept.clone()),
        ] {
            out.extend(entries.into_iter().map(|entry| (what, entry.message)));
        }
        out
    }

    pub fn perform(&self, repo: &Repo) -> Result<()> {
        if self.now != self.then {
            // Entries that another program added just now stay.
            repo.edit_stash_log(|log| {
                *log = StashLog::three_way(&self.now, &self.then, log);
                Ok(())
            })?;
        }
        self.new.iter().try_for_each(|commit| repo.store_autostash(*commit))
    }
}

/// Was the stash `commit` made where HEAD was as in `view`? (Linked worktrees share the list.)
fn is_from(repo: &Repo, commit: ObjectId, view: &View) -> bool {
    let Ok(info) = repo.commit_info(commit) else { return false };
    let message = info.summary();
    let label = message.strip_prefix("WIP on ").or(message.strip_prefix("On ")).and_then(|rest| rest.split_once(": "));
    let branch = match &view.head {
        HeadView::Symbolic(name) => veyra_core::refs::shorten(name),
        HeadView::Detached(_) => "(no branch)",
    };
    label.is_some_and(|(label, _)| label == branch) && info.parents.first().copied() == view.head_commit()
}

/// What is missing in the files after `writes` for having the changes of the stash `commit`, if HEAD's files are `head`.
/// `None` if the changes don't fit there.
fn missing(
    tx: &Transaction<'_, '_>,
    head: &FlatTree,
    commit: ObjectId,
    files: &mut FlatTree,
    writes: &Writes,
) -> Result<Option<Writes>> {
    let repo = tx.repo();
    // (If it can't be read, it stays a stash.)
    let changed = repo.with_stash(head, commit).ok().flatten();
    let Some((mut changed, untracked)) = changed.zip(repo.stash_untracked(commit).ok()) else { return Ok(None) };
    changed.extend(untracked);
    look_closer(tx, head, &changed, &BTreeSet::new(), files)?;
    let change = flat::three_way(head, &changed, &after(files, writes), false);
    let missing: Writes = change.applied.into_iter().map(|c| (c.path, c.new)).collect();
    let fits = change.conflicts.is_empty() && files_above(repo, &missing)?.is_empty();
    Ok(fits.then_some(missing))
}

/// The stash `commit` is put aside again, so its changes don't belong in the files. If they are there, as in the stash,
/// what is staged in `to` takes their place. Otherwise all files stay as they are.
fn take_out(
    tx: &Transaction<'_, '_>,
    commit: ObjectId,
    to: &View,
    files: &mut FlatTree,
    writes: &mut Writes,
) -> Result<()> {
    let repo = tx.repo();
    let Some(base) = repo.commit_info(commit)?.parents.first().copied() else { return Ok(()) };
    let (base, stashed) = (repo.flat_from_commit(base)?, repo.flat_from_commit(commit)?);
    look_closer(tx, &base, &stashed, &BTreeSet::new(), files)?;
    let files = after(files, writes);
    let index = to.index_content(repo)?;
    let mut out = Vec::new();
    for change in flat::diff(&base, &stashed) {
        let (file, staged) = (files.get(&change.path), index.entries.get(&change.path));
        if index.conflicts.contains(&change.path) || (file != staged && file != change.new.as_ref()) {
            return Ok(());
        }
        if file != staged {
            out.push((change.path, staged.copied()));
        }
    }
    add(writes, out);
    Ok(())
}

/// `files` after `writes`.
fn after(files: &FlatTree, writes: &Writes) -> FlatTree {
    let mut out = files.clone();
    for (path, entry) in writes {
        match entry {
            Some(entry) => out.insert(path.clone(), *entry),
            None => out.remove(path),
        };
    }
    out
}

/// Write `more`, too. That is what counts where both have the same file.
fn add(writes: &mut Writes, more: Writes) {
    writes.retain(|(path, _)| !more.iter().any(|(other, _)| other == path));
    writes.extend(more);
    writes.sort_by(|a, b| a.0.cmp(&b.0));
}
