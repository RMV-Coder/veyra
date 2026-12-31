//! Moving the repository between views: undo, redo, op restore and checkpoint restore.
//!
//! Everything is built on one primitive, [`veyra_core::flat::three_way`]: apply the
//! difference `from → to` to the *current* state, touching only keys where `from` and `to`
//! differ, and only where the current state still equals `from`. Anything changed again
//! since is a conflict and is left alone unless `force` is given. Because every apply runs
//! inside a transaction whose `before` view includes a fresh snapshot, forced applies can
//! themselves be undone.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use veyra_core::conflicts::IndexContent;
use veyra_core::gix::bstr::BString;
use veyra_core::gix::objs::tree::EntryKind;
use veyra_core::saving::{Loss, Spellings, WHY_NOT, list};
use veyra_core::sparse::Sparse;
use veyra_core::stash::STASH_REF;
use veyra_core::worktree::{AttributeSource, PathArg, Pathspec, is_attributes_file};
use veyra_core::{ByteSlice, FlatEntry, FlatTree, ObjectId, Repo, conflicts, flat, progress};

use crate::linked::{LinkedWorktree, Steps};
use crate::log::{OpLog, Operation, Transaction};
use crate::stashes::{Change, StashChange, Stashes, Writes};
use crate::view::{HeadView, View, parse_id};

/// What an apply changed (or refused to change).
#[derive(Debug, Default, Clone)]
pub struct ApplyReport {
    pub refs_changed: Vec<String>,
    pub head_changed: bool,
    pub index_paths: usize,
    pub worktree_paths: Vec<String>,
    /// Files that `to` lacks, but which may have been there, so they weren't deleted.
    pub kept: Vec<String>,
    /// What is in progress changed.
    pub in_progress: Option<ProgressChange>,
    /// The message that is prepared for the next commit changed.
    pub message_changed: bool,
    /// Stash entries, by their messages.
    pub stashes: Vec<(StashChange, String)>,
    /// The linked worktrees that were removed or are back.
    pub worktrees: Vec<String>,
    pub conflicts: Vec<String>,
    /// Files whose content from then wasn't saved: excluded or too large ones.
    pub not_restored: Vec<String>,
}

/// How what is in progress changed, by names such as `rebase`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressChange {
    pub ended: Vec<&'static str>,
    pub now: Vec<&'static str>,
    /// Those of `now` that weren't in progress just before.
    pub began: Vec<&'static str>,
}

impl ProgressChange {
    fn between(before: &FlatTree, after: &FlatTree) -> Option<ProgressChange> {
        if progress::essential(before) == progress::essential(after) {
            return None;
        }
        let (old, now) = (progress::names(before), progress::names(after));
        let not_in = |a: &[&'static str], b: &[&'static str]| a.iter().filter(|n| !b.contains(n)).copied().collect();
        Some(ProgressChange { ended: not_in(&old, &now), began: not_in(&now, &old), now })
    }
}

impl ApplyReport {
    pub fn is_empty(&self) -> bool {
        self.refs_changed.is_empty()
            && !self.head_changed
            && self.index_paths == 0
            && self.worktree_paths.is_empty()
            && self.in_progress.is_none()
            && !self.message_changed
            && self.stashes.iter().all(|(change, _)| *change == StashChange::Kept)
            && self.worktrees.is_empty()
    }
}

/// Error returned when an apply would clobber changes made after the target operation.
#[derive(Debug)]
pub struct ApplyConflict {
    pub conflicts: Vec<String>,
    /// The files among them that can't be saved.
    pub lost: Vec<BString>,
}

impl std::fmt::Display for ApplyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "these changed again after that operation, so Veyra left everything untouched:")?;
        for c in self.conflicts.iter().take(20) {
            writeln!(f, "    {c}")?;
        }
        if self.conflicts.len() > 20 {
            writeln!(f, "    … and {} more", self.conflicts.len() - 20)?;
        }
        if !self.lost.is_empty() {
            return write!(
                f,
                "  hint: pass --force to apply anyway. What is in these files then can't be brought back, because \
                 {WHY_NOT}:{}",
                list(&self.lost)
            );
        }
        write!(
            f,
            "  hint: pass --force to apply anyway (the current state is checkpointed first, so this is undoable too)"
        )
    }
}

impl std::error::Error for ApplyConflict {}

fn flat_of(repo: &Repo, tree_hex: &str) -> Result<FlatTree> {
    repo.flat_from_tree(parse_id(tree_hex)?)
}

/// The `.gitattributes` that were in effect when a snapshot was taken: those in the snapshot, and
/// the index's where the snapshot has none (the order in which they were read then). Snapshots
/// hold files in their Git form, so writing them out with these same rules is what brings back
/// the line endings the user had. A `.gitattributes` that is in the worktree now (`current`) but
/// wasn't then must not take part, so it is masked by an empty one.
pub(crate) fn attributes_then(
    repo: &Repo,
    snapshot: &FlatTree,
    index: &FlatTree,
    current: &FlatTree,
) -> Result<FlatTree> {
    let mut out = FlatTree::new();
    for (path, entry) in snapshot.iter().chain(index) {
        if is_attributes_file(path.as_ref()) {
            out.entry(path.clone()).or_insert(*entry);
        }
    }
    for path in current.keys() {
        if is_attributes_file(path.as_ref()) && !out.contains_key(path) {
            out.insert(path.clone(), FlatEntry::new(EntryKind::Blob, repo.write_blob(b"")?));
        }
    }
    Ok(out)
}

/// What is in progress after `from → to` is applied to `current`, see [`progress::three_way`].
fn progress_after(repo: &Repo, from: &View, to: &View, current: &View, force: bool) -> Result<Option<FlatTree>> {
    let now = current.progress(repo)?.unwrap_or_default();
    if let (Some(from), Some(to)) = (from.progress(repo)?, to.progress(repo)?) {
        return Ok(progress::three_way(&from, &to, &now, force));
    }
    // Earlier versions only recorded some of it, so the rest stays as it is.
    if from.same_stopped_state(to) {
        return Ok(Some(now));
    }
    let mut out = now;
    for file in ["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG", "MERGE_RR", "CHERRY_PICK_HEAD", "REVERT_HEAD"] {
        out.remove(&BString::from(file));
    }
    let mut add = |file: &str, content: &str| -> Result<()> {
        out.insert(file.into(), FlatEntry::new(EntryKind::Blob, repo.write_blob(content.as_bytes())?));
        Ok(())
    };
    if let Some(hex) = &to.merge_head {
        add("MERGE_HEAD", &format!("{hex}\n"))?;
    }
    if let Some((kind, commit)) = to.pick()? {
        add(kind.state_file(), &format!("{commit}\n"))?;
    }
    if let Some(message) = &to.merge_message {
        add("MERGE_MSG", message)?;
    }
    Ok(Some(out))
}

/// How to move between views.
#[derive(Clone, Copy)]
struct How<'v> {
    force: bool,
    dry_run: bool,
    /// What to do about files that can't be saved.
    loss: Loss,
    /// `from` is the state after an operation, and `to` the one before it.
    is_undo: bool,
    /// This is known to put an entry on top of the stash list. (Older records don't tell from the list.)
    adds_stash: bool,
    /// `from` is the current state.
    from_now: bool,
    /// When `to` was recorded, in seconds.
    time: i64,
    /// The views of an external operation don't say what was in the working tree. This one does, if there is one.
    nearest: Option<Nearest<'v>>,
}

/// The view next to an external operation that has a snapshot.
#[derive(Clone, Copy)]
struct Nearest<'v> {
    view: &'v View,
    /// It is from before the operation. The user may have made files since, so it doesn't show all that was there when
    /// Git was called. (The one after it is from the moment when it was recorded.)
    is_before: bool,
}

/// Snapshots lack ignored, excluded and very large files. Where `from` and `to` differ, and for the `others`, put what
/// is really there into `current`.
pub(crate) fn look_closer(
    tx: &Transaction<'_, '_>,
    from: &FlatTree,
    to: &FlatTree,
    others: &BTreeSet<BString>,
    current: &mut FlatTree,
) -> Result<()> {
    let repo = tx.repo();
    let paths: Vec<BString> = {
        let names = Spellings::of(repo, current)?;
        let changed = from.iter().filter(|(p, e)| to.get(*p) != Some(e)).map(|(p, _)| p);
        let paths: BTreeSet<&BString> =
            changed.chain(to.keys().filter(|p| !from.contains_key(*p))).chain(others).collect();
        let is_unknown = |p: &&BString| tx.before.unsaved.contains(*p) || names.find(p).is_none();
        paths.into_iter().filter(is_unknown).cloned().collect()
    };
    let there = repo.entries_on_disk(paths.iter(), false)?;
    for path in paths {
        match there.get(&path) {
            Some(entry) => current.insert(path, *entry),
            None => current.remove(&path),
        };
    }
    Ok(())
}

/// Take the files that may have been there at the time of `then` out of those that are to be deleted, and return them. Then
/// they were ignored, for example, or just not staged. Without knowing what was there, that is all of them.
fn keep_what_was_there(
    repo: &Repo,
    then: Option<&View>,
    writes: &mut Vec<(BString, Option<FlatEntry>)>,
) -> Result<Vec<BString>> {
    if writes.iter().all(|(_, entry)| entry.is_some()) {
        return Ok(Vec::new());
    }
    let ignored = then.map(|then| then.ignored_names(repo)).transpose()?.flatten();
    let files = then.and_then(|then| then.worktree.as_deref()).map(|tree| flat_of(repo, tree)).transpose()?;
    let not_saved = then.map(View::not_in_snapshot).unwrap_or_default();
    let is_same_in_any_case = repo.git().filesystem_options()?.ignore_case;
    let plain = |path: &BString| -> BString {
        if is_same_in_any_case { path.to_str_lossy().to_lowercase().into() } else { path.clone() }
    };
    let there: Option<BTreeSet<BString>> =
        files.zip(ignored).map(|(files, ignored)| files.keys().chain(&not_saved).chain(&ignored).map(plain).collect());
    let was_there = |path: &BString| {
        let Some(there) = &there else { return true };
        let path = plain(path);
        let in_directory = flat::ancestors(&path).any(|mut dir| {
            dir.push(b'/');
            there.contains(&dir)
        });
        in_directory || there.contains(&path)
    };
    let kept = writes.extract_if(.., |(path, entry)| entry.is_none() && was_there(path));
    Ok(kept.map(|(path, _)| path).collect())
}

/// The files that Git checked out if HEAD moved from `old` to `new`: those of the commit, unless that was only made since.
/// Then they are the user's.
fn checked_out_files(repo: &Repo, new: &View, old: &View) -> Result<FlatTree> {
    let Some(commit) = new.head_commit() else { return Ok(FlatTree::new()) };
    let tips: BTreeSet<ObjectId> =
        old.refs.values().filter_map(|hex| parse_id(hex).ok()).chain(old.head_commit()).collect();
    let is_known = tips.contains(&commit)
        || tips
            .iter()
            .any(|tip| repo.peel_to_commit(*tip).is_ok_and(|tip| repo.is_ancestor(commit, tip).unwrap_or(false)));
    if is_known { repo.flat_from_tree(repo.commit_tree_id(commit)?) } else { Ok(FlatTree::new()) }
}

/// The files in `writes` that can't be written because there is a file where a directory has to be, with that file.
pub(crate) fn files_above(repo: &Repo, writes: &[(BString, Option<FlatEntry>)]) -> Result<BTreeMap<BString, BString>> {
    let workdir = repo.workdir()?;
    let deleted: BTreeSet<Vec<u8>> =
        writes.iter().filter(|(_, e)| e.is_none()).map(|(p, _)| p.to_ascii_lowercase()).collect();
    let mut is_file: BTreeMap<BString, bool> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for (path, _) in writes.iter().filter(|(_, e)| e.is_some()) {
        for above in flat::ancestors(path) {
            let blocks = match is_file.get(&above) {
                Some(known) => *known,
                None => {
                    let file = workdir.join(veyra_core::gix::path::from_bstr(&above)?);
                    let there = file.symlink_metadata().is_ok_and(|md| !md.is_dir());
                    let blocks = there && !deleted.contains(&above.to_ascii_lowercase());
                    *is_file.entry(above.clone()).or_insert(blocks)
                }
            };
            if blocks {
                out.insert(path.clone(), above);
            }
        }
    }
    Ok(out)
}

/// Apply `from → to` onto the current state captured in `tx.before`.
fn apply_views(repo: &Repo, from: &View, to: &View, tx: &Transaction<'_, '_>, how: How<'_>) -> Result<ApplyReport> {
    let How { force, dry_run, loss, is_undo, adds_stash, from_now, time, nearest } = how;
    let current = &tx.before.view;
    let mut report = ApplyReport::default();

    // --- refs -------------------------------------------------------------------------
    let mut ref_edits: Vec<(String, Option<ObjectId>)> = Vec::new();
    let names: BTreeSet<&String> = from.refs.keys().chain(to.refs.keys()).collect();
    // `refs/stash` only goes with the list of stash entries, which is its reflog.
    let has_stashes = from.stash_log.is_some() && to.stash_log.is_some();
    for name in names {
        let (f, t, c) = (from.refs.get(name), to.refs.get(name), current.refs.get(name));
        if f == t || c == t || (name == STASH_REF && has_stashes) {
            continue;
        }
        if c != f && !force {
            report.conflicts.push(format!(
                "ref {} (now {})",
                veyra_core::refs::shorten(name),
                c.map(|h| &h[..7]).unwrap_or("deleted")
            ));
            continue;
        }
        ref_edits.push((name.clone(), t.map(|h| parse_id(h)).transpose()?));
    }
    // Those that stand for others: `None` deletes them.
    let mut symbolic_edits: Vec<(String, Option<String>)> = Vec::new();
    if let [Some(from), Some(to), Some(current)] = [from, to, current].map(|view| view.symbolic_refs.as_ref()) {
        for name in from.keys().chain(to.keys()).collect::<BTreeSet<_>>() {
            let (f, t, c) = (from.get(name), to.get(name), current.get(name));
            if f == t || c == t {
                continue;
            }
            if c != f && !force {
                let now = c.map_or("deleted", |target| veyra_core::refs::shorten(target));
                report.conflicts.push(format!("ref {} (now {now})", veyra_core::refs::shorten(name)));
                continue;
            }
            symbolic_edits.push((name.clone(), t.cloned()));
        }
    }
    let stash_moved = ref_edits.extract_if(.., |(name, _)| name == STASH_REF).map(|(_, id)| id).next();
    let mut stashes = Stashes::new(repo, from, to, current, stash_moved, adds_stash)?;

    // --- HEAD -------------------------------------------------------------------------
    let set_head = from.head != to.head && current.head != to.head;
    if set_head {
        if current.head != from.head && !force {
            report.conflicts.push(format!("HEAD (now at {})", current.head_label()));
        } else {
            report.head_changed = true;
        }
    }

    // --- index ------------------------------------------------------------------------
    let (content_from, content_to) = (from.index_content(repo)?, to.index_content(repo)?);
    let content_cur = current.index_content(repo)?;
    let index_change = conflicts::three_way(&content_from, &content_to, &content_cur, force);
    let (index_from, index_to) = (&content_from.entries, &content_to.entries);
    for p in &index_change.blocked {
        report.conflicts.push(format!("staged {p}"));
    }
    report.index_paths = index_change.applied.len();
    let current_marks = current.index_marks(repo)?.unwrap_or_default();
    let mut marks = current_marks.clone();
    if let (Some(marks_from), Some(marks_to)) = (from.index_marks(repo)?, to.index_marks(repo)?) {
        // An `external` operation (one without snapshots) covers everything since the operation before
        // it. Marks that the user set then on files that stayed the same are not what to undo, unless there
        // is nothing else (which is only recorded while files are in conflict).
        let everywhere = from.worktree.is_some() || from.same_except_marks(to, repo);
        let covered = |p: &BString| everywhere || !index_from.contains_key(p) || index_from.get(p) != index_to.get(p);
        marks.apply(&marks_from, &marks_to, force, covered);
        if marks != current_marks && index_change.applied.is_empty() {
            report.index_paths = 1;
        }
    }
    // The saved index has the marks from then. If others are due, it has to be made anew.
    let has_these_marks = to.index_marks(repo)?.is_none_or(|then| then == marks);
    let raw_index = to.index_blob.clone().filter(|_| content_cur == content_from && has_these_marks);

    // --- worktree ---------------------------------------------------------------------
    let mut current_wt = tx.before.worktree_flat.as_deref().cloned().unwrap_or_default();
    let mut in_conflict: Vec<BString> = Vec::new();
    let mut worktree_writes = Writes::new();
    let mut kept: Vec<BString> = Vec::new();
    let worktree_to = to.worktree.as_deref().map(|t| flat_of(repo, t)).transpose()?;
    match (&from.worktree, &worktree_to) {
        (Some(f), Some(t)) => {
            let (mut f, mut t) = (flat_of(repo, f)?, t.clone());
            let not_saved =
                if from_now { to.not_in_snapshot() } else { to.lost.iter().map(|p| p.as_str().into()).collect() };
            look_closer(tx, &f, &t, &not_saved, &mut current_wt)?;
            if from_now {
                f = current_wt.clone();
            }
            for path in &not_saved {
                // At best there is the version that was staged. It only takes the place of another such version.
                let is_staged = current_wt.contains_key(path) && current_wt.get(path) == content_cur.entries.get(path);
                if !t.contains_key(path) || (from_now && !is_staged) {
                    f.remove(path);
                    t.remove(path);
                }
                report.not_restored.push(path.to_string());
            }
            let change = flat::three_way(&f, &t, &current_wt, force);
            in_conflict.extend(change.conflicts.iter().cloned());
            worktree_writes = change.applied.into_iter().map(|c| (c.path, c.new)).collect();
            let unsaved = to.not_in_snapshot();
            // The views of an operation agree about the files that it only made visible, or staged (see `complete`). But if
            // `from` is the current state, a file that `to` lacks may have been there all the same. Before Veyra 1.3.35,
            // they didn't agree.
            if from_now {
                kept = keep_what_was_there(repo, Some(to), &mut worktree_writes)?;
            } else if to.ignored.is_none() {
                let is_staged =
                    |index: &IndexContent, p: &BString| index.entries.contains_key(p) || index.conflicts.contains(p);
                // The snapshot has all that was staged then, so what it lacks wasn't there. What the command put into the
                // index, it also wrote. But that may have been in the place of an ignored file.
                let deleted = worktree_writes.iter().filter(|(_, entry)| entry.is_none()).map(|(p, _)| p);
                let new = deleted.filter(|p| is_staged(&content_from, p) && !is_staged(&content_to, p));
                let maybe_ignored = repo.maybe_ignored_at(time, &t, new.cloned().collect())?;
                let is_proven = |p: &BString| {
                    let is_new = is_staged(&content_from, p) && !maybe_ignored.contains(p);
                    (is_staged(&content_to, p) || is_new) && !unsaved.contains(p)
                };
                let unproven = worktree_writes.extract_if(.., |(p, entry)| entry.is_none() && !is_proven(p));
                kept = unproven.map(|(path, _)| path).collect();
            }
            let above = files_above(repo, &worktree_writes)?;
            in_conflict.extend(above.into_values().filter(|file| !force || kept.contains(file)));
            // These have other content now than they had then: what was staged.
            let staged = worktree_writes.iter().filter(|(p, _)| !from_now && unsaved.contains(p));
            report.not_restored.extend(staged.map(|(p, _)| p.to_string()));
            report.not_restored.sort();
            report.not_restored.dedup();
            in_conflict.sort();
            in_conflict.dedup();
            report.conflicts.extend(in_conflict.iter().map(|p| format!("file {p}")));
        }
        _ => {
            // No snapshots (an `external` operation). If HEAD switched to another branch or
            // commit (`git checkout`/`git switch`), git rewrote files to match the index; follow
            // the index back for files the user hasn't touched since. A branch merely moving
            // (`git commit`, `git reset`) is indistinguishable from the user's own edits, so
            // files are left alone — the conservative choice never discards work.
            if from.head != to.head {
                look_closer(tx, index_from, index_to, &BTreeSet::new(), &mut current_wt)?;
                let change = flat::three_way(index_from, index_to, &current_wt, false);
                worktree_writes = change.applied.into_iter().map(|c| (c.path, c.new)).collect();
                // What is new in the index may be a file that was only staged then.
                if let Some(Nearest { view, is_before }) = nearest
                    && let Some(tree) = &view.worktree
                {
                    let then = flat_of(repo, tree)?;
                    let not_saved = view.not_in_snapshot();
                    worktree_writes.retain(|(path, entry)| match then.get(path) {
                        _ if entry.is_none() || not_saved.contains(path) => true,
                        // Git didn't change the file, or the user did it before.
                        Some(then) if is_before => current_wt.get(path) != Some(then),
                        // Git left another version there, as `git reset` does.
                        Some(then) => entry.as_ref() == Some(then),
                        None => true,
                    });
                }
                let mut made = Vec::new();
                if nearest.is_none_or(|nearest| nearest.is_before)
                    && worktree_writes.iter().any(|(_, entry)| entry.is_none())
                {
                    let checked_out = checked_out_files(repo, from, to)?;
                    let is_new = |p: &BString| checked_out.get(p).is_none_or(|e| index_from.get(p) != Some(e));
                    made.extend(worktree_writes.extract_if(.., |(p, entry)| entry.is_none() && is_new(p)));
                }
                kept = keep_what_was_there(repo, nearest.map(|nearest| nearest.view), &mut worktree_writes)?;
                kept.extend(made.into_iter().map(|(path, _)| path));
                kept.sort();
                let blocked = files_above(repo, &worktree_writes)?;
                worktree_writes.retain(|(p, _)| !blocked.contains_key(p));
            }
        }
    }
    if to.index_flags.is_none() && from.index_flags.is_some() {
        // The older snapshot doesn't tell what was in files whose changes the status doesn't show.
        worktree_writes.retain(|(p, _)| !tx.before.marked.contains_key(p));
    }

    // --- what is in progress ------------------------------------------------------------
    let progress_now = current.progress(repo)?.unwrap_or_default();
    let progress_then = progress_after(repo, from, to, current, force)?;
    match &progress_then {
        Some(then) => {
            report.in_progress = ProgressChange::between(&progress_now, then);
            report.message_changed = progress::messages(&progress_now) != progress::messages(then);
        }
        None => {
            let names = progress::names(&progress_now);
            let names = if names.is_empty() { "nothing".into() } else { format!("a {}", names.join(" and a ")) };
            report.conflicts.push(format!("what is in progress (now {names})"));
        }
    }

    // --- stashes ------------------------------------------------------------------------
    if let Some(progress_then) = &progress_then {
        let ref_then = |name: &String| match ref_edits.iter().find(|(edited, _)| edited == name) {
            Some((_, id)) => *id,
            None => current.refs.get(name).and_then(|hex| parse_id(hex).ok()),
        };
        let head = match if report.head_changed { &to.head } else { &current.head } {
            HeadView::Symbolic(name) => ref_then(name),
            HeadView::Detached(hex) => Some(parse_id(hex)?),
        };
        let change = Change { from, to, head, progress: [&progress_now, progress_then], is_undo };
        stashes.keep_changes(tx, &change, &mut current_wt, &mut worktree_writes)?;
    }
    report.stashes = stashes.describe();
    report.refs_changed = ref_edits.iter().map(|(name, _)| name.clone()).collect();
    report.refs_changed.extend(symbolic_edits.iter().map(|(name, _)| name.clone()));
    if stashes.move_the_reference() {
        report.refs_changed.push(STASH_REF.into());
        report.refs_changed.sort();
    }
    report.worktree_paths = worktree_writes.iter().map(|(p, _)| p.to_string()).collect();
    report.kept = kept.iter().map(|p| p.to_string()).collect();

    if !report.conflicts.is_empty() {
        return Err(ApplyConflict { conflicts: report.conflicts, lost: repo.would_lose(&in_conflict)? }.into());
    }
    if dry_run {
        return Ok(report);
    }

    // --- perform, worktree first so index stats are fresh ------------------------------
    let attributes = attributes_then(repo, worktree_to.as_ref().unwrap_or(index_to), index_to, &current_wt)?;
    if let Some(sparse) = repo.sparse()? {
        leave_out(&sparse, &mut worktree_writes, index_to);
    }
    repo.before_overwriting(&worktree_writes, None, loss)?;
    let mut stats: BTreeMap<BString, _> =
        repo.write_worktree_with(&worktree_writes, AttributeSource::Target(&attributes), None)?;
    // What was written may differ from what is staged. The index must not say that it's the same.
    let written: BTreeMap<&BString, _> = worktree_writes.iter().map(|(p, e)| (p, *e)).collect();
    stats.retain(|p, _| written.get(p).copied().flatten() == index_change.result.entries.get(p).copied());
    if let Some(blob) = raw_index {
        repo.restore_index_file(&repo.read_blob(parse_id(&blob)?)?).context("could not restore the index")?;
        repo.update_index_entries(&marks, &stats)?;
    } else if !index_change.applied.is_empty() || !stats.is_empty() || marks != current_marks {
        let index = &index_change.result;
        repo.write_index_with_marks(&index.entries, &stats, &marks, &index.conflicts)?;
    }
    // (Whether a ref stands for another one can change, too. Then the old one goes first.)
    let gone = symbolic_edits.iter().filter(|(_, target)| target.is_none()).map(|(name, _)| (name.clone(), None));
    repo.set_refs(&gone.collect::<Vec<_>>(), "veyra: undo/restore")?;
    if !ref_edits.is_empty() {
        repo.set_refs(&ref_edits, "veyra: undo/restore")?;
    }
    for (name, target) in &symbolic_edits {
        if let Some(target) = target {
            repo.set_symbolic_ref(name, target, "veyra: undo/restore")?;
        }
    }
    if report.head_changed {
        match &to.head {
            HeadView::Symbolic(name) => repo.set_head_symbolic(name, "veyra: undo/restore")?,
            HeadView::Detached(hex) => repo.set_head_detached(parse_id(hex)?, "veyra: undo/restore")?,
        }
    }
    stashes.perform(repo)?;
    // Last, because it is about HEAD, the index and the files as they are now.
    if let Some(then) = progress_then.filter(|then| *then != progress_now) {
        repo.set_progress(&then)?;
    }
    Ok(report)
}

/// Snapshots have what is staged (`index`) for a file that the sparse checkout leaves out, so it wasn't there. Any other content
/// is from a file that was there all the same, such as a new one.
fn leave_out(sparse: &Sparse, writes: &mut [(BString, Option<FlatEntry>)], index: &FlatTree) {
    for (path, entry) in writes.iter_mut().filter(|(p, _)| !sparse.includes(p.as_ref())) {
        entry.take_if(|e| index.get(path) == Some(e));
    }
}

/// Which operation `veyra undo` would undo, and which `veyra redo` would redo. Operations that changed nothing
/// don't count. (Earlier versions recorded every refresh of the index during conflicts.)
pub fn targets<'a>(repo: &Repo, ops: &'a [Operation]) -> (Option<&'a Operation>, Option<&'a Operation>) {
    let mut undone: BTreeSet<&str> = BTreeSet::new();
    let mut redo_stack: Vec<&str> = Vec::new();
    for op in ops {
        match (op.kind.as_str(), op.target.as_deref()) {
            ("undo", Some(t)) => {
                undone.insert(t);
                redo_stack.push(t);
            }
            ("redo", Some(t)) => {
                undone.remove(t);
                if redo_stack.last() == Some(&t) {
                    redo_stack.pop();
                }
            }
            // (Whether an operation is undoable can take reading two index files.)
            _ if !redo_stack.is_empty() && op.is_undoable(repo) => redo_stack.clear(),
            _ => {}
        }
    }
    let undo = ops.iter().rev().find(|op| !undone.contains(op.id.as_str()) && op.is_undoable(repo));
    let redo = redo_stack.last().and_then(|id| ops.iter().find(|op| op.id == *id));
    (undo, redo)
}

/// The commands after `target` that changed something that isn't in the log, such as the configuration. If `undo` undoes
/// what is before them, the user should know. (But only once: an earlier `undo` that passed over them named them.)
pub fn passed_over<'a>(repo: &Repo, ops: &'a [Operation], target: &str) -> Vec<&'a Operation> {
    let is_elsewhere =
        |op: &Operation| matches!(op.kind.as_str(), "config" | "remote" | "rerere" | "submodule" | "worktree");
    let position = |id: &str| ops.iter().position(|op| op.id == id);
    let undone: Vec<(usize, usize)> = (ops.iter().enumerate())
        .filter(|(_, op)| op.kind == "undo")
        .filter_map(|(at, op)| Some((at, position(op.target.as_deref()?)?)))
        .collect();
    let newer = ops.iter().enumerate().skip(position(target).map_or(ops.len(), |at| at + 1));
    newer
        .filter(|(at, op)| is_elsewhere(op) && !undone.iter().any(|(undo, target)| target < at && at < undo))
        .filter(|(_, op)| op.is_noop(repo))
        .map(|(_, op)| op)
        .collect()
}

/// The snapshot from just before or after `target`: an external operation has none, but those next to it do.
fn nearest_snapshot<'o>(ops: &'o [Operation], target: &Operation, is_before: bool) -> Option<Nearest<'o>> {
    let at = ops.iter().position(|op| op.id == target.id)?;
    let view = if is_before { &ops[at.checked_sub(1)?].after } else { &ops.get(at + 1)?.before };
    view.worktree.is_some().then_some(Nearest { view, is_before })
}

/// What [`OpLog::restore_checkpoint`] did.
#[derive(Debug, Default)]
pub struct RestoredFiles {
    pub changed: Vec<String>,
    /// The checkpoint lacks these because they were excluded or too large.
    pub not_saved: Vec<String>,
    /// It lacks these, too, but they may have been there, so they weren't deleted.
    pub kept: Vec<String>,
}

impl OpLog<'_> {
    /// Apply `from → to`, with the changes of linked worktrees.
    fn apply<'o>(
        &self,
        from: &View,
        to: &View,
        linked: impl Iterator<Item = (Option<&'o LinkedWorktree>, Option<&'o LinkedWorktree>)>,
        tx: &Transaction<'_, '_>,
        how: How<'_>,
    ) -> Result<ApplyReport> {
        let ref_then = |name: &str| {
            let is_changed = from.refs.get(name) != to.refs.get(name);
            if is_changed { to } else { &tx.before.view }.refs.get(name).cloned()
        };
        let steps = Steps::plan(self.repo, &self.settings.snapshot, linked, ref_then, how.force)?;
        if !steps.is_empty() && !how.dry_run {
            // Nothing is changed if the rest can't be.
            apply_views(self.repo, from, to, tx, How { dry_run: true, ..how })?;
            steps.perform(self.repo)?;
        }
        let mut report = apply_views(self.repo, from, to, tx, how)?;
        report.worktrees = steps.describe();
        report.not_restored.extend(steps.not_restored());
        Ok(report)
    }

    /// Undo the most recent undoable operation (or `which`, if given).
    pub fn undo(
        &self,
        which: Option<&str>,
        force: bool,
        dry_run: bool,
        command: &str,
    ) -> Result<(Operation, Option<Operation>, ApplyReport)> {
        let mut tx = self.begin("undo", command, true)?;
        let ops = self.operations()?; // includes any `external` op just recorded
        let target = match which {
            Some(q) => self.find(q)?,
            None => match targets(self.repo, &ops).0 {
                Some(op) => op.clone(),
                None => bail!("nothing to undo"),
            },
        };
        if matches!(target.kind.as_str(), "undo" | "redo") {
            bail!(
                "operation {} is itself an {}; use `veyra redo` / `veyra undo` instead",
                target.short_id(),
                target.kind
            );
        }
        if !force {
            let pushed = published_commits(self.repo, &target)?;
            if !pushed.is_empty() {
                bail!(
                    "{} already pushed ({}); undoing it here would not remove it from the remote, and the next push would be rejected\n  \
                     hint: `veyra revert <commit>` adds a commit that reverses it — safe on shared branches\n  \
                     hint: `veyra undo --force` undoes it locally anyway (you would then need `veyra push --force-with-lease`)",
                    if pushed.len() == 1 { "that commit is" } else { "those commits are" },
                    pushed.join(", ")
                );
            }
        }
        let loss = if force { Loss::Allow } else { Loss::Refuse };
        let nearest = nearest_snapshot(&ops, &target, true);
        let adds_stash = matches!(target.kind.as_str(), "stash-drop" | "stash-pop");
        let how = How { force, dry_run, loss, is_undo: true, adds_stash, from_now: false, time: target.time, nearest };
        let linked = target.linked.iter().rev().map(|c| (c.after.as_ref(), c.before.as_ref()));
        let mut report = self.apply(&target.after, &target.before, linked, &tx, how)?;
        if dry_run {
            return Ok((target, None, report));
        }
        for settings in &target.branch_settings {
            if let Err(err) = self.repo.restore_branch_settings(settings) {
                report.not_restored.push(format!("the settings of the branch '{}': {err:#}", settings.branch));
            }
        }
        tx.set_target(&target.id);
        let op = tx.commit(&format!("undo {}: {}", target.short_id(), target.summary))?;
        Ok((target, Some(op), report))
    }

    /// Redo the most recently undone operation.
    pub fn redo(&self, force: bool, command: &str) -> Result<(Operation, Operation, ApplyReport)> {
        let mut tx = self.begin("redo", command, true)?;
        let ops = self.operations()?;
        let Some(target) = targets(self.repo, &ops).1.cloned() else {
            bail!("nothing to redo");
        };
        let loss = if force { Loss::Allow } else { Loss::Refuse };
        let nearest = nearest_snapshot(&ops, &target, false);
        let how = How {
            force,
            dry_run: false,
            loss,
            is_undo: false,
            adds_stash: target.kind == "stash",
            from_now: false,
            time: target.time,
            nearest,
        };
        let linked = target.linked.iter().map(|c| (c.before.as_ref(), c.after.as_ref()));
        let report = self.apply(&target.before, &target.after, linked, &tx, how)?;
        let config = self.repo.config_path(veyra_core::config::Scope::Local)?;
        for settings in &target.branch_settings {
            veyra_core::config::remove_section_in_file(&config, "branch", Some(&settings.branch))?;
        }
        tx.set_target(&target.id);
        let op = tx.commit(&format!("redo {}: {}", target.short_id(), target.summary))?;
        Ok((target, op, report))
    }

    /// Make the whole repository — refs, HEAD, index and worktree — match the state right
    /// after operation `id` (or before it, with `before`).
    pub fn restore(&self, id: &str, before: bool, command: &str) -> Result<(Operation, Operation, ApplyReport)> {
        let target = self.find(id)?;
        let tx = self.begin("restore", command, true)?;
        let desired = if before { target.before.clone() } else { target.after.clone() };
        let mut desired = desired;
        if desired.worktree.is_none() {
            // Operations without snapshots (external): keep the current worktree.
            desired.worktree = tx.before.view.worktree.clone();
            (desired.skipped, desired.excluded) = Default::default();
        }
        let current = tx.before.view.clone();
        let how = How {
            force: true,
            dry_run: false,
            loss: Loss::Refuse,
            is_undo: false,
            adds_stash: false,
            from_now: true,
            time: target.time,
            nearest: None,
        };
        let report = apply_views(self.repo, &current, &desired, &tx, how)?;
        let label = if before { "before" } else { "after" };
        let op = tx.commit(&format!("restore to {label} {}: {}", target.short_id(), target.summary))?;
        Ok((target, op, report))
    }

    /// Restore worktree files from a checkpoint (all files, or those under `paths`).
    /// The index and HEAD are not touched.
    pub fn restore_checkpoint(
        &self,
        id: &str,
        paths: &Pathspec,
        before: bool,
        command: &str,
    ) -> Result<(Operation, Operation, RestoredFiles)> {
        let target = self.find(id)?;
        let view = if before || target.after.worktree.is_none() { &target.before } else { &target.after };
        let Some(tree) = &view.worktree else {
            bail!("operation {} has no worktree snapshot", target.short_id());
        };
        let tx = self.begin("checkpoint-restore", command, true)?;
        let repo = self.repo;
        let wanted = flat_of(repo, tree)?;
        let mut current = tx.before.worktree_flat.as_deref().cloned().unwrap_or_default();
        let not_saved: BTreeSet<BString> =
            view.not_in_snapshot().into_iter().filter(|p| paths.matches(p.as_ref())).collect();
        let pick = |t: &FlatTree| -> FlatTree {
            t.iter().filter(|(p, _)| paths.matches(p.as_ref())).map(|(p, e)| (p.clone(), *e)).collect()
        };
        let mut want = pick(&wanted);
        look_closer(&tx, &pick(&current), &want, &not_saved, &mut current)?;
        let mut cur = pick(&current);
        if view.index_flags.is_none() {
            // An older snapshot doesn't tell what was in files whose changes the status doesn't show.
            for path in tx.before.marked.keys() {
                match want.get(path) {
                    Some(entry) => cur.insert(path.clone(), *entry),
                    None => cur.remove(path),
                };
            }
        }
        // (Naming a file and leaving it out is no mistake.)
        let is_nowhere = |arg: &&PathArg| {
            !cur.keys().chain(want.keys()).any(|p| arg.matches(p.as_ref()))
                && !current.keys().chain(wanted.keys()).any(|p| arg.matches(p.as_ref()) && paths.leaves_out(p.as_ref()))
        };
        let mut nowhere: Vec<&PathArg> = paths.args.iter().filter(is_nowhere).collect();
        if want.is_empty() && !cur.is_empty() && nowhere.is_empty() {
            nowhere = paths.args.iter().collect();
        }
        if !nowhere.is_empty() {
            bail!(
                "checkpoint {} has no files under {}",
                target.short_id(),
                nowhere.iter().map(|arg| arg.text.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        let staged = tx.before.view.index_content(repo)?.entries;
        for path in &not_saved {
            // At best there is the version that was staged. It only takes the place of another such version.
            if !want.contains_key(path) || !cur.contains_key(path) || cur.get(path) != staged.get(path) {
                cur.remove(path);
                want.remove(path);
            }
        }
        let mut deletions = cur.keys().filter(|p| !want.contains_key(*p)).map(|p| (p.clone(), None)).collect();
        let kept = keep_what_was_there(repo, Some(view), &mut deletions)?;
        cur.retain(|path, _| !kept.contains(path));
        let writes: Vec<_> = flat::diff(&cur, &want).into_iter().map(|c| (c.path, c.new)).collect();
        if let Some(file) = files_above(repo, &writes)?.into_values().find(|file| kept.contains(file)) {
            bail!(
                "{file} is in the way of a directory in checkpoint {}, and may have been there then, too\n  \
                 hint: move it away; nothing was changed",
                target.short_id()
            );
        }
        let index_then = flat_of(repo, &view.index_tree)?;
        let mut writes: Vec<_> = flat::diff(&cur, &want).into_iter().map(|c| (c.path, c.new)).collect();
        if let Some(sparse) = repo.sparse()? {
            leave_out(&sparse, &mut writes, &index_then);
            // (It isn't there now either, if the snapshot from now has what is staged.)
            writes.retain(|(p, new)| new.is_some() || sparse.includes(p.as_ref()) || cur.get(p) != staged.get(p));
        }
        let written = writes.iter().filter(|(_, new)| new.is_some()).map(|(p, _)| p);
        repo.keep_left_out(paths, written, &FlatTree::new())?;
        let changed: Vec<String> = writes.iter().map(|(p, _)| p.to_string()).collect();
        let attributes = attributes_then(repo, &wanted, &index_then, &current)?;
        repo.write_worktree_with(&writes, AttributeSource::Target(&attributes), None)?;
        let op = tx.commit(&format!("restore {} file(s) from checkpoint {}", changed.len(), target.short_id()))?;
        let names = |paths: Vec<BString>| paths.iter().map(|p| p.to_string()).collect();
        Ok((
            target,
            op,
            RestoredFiles { changed, not_saved: names(not_saved.into_iter().collect()), kept: names(kept) },
        ))
    }

    /// Abort an in-progress merge by undoing the operation that started it. Also returns the files that weren't deleted
    /// because they may have been there before. What `git merge --autostash` had put aside comes back.
    pub fn abort_merge(&self, command: &str) -> Result<(Operation, Vec<String>)> {
        let repo = self.repo;
        let Some(merge_head) = repo.merge_head()? else {
            let hint = match repo.git_dir().join("SQUASH_MSG").exists() {
                true => "\n  hint: after `merge --squash`, `veyra undo` goes back, if nothing else was done since",
                false => "",
            };
            bail!("there is no merge to abort{hint}");
        };
        let mut tx = self.begin("merge-abort", command, true)?;
        let started = self
            .operations()? // includes any `external` op just recorded
            .into_iter()
            .rev()
            .find(|op| {
                // Undo, redo and restore can re-enter a stopped merge; the merge itself started earlier.
                !matches!(op.kind.as_str(), "undo" | "redo" | "restore")
                    && op.after.merge_head.as_deref() == Some(merge_head.to_string().as_str())
                    && op.before.merge_head.is_none()
            })
            // If plain Git started it, the operation doesn't say what was in the files, and it may have done more. And if
            // HEAD was somewhere else then, this is another merge of the same commit.
            .filter(|op| op.kind != "external" && op.after.head_commit() == tx.before.view.head_commit())
            // Files that `--autostash` had put aside may have been edited since. Then they stay as they are now.
            .filter(|_| !repo.git_dir().join("MERGE_AUTOSTASH").exists());
        match started {
            Some(op) => {
                let how = How {
                    force: true,
                    dry_run: false,
                    loss: Loss::Tracked,
                    is_undo: true,
                    adds_stash: false,
                    from_now: false,
                    time: op.time,
                    nearest: None,
                };
                let report = apply_views(repo, &op.after, &op.before, &tx, how)?;
                repo.note_orig_head()?;
                tx.set_target(&op.id);
                Ok((tx.commit(&format!("abort merge started by {}", op.short_id()))?, report.kept))
            }
            None => {
                repo.merge_abort()?;
                Ok((tx.commit("abort merge")?, Vec::new()))
            }
        }
    }
}

/// Commits an operation added to local branches that are already reachable from a
/// remote-tracking ref (i.e. pushed), as `short-id on origin/main`.
fn published_commits(repo: &Repo, op: &Operation) -> Result<Vec<String>> {
    let remote_tips: Vec<(String, ObjectId)> = repo
        .all_refs()?
        .into_iter()
        .filter(|(name, _)| name.starts_with("refs/remotes/") && !name.ends_with("/HEAD"))
        .filter_map(|(name, id)| repo.peel_to_commit(id).ok().map(|c| (name, c)))
        .collect();
    if remote_tips.is_empty() {
        return Ok(Vec::new());
    }
    // Commits that were already on a remote when the operation ran came *from* the remote
    // (e.g. a fast-forward pull), and so did those that a fetch brought; undoing those locally is harmless.
    let fetched = (op.kind == "fetch").then_some(&op.after.refs);
    let tips_there: Vec<ObjectId> = [&op.before.refs]
        .into_iter()
        .chain(fetched)
        .flatten()
        .filter(|(name, _)| name.starts_with("refs/remotes/"))
        .filter_map(|(_, hex)| parse_id(hex).ok().and_then(|id| repo.peel_to_commit(id).ok()))
        .collect();
    let mut out = Vec::new();
    for (name, after) in &op.after.refs {
        if !name.starts_with("refs/heads/") || op.before.refs.get(name) == Some(after) {
            continue;
        }
        let Ok(commit) = parse_id(after).and_then(|id| repo.peel_to_commit(id)) else { continue };
        if tips_there.iter().any(|tip| repo.is_ancestor(commit, *tip).unwrap_or(false)) {
            continue;
        }
        if let Some((remote, _)) = remote_tips.iter().find(|(_, tip)| repo.is_ancestor(commit, *tip).unwrap_or(false)) {
            out.push(format!("{} on {}", veyra_core::short(&commit), veyra_core::refs::shorten(remote)));
        }
    }
    Ok(out)
}
