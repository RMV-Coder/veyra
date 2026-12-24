//! Saving files that a command is about to overwrite or delete.
//!
//! The checkpoint that is taken before a command has the tracked and untracked files. It doesn't have ignored files,
//! those that match `veyra.checkpointExclude`, and those over `veyra.checkpointMaxFileSize`: there can be very many, or
//! they can be very large, and a command hardly ever touches one. When one does, that file (and no other) is saved
//! first. One that can't be saved is only lost if losing it is what the command is for; otherwise the command fails
//! before it changes anything.
//!
//! All writing to the working tree goes through [`Repo::write_worktree_with`], which asks [`Repo::before_overwriting`]
//! first. Commands that take several steps, or that may lose files, ask it themselves before the first step.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::{Result, bail};
use gix::bstr::{BStr, BString};
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::flat::{self, FlatEntry, FlatTree};
use crate::objects::BlobBatch;
use crate::sparse::Sparse;
use crate::worktree::{SnapshotOptions, has_link_above, validate_worktree_path};

/// Files larger than this are not saved when they are overwritten, unless `veyra.checkpointMaxFileSize` is larger still.
/// (They would have to fit into memory. Git's `core.bigFileThreshold` is the same.)
pub const MAX_SAVED_FILE: u64 = 512 * 1024 * 1024;

/// What to do about a file that is about to be overwritten or deleted, but can't be saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    /// Fail. Losing it would be a side effect.
    Refuse,
    /// The command is there to discard the changes of tracked files. Fail for any other.
    Tracked,
    /// The user said so. [`Repo::lost_files`] has the names.
    Allow,
    /// The file is moved, not lost.
    Moved,
}

/// What was in a file before it was overwritten or deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Before {
    /// What the checkpoint says, which may be that there was no file.
    AsInCheckpoint,
    /// This, which is saved now.
    Saved(FlatEntry),
    /// Something that wasn't saved.
    Lost,
    /// Something that wasn't saved, but is now somewhere else.
    Moved,
}

/// The files that a command overwrote, deleted or made.
#[derive(Debug, Default)]
pub struct Overwritten {
    pub paths: BTreeMap<BString, Before>,
    /// The new names of files that were moved, with the old ones.
    pub moved_to: BTreeMap<BString, BString>,
}

/// What a checkpoint has, and what happened since.
#[derive(Debug)]
pub(crate) struct Saving {
    checkpoint: Arc<FlatTree>,
    /// The files that differ from what `checkpoint` says.
    not_in_it: BTreeSet<BString>,
    options: SnapshotOptions,
    done: Overwritten,
    /// Something was written to the working tree.
    pub(crate) started: bool,
}

/// Files that would be lost.
#[derive(Debug)]
pub struct Unsaved {
    pub paths: Vec<BString>,
    /// The command has a `--force` for that.
    pub can_force: bool,
}

impl std::fmt::Display for Unsaved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "these files would be overwritten or deleted, and `veyra undo` couldn't restore them, because {WHY_NOT}:{}\n  \
             hint: move them away first{}",
            list(&self.paths),
            if self.can_force { ", or pass --force to lose what is in them" } else { "" }
        )
    }
}

impl std::error::Error for Unsaved {}

/// Why a file can't be saved.
pub const WHY_NOT: &str = "they are excluded from checkpoints (veyra.checkpointExclude) or too large";

/// The paths, each on a line of its own.
pub fn list(paths: &[BString]) -> String {
    let mut out: String = paths.iter().take(20).map(|p| format!("\n    {p}")).collect();
    if paths.len() > 20 {
        out.push_str(&format!("\n    … and {} more", paths.len() - 20));
    }
    out
}

/// Looks up paths in a tree. Where upper and lower case are the same, a file may be there in another spelling.
pub struct Spellings<'t> {
    tree: &'t FlatTree,
    ignore_case: bool,
    lower: OnceCell<HashMap<Vec<u8>, &'t BString>>,
}

impl<'t> Spellings<'t> {
    pub fn of(repo: &Repo, tree: &'t FlatTree) -> Result<Self> {
        Ok(Spellings { tree, ignore_case: repo.git.filesystem_options()?.ignore_case, lower: OnceCell::new() })
    }

    /// The path in the tree that is the same file as `path`.
    pub fn find(&self, path: &BString) -> Option<&'t BString> {
        if let Some((path, _)) = self.tree.get_key_value(path) {
            return Some(path);
        }
        if !self.ignore_case {
            return None;
        }
        let lower = self.lower.get_or_init(|| self.tree.keys().map(|p| (p.to_ascii_lowercase(), p)).collect());
        lower.get(&path.to_ascii_lowercase()).copied()
    }
}

/// What is in the way of changes to the working tree.
struct InTheWay {
    /// Files that will be overwritten or deleted, and that the checkpoint doesn't have as they are.
    files: BTreeSet<BString>,
    /// A directory where a file is to be written, and a file in it that is to stay.
    directory: Option<(BString, BString)>,
}

impl Repo {
    fn saving(&self) -> std::sync::MutexGuard<'_, Option<Saving>> {
        self.saving.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// From now on, save the files that get overwritten or deleted and that `checkpoint` doesn't have as they are:
    /// those that are not in it or that are `not_in_it`.
    pub fn start_saving(&self, checkpoint: Arc<FlatTree>, not_in_it: BTreeSet<BString>, options: SnapshotOptions) {
        *self.saving() = Some(Saving { checkpoint, not_in_it, options, done: Overwritten::default(), started: false });
    }

    /// The end of [`Self::start_saving`]: what happened to the working tree in between.
    pub fn finish_saving(&self) -> Overwritten {
        self.saving().take().map(|s| s.done).unwrap_or_default()
    }

    /// Was anything written to the working tree since [`Self::start_saving`]?
    pub fn has_written_files(&self) -> bool {
        self.saving().as_ref().is_some_and(|s| s.started)
    }

    pub(crate) fn note_writing(&self) {
        if let Some(saving) = self.saving().as_mut() {
            saving.started = true;
        }
    }

    /// The files that were overwritten or deleted since [`Self::start_saving`] without being saved.
    pub fn lost_files(&self) -> Vec<BString> {
        let saving = self.saving();
        let Some(saving) = saving.as_ref() else { return Vec::new() };
        saving.done.paths.iter().filter(|(_, b)| **b == Before::Lost).map(|(p, _)| p.clone()).collect()
    }

    /// `changes` will be made in the working tree, like by [`Self::write_worktree_with`]. Save what is overwritten or
    /// deleted, or do what `loss` says about what can't be saved. If this fails, nothing was changed.
    pub fn before_overwriting(
        &self,
        changes: &[(BString, Option<FlatEntry>)],
        sparse: Option<&Sparse>,
        loss: Loss,
    ) -> Result<()> {
        for (path, _) in changes {
            validate_worktree_path(path.as_ref())?;
        }
        let mut guard = self.saving();
        let in_the_way = self.in_the_way(guard.as_ref(), changes, sparse)?;
        if let Some((directory, file)) = in_the_way.directory {
            bail!(
                "cannot replace the directory '{directory}' by a file: '{file}' is in it\n  hint: move it away first"
            );
        }
        let (saved, lost) = self.save(guard.as_ref(), &in_the_way.files, loss)?;
        if let Some(saving) = guard.as_mut() {
            for (path, _) in changes {
                saving.done.paths.entry(path.clone()).or_insert(Before::AsInCheckpoint);
            }
            saving.done.paths.extend(saved.into_iter().map(|(p, e)| (p, Before::Saved(e))));
            let instead = if loss == Loss::Moved { Before::Moved } else { Before::Lost };
            saving.done.paths.extend(lost.into_iter().map(|p| (p, instead)));
        }
        Ok(())
    }

    /// The file `path` is about to be written by other means.
    pub fn before_writing_file(&self, path: &BString) -> Result<()> {
        let any = FlatEntry::new(EntryKind::Blob, gix::ObjectId::null(self.object_hash()));
        self.before_overwriting(&[(path.clone(), Some(any))], None, Loss::Refuse)?;
        self.note_writing();
        Ok(())
    }

    /// Fail if writing the files `paths`, in any number of steps, would lose files that can't be saved.
    pub fn refuse_to_lose<'p>(&self, paths: impl Iterator<Item = &'p BString>) -> Result<()> {
        // Which version is written makes no difference.
        let any = FlatEntry::new(EntryKind::Blob, gix::ObjectId::null(self.object_hash()));
        let changes: Vec<_> = paths.map(|p| (p.clone(), Some(any))).collect();
        let sparse = self.sparse()?;
        let guard = self.saving();
        // (If a directory is in the way, that may be over when it matters.)
        let files = self.in_the_way(guard.as_ref(), &changes, sparse.as_ref())?.files;
        let lost = self.unsaveable(guard.as_ref(), &files)?.1;
        if lost.is_empty() { Ok(()) } else { Err(Unsaved { paths: lost, can_force: false }.into()) }
    }

    /// Those of the files `paths` that couldn't be saved if they were overwritten now.
    pub fn would_lose(&self, paths: &[BString]) -> Result<Vec<BString>> {
        let changes: Vec<_> = paths.iter().map(|p| (p.clone(), None)).collect();
        let guard = self.saving();
        let files = self.in_the_way(guard.as_ref(), &changes, None)?.files;
        Ok(self.unsaveable(guard.as_ref(), &files)?.1)
    }

    /// The files that `changes` would overwrite or delete and that aren't in the checkpoint as they are, or anywhere
    /// else in the repository.
    pub(crate) fn not_in_checkpoint(&self, changes: &[(BString, Option<FlatEntry>)]) -> Result<Vec<BString>> {
        let guard = self.saving();
        let files = self.in_the_way(guard.as_ref(), changes, None)?.files;
        let there = self.entries_on_disk(files.iter(), false)?;
        let is_known = |p: &&BString| there.get(*p).is_some_and(|e| !e.id.is_null() && self.git.has_object(e.id));
        Ok(files.iter().filter(|p| !is_known(p)).cloned().collect())
    }

    /// The files at `paths` as they are on disk: not directories, and nothing beyond links. With `store`, their
    /// contents are saved, too. The id is null for a file that is larger than any that would be saved.
    pub fn entries_on_disk<'p>(&self, paths: impl Iterator<Item = &'p BString>, store: bool) -> Result<FlatTree> {
        let mut out = FlatTree::new();
        let mut paths = paths.peekable();
        if paths.peek().is_none() {
            return Ok(out);
        }
        let workdir = self.workdir()?;
        let index = self.load_index()?;
        let staged = flat::flat_from_index_state(&index);
        let (mut pipeline, _) = self.git.filter_pipeline(None)?;
        let mut batch = BlobBatch::new(self);
        for path in paths {
            let file = workdir.join(crate::repo::fs_path(path.as_ref())?);
            let Ok(md) = file.symlink_metadata() else { continue };
            if md.is_dir() || has_link_above(workdir, &file) {
                continue;
            }
            let previous = staged.get(path).map(|e| e.kind);
            if md.len() > MAX_SAVED_FILE {
                let id = gix::ObjectId::null(self.object_hash());
                out.insert(path.clone(), FlatEntry::new(previous.unwrap_or(EntryKind::Blob), id));
                continue;
            }
            let batch = if store { Some(&mut batch) } else { None };
            if let Some((entry, _)) = self.hash_worktree_file(&mut pipeline, &index, path.as_ref(), previous, batch)? {
                out.insert(path.clone(), entry);
            }
        }
        batch.finish()?;
        Ok(out)
    }

    /// Find what would be lost if the checkpoint were all there is.
    fn in_the_way(
        &self,
        saving: Option<&Saving>,
        changes: &[(BString, Option<FlatEntry>)],
        sparse: Option<&Sparse>,
    ) -> Result<InTheWay> {
        let workdir = self.workdir()?;
        let (mut files, mut directory) = (BTreeSet::new(), None);
        // Without a checkpoint, tracked files are the business of who overwrites them.
        let tracked = OnceCell::new();
        let checkpoint = || -> Result<&FlatTree> {
            Ok(match saving {
                Some(saving) => &saving.checkpoint,
                None if tracked.get().is_some() => tracked.get().expect("just seen"),
                None => {
                    let tree = self.flat_index()?;
                    tracked.get_or_init(|| tree)
                }
            })
        };
        let spellings = OnceCell::new();
        let deleted = OnceCell::new();
        let find = |path: &BString| -> Result<Option<BString>> {
            if spellings.get().is_none() {
                let _ = spellings.set(Spellings::of(self, checkpoint()?)?);
            }
            Ok(spellings.get().and_then(|s| s.find(path)).cloned())
        };
        // `path` is on disk. In the checkpoint it may have another spelling.
        let mut overwritten = |path: BString| -> Result<()> {
            let path = find(&path)?.unwrap_or(path);
            let is_saved = match saving {
                Some(s) => {
                    s.done.paths.contains_key(&path)
                        || (s.checkpoint.contains_key(&path) && !s.not_in_it.contains(&path))
                }
                None => checkpoint()?.contains_key(&path),
            };
            if !is_saved {
                files.insert(path);
            }
            Ok(())
        };
        let mut directories: BTreeSet<BString> = BTreeSet::new();
        for (path, entry) in changes {
            let is_written = entry.is_some_and(|e| !matches!(e.kind, EntryKind::Commit | EntryKind::Tree));
            if let Some(saving) = saving
                && (saving.done.paths.contains_key(path)
                    || (saving.checkpoint.contains_key(path) && !saving.not_in_it.contains(path)))
            {
                continue; // The usual case, which needs no look at the disk.
            }
            if entry.is_some() && sparse.is_some_and(|s| !s.includes(path.as_ref())) {
                continue;
            }
            let mut parents: Vec<BString> = flat::ancestors(path).collect();
            parents.reverse();
            let mut is_reachable = true;
            for parent in parents {
                if directories.contains(&parent) {
                    continue;
                }
                let full = workdir.join(crate::repo::fs_path(parent.as_ref())?);
                match full.symlink_metadata() {
                    Ok(md) if md.is_dir() => {
                        directories.insert(parent);
                        continue;
                    }
                    // Nothing is deleted below a link, or below a file.
                    Ok(md) if entry.is_some() => {
                        if md.is_symlink() && !crate::repo::is_certainly_symlink(&full) {
                            bail!("cannot write below {}: a link or junction is in the way", full.display());
                        }
                        overwritten(parent)?;
                    }
                    _ => {}
                }
                is_reachable = false;
                break;
            }
            if !is_reachable {
                continue;
            }
            let full = workdir.join(crate::repo::fs_path(path.as_ref())?);
            match full.symlink_metadata() {
                Ok(md) if !md.is_dir() => overwritten(path.clone())?,
                Ok(_) if is_written && directory.is_none() => {
                    let deleted: &BTreeSet<Vec<u8>> = deleted.get_or_init(|| {
                        let deleted = changes.iter().filter(|(_, e)| e.is_none());
                        deleted.map(|(p, _)| p.to_ascii_lowercase()).collect()
                    });
                    let mut below = Vec::new();
                    crate::checkout::files_below(workdir, path, &mut below)?;
                    let ignore_case = self.git.filesystem_options()?.ignore_case;
                    let stays = |f: &BString| {
                        !deleted.contains(&f.to_ascii_lowercase())
                            || (!ignore_case && !changes.iter().any(|(p, e)| e.is_none() && p == f))
                    };
                    if let Some(file) = below.into_iter().find(stays) {
                        directory = Some((path.clone(), file));
                    }
                }
                _ => {}
            }
        }
        Ok(InTheWay { files, directory })
    }

    /// Which of `files` are saved already, because the repository has what is in them, and which can't be saved.
    fn unsaveable(&self, saving: Option<&Saving>, files: &BTreeSet<BString>) -> Result<(FlatTree, Vec<BString>)> {
        let workdir = self.workdir()?;
        let mut suspects = Vec::new();
        for path in files {
            let size = workdir.join(crate::repo::fs_path(path.as_ref())?).symlink_metadata().map_or(0, |md| md.len());
            // Without a checkpoint there is no record of what was saved.
            if size > MAX_SAVED_FILE || saving.is_none_or(|s| s.options.excludes(path.as_ref())) {
                suspects.push(path);
            }
        }
        let there = self.entries_on_disk(suspects.iter().copied(), false)?;
        let mut known = FlatTree::new();
        let mut lost = Vec::new();
        for path in suspects {
            match there.get(path) {
                Some(entry) if !entry.id.is_null() && self.git.has_object(entry.id) => {
                    known.insert(path.clone(), *entry);
                }
                _ => lost.push(path.clone()),
            }
        }
        Ok((known, lost))
    }

    /// Save `files`. Returns what is saved and what isn't, or fails if that isn't all right.
    fn save(&self, saving: Option<&Saving>, files: &BTreeSet<BString>, loss: Loss) -> Result<(FlatTree, Vec<BString>)> {
        if files.is_empty() {
            return Ok(Default::default());
        }
        let (mut saved, lost) = self.unsaveable(saving, files)?;
        let refused = match loss {
            Loss::Refuse => lost.clone(),
            Loss::Tracked => {
                let index = self.load_index()?;
                let tracked: BTreeSet<&BStr> = index.entries().iter().map(|e| e.path(&index)).collect();
                lost.iter().filter(|p| !tracked.contains::<BStr>(p.as_ref())).cloned().collect()
            }
            Loss::Allow | Loss::Moved => Vec::new(),
        };
        if !refused.is_empty() {
            return Err(Unsaved { paths: refused, can_force: false }.into());
        }
        let rest = files.iter().filter(|p| !saved.contains_key(*p) && !lost.contains(p));
        let rest = self.entries_on_disk(rest, saving.is_some())?;
        saved.extend(rest);
        Ok((saved, lost))
    }

    /// A tracked directory or file was moved, with everything in it. Call this before it is.
    pub(crate) fn before_moving(&self, from: &BString, to: &BString) -> Result<()> {
        let workdir = self.workdir()?;
        let source = workdir.join(crate::repo::fs_path(from.as_ref())?);
        let mut files = Vec::new();
        if source.symlink_metadata().is_ok_and(|md| md.is_dir()) {
            crate::checkout::files_below(workdir, from, &mut files)?;
            // There may be very many ignored files. They stay where they are moved to.
            if let Some(saving) = self.saving().as_ref() {
                files.retain(|f| saving.checkpoint.contains_key(f) || saving.not_in_it.contains(f));
            }
        } else {
            files.push(from.clone());
        }
        let new_name = |file: &BString| -> BString { [to.as_slice(), &file[from.len()..]].concat().into() };
        let written = FlatEntry::new(EntryKind::Blob, gix::ObjectId::null(self.object_hash()));
        let targets: Vec<_> = files.iter().map(|f| (new_name(f), Some(written))).collect();
        // A file under the new name is overwritten, unless that is only the same name in other letters.
        let target = workdir.join(crate::repo::fs_path(to.as_ref())?);
        if !from.eq_ignore_ascii_case(to) && target.symlink_metadata().is_ok_and(|md| !md.is_dir()) {
            self.before_overwriting(&[(to.clone(), None)], None, Loss::Allow)?;
        }
        let sources: Vec<_> = files.iter().map(|f| (f.clone(), None)).collect();
        self.before_overwriting(&sources, None, Loss::Moved)?;
        if let Some(saving) = self.saving().as_mut() {
            for ((path, _), file) in targets.into_iter().zip(files) {
                saving.done.paths.entry(path.clone()).or_insert(Before::AsInCheckpoint);
                saving.done.moved_to.insert(path, file);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(paths: &[&str]) -> FlatTree {
        let entry = FlatEntry::new(EntryKind::Blob, gix::ObjectId::null(gix::hash::Kind::Sha1));
        paths.iter().map(|p| (BString::from(*p), entry)).collect()
    }

    #[test]
    fn a_file_is_found_in_another_spelling_only_where_case_is_ignored() {
        let tree = tree(&["Readme", "d/a"]);
        for (ignore_case, path, expected) in [
            (true, "Readme", Some("Readme")),
            (true, "README", Some("Readme")),
            (true, "D/A", Some("d/a")),
            (true, "d", None),
            (false, "Readme", Some("Readme")),
            (false, "README", None),
        ] {
            let names = Spellings { tree: &tree, ignore_case, lower: OnceCell::new() };
            assert_eq!(names.find(&path.into()), expected.map(BString::from).as_ref(), "{ignore_case} {path}");
        }
    }

    #[test]
    fn a_long_list_of_files_is_cut_short() {
        let paths: Vec<BString> = (0..23).map(|i| format!("f{i}").into()).collect();
        assert_eq!(list(&paths[..2]), "\n    f0\n    f1");
        let all = list(&paths);
        assert!(all.contains("\n    f19\n    … and 3 more") && !all.contains("f20"), "{all}");
    }

    #[test]
    fn force_is_only_suggested_where_there_is_one() {
        let text = |can_force| Unsaved { paths: vec!["a".into()], can_force }.to_string();
        assert!(text(true).contains("--force") && !text(false).contains("--force"));
        assert!(text(false).contains("\n    a\n"));
    }
}
