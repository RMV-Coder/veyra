//! Staging: building, editing and writing the index.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::State;
use gix::index::entry::{Flags, Mode, Stage, Stat};
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::conflicts::{IndexConflicts, in_conflict};
use crate::flat::{self, FlatEntry, FlatTree};
use crate::marks::{IndexMarks, Marks};
use crate::racy;
use crate::worktree::{Pathspec, TrackedDirectories};

/// What `add` did.
#[derive(Debug, Default, Clone)]
pub struct AddOutcome {
    pub added: Vec<BString>,
    pub modified: Vec<BString>,
    pub removed: Vec<BString>,
    /// Paths named on the command line that are ignored and were therefore not staged (no
    /// `force`). Everything else was still staged, like `git add`.
    pub ignored: Vec<String>,
    /// Arguments that select nothing but files with the skip-worktree mark. Those are left alone, also as `git add` does.
    pub marked: Vec<String>,
}

/// How [`Repo::stage`] works.
#[derive(Debug, Default, Clone, Copy)]
pub struct Staging {
    /// Also stage ignored files, if they are named.
    pub force: bool,
    /// Leave new files alone.
    pub tracked_only: bool,
    /// Only note that the new files are going to be added, without their content, and stage no changes, like `git add -N`.
    /// (As in Git, tracked files that are gone are staged as deleted all the same.)
    pub intent_only: bool,
}

/// How [`Repo::remove`] works.
#[derive(Debug, Default, Clone, Copy)]
pub struct RemoveOptions {
    /// Only remove from the index; keep the files.
    pub cached: bool,
    /// Also remove files with changes.
    pub force: bool,
    /// Also remove the files in the directories that are named.
    pub recursive: bool,
    /// A path that selects nothing is not an error.
    pub ignore_unmatch: bool,
    /// Also remove files outside the sparse checkout, and those with the skip-worktree mark.
    pub sparse: bool,
}

/// What `rm` removes.
#[derive(Debug, Default, Clone)]
pub struct Removal {
    /// The tracked files, sorted.
    pub paths: Vec<BString>,
    /// The arguments that select nothing but files outside the sparse checkout. Those files stay.
    pub outside: Vec<String>,
}

impl AddOutcome {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }
}

impl Repo {
    /// Replace the index with `flat`. Entries whose `(mode, id)` are unchanged keep their cached
    /// stat information and their marks (see [`crate::marks`]), and so do the paths that are only going
    /// to be added. A file in conflict stays so unless `flat` has an entry for it. `fresh_stats` supplies
    /// stats for files that were just written with the content that `flat` has for them.
    pub fn write_index_from_flat(&self, flat: &FlatTree, fresh_stats: &BTreeMap<BString, Stat>) -> Result<()> {
        let old = self.load_index()?;
        let marks = self.marks_of(&old)?.carried(&flat::flat_from_index_state(&old), flat);
        self.replace_entries(&old, flat, fresh_stats, &marks, &IndexConflicts::of(&old))
    }

    /// [`Self::write_index_from_flat`], but with exactly these marks and conflicts. Those that `flat` has no
    /// entry or no room for are left out. Leave out the conflicts of the current index only to end what
    /// stopped with them: without its conflict, a file looks deleted (see [`crate::conflicts`]).
    pub fn write_index_with_marks(
        &self,
        flat: &FlatTree,
        fresh_stats: &BTreeMap<BString, Stat>,
        marks: &IndexMarks,
        conflicts: &IndexConflicts,
    ) -> Result<()> {
        self.replace_entries(&self.load_index()?, flat, fresh_stats, marks, conflicts)
    }

    /// Set these marks on the entries that the index has, if they don't have them yet. `fresh_stats` is for files that
    /// were just written with the content that is staged. (Without them, `git merge --abort` and the like refuse until
    /// something like `git status` has looked at the files.)
    pub fn update_index_entries(&self, marks: &IndexMarks, fresh_stats: &BTreeMap<BString, Stat>) -> Result<()> {
        let mut index = self.load_index()?;
        let base = index.checksum();
        let mut changed = false;
        for (entry, path) in index.entries_mut_with_paths() {
            let path = path.to_owned();
            if entry.stage_raw() == 0
                && let Some(stat) = fresh_stats.get(&path).filter(|stat| **stat != entry.stat)
            {
                entry.stat = *stat;
                entry.flags |= Flags::UPTODATE;
                changed = true;
            }
            let wanted = marks.get(&path);
            if entry.stage_raw() == 0 && wanted.intent_to_add.is_none() && !entry.flags.contains(wanted.flags()) {
                entry.flags |= wanted.flags();
                changed = true;
            }
        }
        if changed { self.write_index_checked(&mut index, base) } else { Ok(()) }
    }

    /// Put `entries` into `index`, which was just loaded, and write it. Each takes the place of whatever
    /// there is for its path, such as a conflict or an intent to add, and of files where it needs a directory
    /// or the other way round. An entry that is there already keeps its marks. Everything else stays as it is,
    /// also conflicts. `fresh_stats` is for files that were just written with this content.
    pub(crate) fn put_index_entries(
        &self,
        mut index: gix::index::File,
        entries: &FlatTree,
        fresh_stats: &BTreeMap<BString, Stat>,
    ) -> Result<()> {
        let base = index.checksum();
        let mut kept: BTreeSet<BString> = BTreeSet::new();
        for (old, path) in index.entries_mut_with_paths() {
            let path = path.to_owned();
            let is_there = |e: &FlatEntry| old.id == e.id && old.mode == e.index_mode();
            if old.stage_raw() != 0
                || old.flags.contains(Flags::INTENT_TO_ADD)
                || !entries.get(&path).is_some_and(is_there)
            {
                continue;
            }
            if let Some(stat) = fresh_stats.get(&path) {
                old.stat = *stat;
                old.flags |= Flags::UPTODATE;
            }
            kept.insert(path);
        }
        let directories: BTreeSet<BString> = entries.keys().flat_map(flat::ancestors).collect();
        index.remove_entries(|_, path, _| {
            let path = path.to_owned();
            !kept.contains(&path)
                && (entries.contains_key(&path)
                    || directories.contains(&path)
                    || flat::ancestors(&path).any(|dir| entries.contains_key(&dir)))
        });
        for (path, entry) in entries.iter().filter(|(p, _)| !kept.contains(*p)) {
            let (stat, flags) = match fresh_stats.get(path) {
                Some(stat) => (*stat, Flags::UPTODATE),
                None => (Stat::default(), Flags::empty()),
            };
            index.dangerously_push_entry(stat, entry.id, flags, entry.index_mode(), path.as_ref());
        }
        index.sort_entries();
        self.write_index_checked(&mut index, base)
    }

    /// Stage what these files were found to hold, or that they are gone (`None`). Everything else stays as it is, see
    /// [`Self::put_index_entries`].
    pub(crate) fn stage_as_found(&self, found: &BTreeMap<BString, Option<(FlatEntry, Stat)>>) -> Result<()> {
        let mut index = self.load_index()?;
        index.remove_entries(|_, path, _| found.get(path).is_some_and(Option::is_none));
        let files = || found.iter().filter_map(|(path, found)| Some((path.clone(), (*found)?)));
        let entries = files().map(|(path, (entry, _))| (path, entry)).collect();
        let stats = files().map(|(path, (_, stat))| (path, stat)).collect();
        self.put_index_entries(index, &entries, &stats)
    }

    fn replace_entries(
        &self,
        old: &gix::index::File,
        flat: &FlatTree,
        fresh_stats: &BTreeMap<BString, Stat>,
        marks: &IndexMarks,
        conflicts: &IndexConflicts,
    ) -> Result<()> {
        self.write_entries(old, old.checksum(), flat, fresh_stats, marks, conflicts)
    }

    /// Write an index with these entries, marks and conflicts, where there is none yet. Entries that are in `like` too
    /// are taken from there, with what it knows about their files.
    pub(crate) fn write_new_index(
        &self,
        like: &gix::index::File,
        flat: &FlatTree,
        fresh_stats: &BTreeMap<BString, Stat>,
        marks: &IndexMarks,
        conflicts: &IndexConflicts,
    ) -> Result<()> {
        self.write_entries(like, None, flat, fresh_stats, marks, conflicts)
    }

    /// `base` is the checksum of the index file that is replaced, see [`Self::write_index_checked`].
    fn write_entries(
        &self,
        old: &gix::index::File,
        base: Option<ObjectId>,
        flat: &FlatTree,
        fresh_stats: &BTreeMap<BString, Stat>,
        marks: &IndexMarks,
        conflicts: &IndexConflicts,
    ) -> Result<()> {
        let mut old_entries: BTreeMap<&BStr, (&gix::index::Entry, FlatEntry)> = BTreeMap::new();
        for entry in old.entries() {
            if entry.stage_raw() != 0 {
                continue;
            }
            if let Some(kind) = FlatEntry::kind_from_index_mode(entry.mode) {
                old_entries.insert(entry.path(old), (entry, FlatEntry { kind, id: entry.id }));
            }
        }
        let sparse = self.sparse()?;
        let mut state = gix::index::State::new(self.object_hash());
        // The kept stats are as trustworthy as they were in the index they come from.
        state.set_timestamp(old.timestamp());
        for (path, entry) in flat {
            let mut marks = Some(marks.get(path)).filter(|m| m.intent_to_add.is_none()).unwrap_or_default();
            if let Some(sparse) = &sparse {
                // In a sparse checkout Git takes the mark off files that are there.
                marks.skip_worktree =
                    !sparse.includes(path.as_ref()) || (marks.skip_worktree && !self.is_there(path)?);
            }
            let mut flags = marks.flags();
            let stat = if let Some(stat) = fresh_stats.get(path) {
                flags |= Flags::UPTODATE;
                *stat
            } else if let Some((old_entry, old_flat)) = old_entries.get(path.as_bstr())
                && old_flat == entry
                && !old_entry.flags.contains(Flags::INTENT_TO_ADD)
            {
                old_entry.stat
            } else {
                Stat::default()
            };
            state.dangerously_push_entry(stat, entry.id, flags, entry.index_mode(), path.as_ref());
        }
        conflicts.push_beside(flat, &mut state);
        for (path, kind) in marks.intents_beside(flat).filter(|(p, _)| !conflicts.contains(p)) {
            let entry = FlatEntry::new(kind, ObjectId::empty_blob(self.object_hash()));
            let flags = marks.get(path).flags();
            state.dangerously_push_entry(Stat::default(), entry.id, flags, entry.index_mode(), path.as_ref());
        }
        state.sort_entries();
        let mut file = gix::index::File::from_state(state, self.index_path());
        self.write_index_checked(&mut file, base)
    }

    fn is_there(&self, path: &BString) -> Result<bool> {
        Ok(self.workdir()?.join(crate::repo::fs_path(path.as_ref())?).symlink_metadata().is_ok())
    }

    /// Write `index` to `.git/index` atomically, but only if the file on disk is still the one
    /// `base` describes (the checksum of the index this was derived from, `None` if there was
    /// none). Git holds `index.lock` for its whole read-modify-write; Veyra checks the file under
    /// that same lock instead, so a concurrent `git add` makes Veyra fail loudly rather than
    /// silently dropping what Git staged.
    ///
    /// The timestamp of `index` must be that of the index its entries come from. Entries that were
    /// racy in it (see [`crate::racy`]) are compared with the worktree. Flag those whose content was
    /// looked at just now with [`Flags::UPTODATE`] to save reading their files again.
    ///
    /// Whatever command this is for, an index that Git couldn't make a commit from is never written.
    pub fn write_index_checked(&self, index: &mut gix::index::File, base: Option<ObjectId>) -> Result<()> {
        refuse_invalid_index(index)?;
        index.remove_tree();
        self.replace_index(base, |out, now| {
            let hidden = self.newly_hidden_edits(index, now);
            racy::distrust(index, &hidden);
            for entry in index.entries_mut() {
                entry.flags.remove(Flags::UPTODATE);
            }
            index
                .write_to(out, gix::index::write::Options::default())
                .map_err(|e| anyhow!("could not write the index: {e}"))?;
            Ok(())
        })
    }

    /// Replace the index by a copy of an index file saved earlier, as it is. Only if an edit would be
    /// hidden by the copy being newer than the original, its entry is changed.
    pub fn restore_index_file(&self, bytes: &[u8]) -> Result<()> {
        let current = self.load_index()?;
        let (state, _) =
            gix::index::State::from_bytes(bytes, current.timestamp(), self.object_hash(), Default::default())
                .map_err(|e| anyhow!("could not read the saved index: {e}"))?;
        let mut saved = gix::index::File::from_state(state, self.index_path());
        self.replace_index(current.checksum(), |mut out, now| {
            let mut hidden = self.newly_hidden_edits(&saved, now);
            // How old the saved index was isn't known. An entry that the current index has too is as
            // racy as it is there; any other one may have been racy.
            hidden.extend(self.hidden_edits(&saved, |entry, path| {
                !current.entry_by_path(path).is_some_and(|e| e.id == entry.id && e.stat == entry.stat)
            }));
            // (A split index has only some of the entries, and can't be written from those.)
            if hidden.is_empty() || saved.link().is_some() {
                out.write_all(bytes).context("could not write the index")?;
                return Ok(());
            }
            racy::distrust(&mut saved, &hidden);
            saved.remove_tree();
            saved
                .write_to(&mut out, gix::index::write::Options::default())
                .map_err(|e| anyhow!("could not write the index: {e}"))?;
            Ok(())
        })
    }

    /// Replace the index file by what `write` puts out, under the lock and if the file is still the
    /// one `base` describes. `write` is given the modification time that the new file will have.
    fn replace_index(
        &self,
        base: Option<ObjectId>,
        write: impl FnOnce(&mut dyn std::io::Write, racy::Tick) -> Result<()>,
    ) -> Result<()> {
        let path = self.index_path();
        let mut lock = gix::lock::File::acquire_to_update_resource(
            &path,
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(2)),
            None,
            0,
        )
        .map_err(|e| anyhow!("could not lock the index ({e})\n  hint: another git or veyra command is running"))?;
        if on_disk_checksum(&path, self.object_hash())? != base.filter(|b| !b.is_null()) {
            drop(lock);
            bail!(
                "the index was changed by another program (e.g. git) while Veyra was working, so nothing was written\n  \
                 hint: run the command again"
            );
        }
        // The new index vouches for what the files contained when `write` looked at them, not for
        // edits since then. So it gets the time from before that, by the filesystem's clock.
        let now = lock.with_mut(|f| f.metadata()?.modified()).context("could not lock the index")?;
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, lock);
        write(&mut out, now.into())?;
        let mut lock = out.into_inner().map_err(|e| anyhow!("could not write the index: {}", e.error()))?;
        // Where the time can't be set, the index is as good as one from Git.
        let _ = lock.with_mut(|f| f.set_modified(now));
        lock.commit().map_err(|e| anyhow!("could not replace the index: {e}"))?;
        Ok(())
    }

    /// Stage changes for the paths in `spec` (like `git add`, which also stages deletions).
    /// With `force`, explicitly named ignored files are added too.
    pub fn add(&self, spec: &Pathspec, force: bool) -> Result<AddOutcome> {
        self.stage(spec, Staging { force, ..Default::default() })
    }

    /// Stage changes and deletions of the tracked files that `spec` selects, and nothing else, like `git add -u`.
    pub fn add_tracked(&self, spec: &Pathspec) -> Result<AddOutcome> {
        self.stage(spec, Staging { tracked_only: true, ..Default::default() })
    }

    /// Stage what `options` say for the paths that `spec` selects.
    pub fn stage(&self, spec: &Pathspec, options: Staging) -> Result<AddOutcome> {
        let Staging { force, tracked_only, intent_only } = options;
        let changes = self.worktree_changes()?;
        let mut index = self.load_index()?;
        let (mut pipeline, _) = self.git.filter_pipeline(None)?;
        let mut batch = crate::objects::BlobBatch::new(self);
        let mut outcome = AddOutcome::default();
        let mut matched_args = vec![false; spec.args.len()];
        // (Also what is left out: naming it isn't a mistake.)
        let mut note_match = |path: &BStr| {
            for (i, arg) in spec.args.iter().enumerate() {
                if arg.matches(path) {
                    matched_args[i] = true;
                }
            }
        };

        let tracked: Vec<BString> = match spec.has_exclusions() {
            true => index.entries().iter().map(|e| e.path(&index).to_owned()).collect(),
            false => Vec::new(),
        };
        let tracked_dirs = TrackedDirectories::of(&tracked);

        // Tracked paths matching the spec also count as matches even when unchanged (git doesn't error).
        for entry in index.entries().iter().filter(|e| !e.flags.contains(Flags::SKIP_WORKTREE)) {
            note_match(entry.path(&index));
        }

        let mut upserts: Vec<(BString, FlatEntry, Stat, bool)> = Vec::new();
        let mut removals: Vec<BString> = Vec::new();
        for path in &changes.deleted {
            if spec.matches(path.as_ref()) {
                removals.push(path.clone());
            }
        }
        let candidates = changes
            .modified
            .iter()
            .map(|p| (p, false))
            .chain(changes.conflicted.iter().map(|p| (p, false)))
            .chain(changes.untracked.iter().filter(|_| !tracked_only).map(|p| (p, true)));
        for (path, is_new) in candidates {
            note_match(path.as_ref());
            if !spec.matches(path.as_ref()) || is_new && spec.leaves_out_untracked(path, &tracked_dirs, false) {
                continue;
            }
            if intent_only && !is_new {
                continue;
            }
            let previous = index.entry_by_path(path.as_ref()).and_then(|e| FlatEntry::kind_from_index_mode(e.mode));
            match self.hash_worktree_file(&mut pipeline, &index, path.as_ref(), previous, Some(&mut batch))? {
                Some((entry, stat)) => upserts.push((path.clone(), entry, stat, is_new)),
                None => removals.push(path.clone()),
            }
        }

        // Explicitly named, ignored files: only with --force.
        for (i, arg) in spec.args.iter().enumerate() {
            let (text, rela) = (&arg.text, &arg.path);
            let mut marked = index.entries().iter().filter(|e| e.flags.contains(Flags::SKIP_WORKTREE));
            if !matched_args[i] && marked.any(|e| arg.matches(e.path(&index))) {
                if !rela.is_empty() {
                    outcome.marked.push(text.clone());
                }
                continue;
            }
            if tracked_only {
                // (`.` in the top directory is everything, even if that is nothing.)
                if !matched_args[i] && !rela.is_empty() {
                    bail!("pathspec '{text}' did not match any tracked file, so nothing was staged");
                }
                continue;
            }
            // A wildcard that matched other files can still name an ignored one: `[id]` and `i`.
            let done = matched_args[i] && !(force && arg.is_wildcard() && index.entry_by_path(rela.as_ref()).is_none());
            // An entry must be added only once, even if the file is named twice.
            if done || upserts.iter().any(|(p, ..)| p == rela) {
                continue;
            }
            let fs_path = self.workdir()?.join(crate::repo::fs_path(rela.as_bstr())?);
            if fs_path.is_file() && arg.is_written_as_directory() {
                bail!("pathspec '{text}' did not match any files: it is written as a directory, but that is a file");
            } else if fs_path.is_file() || fs_path.is_symlink() {
                if force && spec.leaves_out_untracked(rela, &tracked_dirs, false) {
                    continue;
                }
                if force {
                    match self.hash_worktree_file(&mut pipeline, &index, rela.as_ref(), None, Some(&mut batch))? {
                        Some((entry, stat)) => upserts.push((rela.clone(), entry, stat, true)),
                        None => bail!("cannot add '{text}'"),
                    }
                } else {
                    outcome.ignored.push(text.clone());
                }
            } else if fs_path.is_dir() {
                // Ignored files inside a named directory are skipped silently, like git; only a
                // directory that is itself ignored is reported.
                if !force && self.path_is_ignored(&index, rela.as_ref(), true)? {
                    outcome.ignored.push(text.clone());
                }
            } else if !matched_args[i] {
                bail!("pathspec '{text}' did not match any files");
            }
        }

        if spec.has_exclusions() {
            let tracked = tracked.into_iter().collect();
            refuse_to_replace_left_out(spec, upserts.iter().map(|(p, ..)| p), &tracked)?;
        }
        batch.finish()?;

        // A new file takes the place of a staged one where it needs a directory, and of what is staged below it.
        let new_files: BTreeSet<&BString> = upserts.iter().filter(|(.., is_new)| *is_new).map(|(p, ..)| p).collect();
        let new_dirs: BTreeSet<BString> = new_files.iter().flat_map(|p| flat::ancestors(p)).collect();
        if !new_files.is_empty() {
            for entry in index.entries().iter().filter(|e| e.stage_raw() == 0) {
                let path = entry.path(&index).to_owned();
                if new_dirs.contains(&path) || flat::ancestors(&path).any(|dir| new_files.contains(&dir)) {
                    removals.push(path);
                }
            }
            removals.sort();
            removals.dedup();
        }

        // Apply to the index.
        let removal_set: std::collections::BTreeSet<&BString> = removals.iter().collect();
        let upsert_paths: std::collections::BTreeSet<&BString> = upserts.iter().map(|(p, ..)| p).collect();
        index.remove_entries(|_, path, _| {
            let path = path.to_owned();
            removal_set.contains(&path) || upsert_paths.contains(&path)
        });
        let empty = ObjectId::empty_blob(self.object_hash());
        for (path, entry, stat, is_new) in &upserts {
            if intent_only {
                let flags = Marks { intent_to_add: Some(entry.kind), ..Default::default() }.flags();
                index.dangerously_push_entry(Stat::default(), empty, flags, entry.index_mode(), path.as_ref());
            } else {
                index.dangerously_push_entry(*stat, entry.id, Flags::UPTODATE, entry.index_mode(), path.as_ref());
            }
            if *is_new {
                outcome.added.push(path.clone());
            } else {
                outcome.modified.push(path.clone());
            }
        }
        outcome.removed = removals;
        index.sort_entries();
        if !outcome.is_empty() {
            let base = index.checksum();
            self.write_index_checked(&mut index, base)?;
        }
        Ok(outcome)
    }

    /// Whether `.gitignore` rules (and the standard excludes files) ignore `path`.
    fn path_is_ignored(&self, index: &gix::index::File, path: &BStr, is_dir: bool) -> Result<bool> {
        let mut stack = self.git.excludes(
            index,
            None,
            gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        )?;
        let mode = if is_dir { gix::index::entry::Mode::DIR } else { gix::index::entry::Mode::FILE };
        let rel = gix::path::from_bstr(path)?;
        let platform = stack.at_path(rel.as_ref(), Some(mode))?;
        Ok(platform.is_excluded())
    }

    /// What [`Self::remove`] would remove with these options, or why it would refuse to. Changes nothing.
    pub fn plan_removal(&self, spec: &Pathspec, options: &RemoveOptions) -> Result<Removal> {
        let index = self.load_index()?;
        let removal = self.select_removal(&index, spec, options)?;
        self.check_removal(&index, &removal.paths, options)?;
        Ok(removal)
    }

    /// Remove paths from the index (and the worktree unless `cached`).
    /// Without `force`, refuses when the file has changes that would be lost.
    pub fn remove(&self, spec: &Pathspec, options: &RemoveOptions) -> Result<Removal> {
        let index = self.load_index()?;
        let removal = self.select_removal(&index, spec, options)?;
        self.check_removal(&index, &removal.paths, options)?;
        let targets = &removal.paths;
        if targets.is_empty() {
            return Ok(removal);
        }
        if !options.cached {
            self.refuse_directory_in_place(&index, targets)?;
        }

        let staged = flat::flat_from_index_state(&index);
        let mut conflicts = IndexConflicts::of(&index);
        let mut flat = staged.clone();
        for path in targets {
            flat.remove(path);
            conflicts.remove(path);
        }
        let marks =
            self.marks_of(&index)?.carried(&staged, &flat).without_intents(|p| targets.binary_search(p).is_ok());
        if !options.cached {
            let deletions: Vec<_> = targets.iter().map(|p| (p.clone(), None)).collect();
            self.before_overwriting(&deletions, None, crate::saving::Loss::Allow)?;
        }
        self.write_index_with_marks(&flat, &BTreeMap::new(), &marks, &conflicts)?;
        if !options.cached {
            self.delete_from_worktree(targets)?;
        }
        Ok(removal)
    }

    /// The tracked paths that `spec` selects for removal.
    fn select_removal(&self, index: &State, spec: &Pathspec, options: &RemoveOptions) -> Result<Removal> {
        let sparse = if options.sparse { None } else { self.sparse()? };
        // For each tracked path, is it one that the sparse checkout leaves out? The mark alone counts too.
        let mut tracked: BTreeMap<&BStr, bool> = BTreeMap::new();
        for entry in index.entries() {
            let path = entry.path(index);
            let outside = !options.sparse
                && (entry.flags.contains(Flags::SKIP_WORKTREE) || sparse.as_ref().is_some_and(|s| !s.includes(path)));
            *tracked.entry(path).or_default() |= outside;
        }

        let mut removal = Removal::default();
        for arg in &spec.args {
            let text = &arg.text;
            let mut matches: Vec<(&BStr, bool)> =
                tracked.iter().filter(|(p, _)| arg.matches(p)).map(|(p, outside)| (*p, *outside)).collect();
            if matches.is_empty() {
                if options.ignore_unmatch {
                    continue;
                }
                bail!("pathspec '{text}' did not match any tracked files");
            }
            // Files a wildcard matches are named by it; files in a named directory need -r.
            // (As in Git, that's also the case if all of them are left out with `:!path`.)
            if !options.recursive && matches.iter().any(|(m, outside)| !outside && arg.is_directory_of(m)) {
                bail!("not removing '{text}' recursively without -r");
            }
            matches.retain(|(m, _)| !spec.leaves_out(m));
            // As in Git, it's no error if the sparse checkout leaves out only some of the files.
            if !matches.is_empty() && matches.iter().all(|(_, outside)| *outside) && !options.ignore_unmatch {
                removal.outside.push(text.clone());
            }
            removal.paths.extend(matches.iter().filter(|(_, outside)| !outside).map(|(p, _)| (*p).to_owned()));
        }
        removal.paths.sort();
        removal.paths.dedup();
        Ok(removal)
    }

    /// Refuse to remove `targets` if that would lose changes.
    fn check_removal(&self, index: &State, targets: &[BString], options: &RemoveOptions) -> Result<()> {
        if options.force || targets.is_empty() {
            return Ok(());
        }
        let head = self.flat_head()?;
        let staged = flat::flat_from_index_state(index);
        let conflicts = IndexConflicts::of(index);
        let selected = |p: &BStr| targets.binary_search_by(|t| t.as_bstr().cmp(p)).is_ok();
        let mut dirty = self.worktree_changes()?.dirty_tracked();
        let marked = self.changed_marked_files(index, selected)?;
        dirty.extend(marked.into_iter().filter(|(_, m)| !m.deleted).map(|(p, _)| p));
        for path in targets {
            // Removing a file in conflict resolves that, so it needs no force, as in Git. And without its
            // file there is nothing left to protect: what is staged can only be meant to go too.
            if conflicts.contains(path) || self.is_gone(path, staged.get(path))? {
                continue;
            }
            let staged_differs = head.get(path) != staged.get(path);
            let worktree_differs = dirty.contains(path);
            if options.cached {
                // The file stays, so this only loses what is staged, if that is nowhere else. (A path that is
                // only going to be added has nothing staged.)
                if staged_differs && worktree_differs && staged.contains_key(path) {
                    bail!(
                        "'{path}' has staged content different from both the file and HEAD, which would be lost\n  \
                         hint: use --force to remove it from the index anyway"
                    );
                }
            } else if staged_differs || worktree_differs {
                bail!(
                    "'{path}' has {} changes\n  hint: use --cached to keep the file, or --force to remove it anyway",
                    if staged_differs { "staged" } else { "local" }
                );
            }
        }
        Ok(())
    }

    /// Is the file of the entry `path` no longer there? A directory in its place is another thing, except
    /// for a submodule.
    fn is_gone(&self, path: &BString, entry: Option<&FlatEntry>) -> Result<bool> {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        let file = self.workdir()?.join(crate::repo::fs_path(path.as_ref())?);
        Ok(match file.symlink_metadata() {
            Ok(md) => md.is_dir() && entry.is_none_or(|e| e.kind != EntryKind::Commit),
            Err(err) => matches!(err.kind(), NotFound | NotADirectory),
        })
    }

    /// Refuse if a directory with something in it took the place of the first file to remove. That is what
    /// Git does. A directory in the place of a later file stays where it is, and only the entry goes.
    fn refuse_directory_in_place(&self, index: &State, targets: &[BString]) -> Result<()> {
        let Some(path) = targets.first() else { return Ok(()) };
        let submodule = index.entry_by_path(path.as_ref()).is_some_and(|e| e.mode == Mode::COMMIT);
        // (In a conflict, both a file and files in a directory of that name can be tracked.)
        let below = targets[1..].iter().any(|t| flat::path_is_within(t.as_ref(), path.as_ref()));
        if submodule || below || self.is_through_link(path.as_ref())? {
            return Ok(());
        }
        let place = self.workdir()?.join(crate::repo::fs_path(path.as_ref())?);
        let is_dir = place.symlink_metadata().is_ok_and(|md| md.is_dir());
        if is_dir && std::fs::read_dir(&place).is_ok_and(|mut dir| dir.next().is_some()) {
            bail!(
                "'{path}' is a directory now, which is not empty\n  \
                 hint: use --cached to remove only the file that was there, from the index"
            );
        }
        Ok(())
    }

    /// Rename a tracked file in the index and on disk (`git mv`).
    pub fn rename_path(&self, from: &BStr, to: &BStr, force: bool) -> Result<()> {
        crate::worktree::validate_worktree_path(to)?;
        let mut flat = self.flat_index()?;
        let mut marks = self.index_marks()?;
        let mut conflicts = self.index_conflicts()?;
        if let Some(path) = conflicts.paths().find(|p| flat::path_is_within(p.as_ref(), from)) {
            return Err(in_conflict(path).context(format!("cannot move '{from}'")));
        }
        // (Paths that are only going to be added have no entry.)
        let tracked = flat.iter().map(|(p, e)| (p, Some(*e))).chain(marks.intents().map(|(p, _)| (p, None)));
        let moved: Vec<(BString, Option<FlatEntry>)> =
            tracked.filter(|(p, _)| flat::path_is_within(p.as_ref(), from)).map(|(p, e)| (p.clone(), e)).collect();
        if moved.is_empty() {
            bail!("'{from}' is not tracked");
        }
        let workdir = self.workdir()?;
        let src = workdir.join(crate::repo::fs_path(from)?);
        let dst = workdir.join(crate::repo::fs_path(to)?);
        // A link in the place of a directory with tracked files is not that directory.
        if !moved.iter().any(|(p, _)| p == from) && crate::repo::is_certainly_symlink(&src) {
            bail!("'{from}' is not tracked");
        }
        let dst = if dst.is_dir() && !dst.is_symlink() {
            let name = src.file_name().context("invalid source path")?;
            dst.join(name)
        } else {
            dst
        };
        let to_rel = self.to_repo_path(workdir, &dst.to_string_lossy())?;
        if (dst.exists() || dst.is_symlink()) && !force {
            bail!("destination '{}' exists\n  hint: use --force to overwrite it", to_rel);
        }
        if src.is_dir() && !src.is_symlink() && (dst.is_file() || dst.is_symlink()) {
            // As in Git, also with `force`.
            bail!("cannot replace the file '{to_rel}' by the directory '{from}'\n  hint: move the file away first");
        }
        if to_rel != from && flat::path_is_within(to_rel.as_ref(), from) {
            bail!("cannot move '{from}' to '{to_rel}', which is inside it");
        }
        // Nothing can be below a file, here or in the index.
        for dir in flat::ancestors(&to_rel) {
            let place = workdir.join(crate::repo::fs_path(dir.as_ref())?);
            if flat.get(&dir).is_some_and(|entry| entry.kind == EntryKind::Commit) {
                bail!("cannot move '{from}' to '{to_rel}': '{dir}' is a submodule");
            }
            if flat.contains_key(&dir) || place.symlink_metadata().is_ok() && !place.is_dir() {
                bail!("cannot move '{from}' to '{to_rel}': '{dir}' is a file\n  hint: move that away first");
            }
        }
        let moves_file = moved.iter().any(|(path, _)| path == from);
        if let Some(below) =
            flat.keys().find(|p| moves_file && **p != to_rel && flat::path_is_within(p.as_ref(), to_rel.as_ref()))
        {
            bail!(
                "cannot move '{from}' to '{to_rel}', which is a directory in the index, with '{below}'\n  \
                 hint: `veyra rm --cached -r '{to_rel}'` takes it out of the index"
            );
        }
        self.before_moving(&from.to_owned(), &to_rel)?;
        self.note_writing();
        // Moving something onto a link replaces the link, except on Windows if it leads to a directory.
        if cfg!(windows) && dst.is_symlink() && src != dst {
            crate::worktree::remove_file_force(&dst).with_context(|| format!("could not replace {to_rel}"))?;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&src, &dst)
            .with_context(|| format!("could not move {} to {}", src.display(), dst.display()))?;
        for (path, entry) in moved {
            flat.remove(&path);
            let suffix = &path[from.len()..];
            let mut new_path = to_rel.clone();
            new_path.extend_from_slice(suffix);
            marks.set(new_path.clone(), marks.get(&path));
            marks.set(path, Marks::default());
            conflicts.remove(&new_path);
            match entry {
                Some(entry) => flat.insert(new_path, entry),
                None => flat.remove(&new_path),
            };
        }
        self.write_index_with_marks(&flat, &BTreeMap::new(), &marks, &conflicts)
    }
}

/// Refuse if one of the paths `written` needs the place of a file in `there` that `spec` leaves out: one of them is a
/// file where the other one needs a directory.
pub(crate) fn refuse_to_replace_left_out<'a>(
    spec: &Pathspec,
    written: impl Iterator<Item = &'a BString>,
    there: &BTreeSet<BString>,
) -> Result<()> {
    if !spec.has_exclusions() {
        return Ok(());
    }
    for path in written {
        let dir = BString::from([path.as_bytes(), b"/"].concat());
        let inside = there.range(dir.clone()..).take_while(|p| p.starts_with(dir.as_bytes())).cloned();
        let above = flat::ancestors(path).filter(|p| there.contains(p));
        if let Some(file) = inside.chain(above).find(|p| spec.leaves_out(p.as_ref())) {
            bail!(
                "'{path}' can't be there together with '{file}', which is to be left out, so nothing was changed\n  \
                 hint: leave out both"
            );
        }
    }
    Ok(())
}

/// Fail if a file in `index` has the name of a directory with others. (While a file is in conflict, that can be.)
fn refuse_invalid_index(index: &State) -> Result<()> {
    let mut last_dir: Option<&BStr> = None;
    for entry in index.entries().iter().filter(|e| e.stage_raw() == 0) {
        let path = entry.path(index);
        let dir = path.rfind_byte(b'/').map(|at| &path[..at]);
        if dir.is_none() || dir == last_dir {
            continue;
        }
        last_dir = dir;
        let is_file = |dir: &BString| index.entry_by_path_and_stage(dir.as_ref(), Stage::Unconflicted).is_some();
        if let Some(file) = flat::ancestors(&path.to_owned()).find(is_file) {
            bail!(
                "the index would have both a file '{file}' and '{path}', which needs a directory there, so it was not \
                 written\n  hint: `veyra rm --cached '{file}'` takes the file out of it"
            );
        }
    }
    Ok(())
}

/// The checksum trailer of the index file at `path` (`None` if there is no file, or it was written
/// with `index.skipHash`, which leaves the trailer zeroed).
fn on_disk_checksum(path: &std::path::Path, kind: gix::hash::Kind) -> Result<Option<ObjectId>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("could not read the index"),
    };
    let len = kind.len_in_bytes() as u64;
    if file.metadata()?.len() < len {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(len as i64)))?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf)?;
    let id = ObjectId::from_bytes_or_panic(&buf);
    Ok((!id.is_null()).then_some(id))
}

#[cfg(test)]
mod guard_tests {
    use gix::index::entry::{Flags, Stage};

    use crate::Repo;
    use crate::worktree::Pathspec;

    #[test]
    fn index_writes_refuse_to_clobber_a_concurrent_change() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        repo.add(&Pathspec::all(), false).unwrap();

        // Veyra reads the index…
        let mut stale = repo.load_index().unwrap();
        let base = stale.checksum();
        // …another program stages something in the meantime…
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        repo.add(&Pathspec::all(), false).unwrap();
        // …so writing the stale copy back must fail, and b.txt stays staged.
        let err = repo.write_index_checked(&mut stale, base).unwrap_err().to_string();
        assert!(err.contains("changed by another program"), "{err}");
        assert!(repo.flat_index().unwrap().contains_key(&gix::bstr::BString::from("b.txt")));

        // With the current base, the write goes through.
        let mut fresh = repo.load_index().unwrap();
        let base = fresh.checksum();
        repo.write_index_checked(&mut fresh, base).unwrap();
    }

    /// The last line of defence, whatever command made the index: Git can't make a tree from this.
    #[test]
    fn an_index_with_a_file_and_a_directory_of_one_name_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        for path in ["a/b/c", "a/b/d", "a-b", "a.b", "d", "d.x/y"] {
            std::fs::create_dir_all(dir.path().join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.path().join(path), "x").unwrap();
        }
        repo.add(&Pathspec::all(), false).unwrap();
        let write = |file: &str, stage: Flags| {
            let mut index = repo.load_index().unwrap();
            let base = index.checksum();
            let entry = index.entries()[0].clone();
            index.dangerously_push_entry(entry.stat, entry.id, stage, entry.mode, file.into());
            index.sort_entries();
            let before = repo.flat_index().unwrap();
            repo.write_index_checked(&mut index, base).inspect_err(|_| {
                assert_eq!(repo.flat_index().unwrap(), before);
            })
        };
        for (file, why) in [("a", "'a' and 'a/b/c'"), ("a/b", "'a/b' and 'a/b/c'"), ("d/x/y", "'d' and 'd/x/y'")] {
            let err = write(file, Flags::empty()).unwrap_err().to_string();
            assert!(err.contains(why), "{err}");
        }
        // Beside what is in conflict, that is how Git says it.
        write("a/b", Flags::from_stage(Stage::Ours)).unwrap();
        write("a/b/e", Flags::empty()).unwrap();
        write("d.x/z", Flags::empty()).unwrap();
    }
}
