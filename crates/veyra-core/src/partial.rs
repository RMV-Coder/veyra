//! Committing chosen files, whatever else is staged: `commit <paths>`.
//!
//! Such a commit is made from an index file of its own, as in Git: it has what the chosen files hold now, and for all
//! others what the last commit has. Hooks and checks look at that one, so they see what is committed. The real index
//! gets the chosen files too, and everything else that is staged there stays.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::{Result, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};
use gix::fs::Capabilities;
use gix::index::entry::Stat;
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::commit::CommitRequest;
use crate::conflicts::IndexConflicts;
use crate::flat::{self, FlatEntry, FlatTree};
use crate::marks::IndexMarks;
use crate::objects::BlobBatch;
use crate::pick::{PickKind, remove_if_exists};
use crate::worktree::{Pathspec, adjust_kind};

/// What [`Repo::partial_commit`] prepared. Its index file is deleted with it.
pub struct PartialCommit {
    /// The repository with the index to commit from.
    pub repo: Repo,
    /// What the chosen files hold for which the real index has something else. `None`: they are gone.
    chosen: BTreeMap<BString, Option<(FlatEntry, Stat)>>,
}

impl PartialCommit {
    /// Commit, and stage the chosen files in the index of `real` as they were found. If this fails, that index may have
    /// them already.
    ///
    /// A revert that stopped is over then, as in Git: the message was for this commit. What else it changed stays.
    pub fn commit(&self, real: &Repo, request: &CommitRequest) -> Result<ObjectId> {
        // (In this order, a locked index can't leave a commit behind without its files in the index.)
        if !self.chosen.is_empty() {
            real.stage_as_found(&self.chosen)?;
        }
        let id = self.repo.commit(request)?;
        remove_if_exists(&real.git_dir().join(PickKind::Revert.state_file()))?;
        Ok(id)
    }
}

impl Drop for PartialCommit {
    fn drop(&mut self) {
        // (If that fails, the file is in nobody's way: its name has the number of this process.)
        let _ = remove_if_exists(&self.repo.index_path());
    }
}

impl Repo {
    /// Get ready to commit what the files that `spec` selects hold now, and nothing else. The index stays as it is.
    ///
    /// `spec` selects files that the index or the last commit has, also those that are only going to be added, in
    /// conflict or assumed unchanged. What has the skip-worktree mark is left alone. An argument that selects nothing
    /// is an error.
    pub fn partial_commit(&self, spec: &Pathspec) -> Result<PartialCommit> {
        let changes = self.worktree_changes()?;
        let index = self.load_index()?;
        let staged = flat::flat_from_index_state(&index);
        let conflicts = IndexConflicts::of(&index);
        let marks = IndexMarks::of(&index);
        let mut next = self.flat_head()?;

        let intended = marks.intents().map(|(path, _)| path);
        let known = next.keys().chain(staged.keys()).chain(conflicts.paths()).chain(intended);
        let known: BTreeSet<BString> = known.cloned().collect();
        self.refuse_unknown_paths(spec, &known)?;

        let changed: HashSet<&BString> =
            changes.modified.iter().chain(&changes.deleted).chain(&changes.conflicted).collect();
        let caps = self.git.filesystem_options()?;
        let (mut pipeline, _) = self.git.filter_pipeline(None)?;
        let mut batch = BlobBatch::new(self);
        let mut chosen = BTreeMap::new();
        for path in known.iter().filter(|path| spec.matches(path.as_ref())) {
            let marks = marks.get(path);
            if marks.skip_worktree {
                continue;
            }
            let entry = staged.get(path).copied();
            let found = match entry.filter(|_| !changed.contains(path) && !marks.assume_unchanged) {
                // (Changed submodules aren't among the changes.)
                Some(entry) if entry.kind == EntryKind::Commit => {
                    Some((self.submodule_as_found(path, entry)?, Stat::default()))
                }
                Some(entry) => Some((entry, Stat::default())),
                None => {
                    let kind = entry.map(|e| e.kind);
                    self.hash_worktree_file(&mut pipeline, &index, path.as_ref(), kind, Some(&mut batch))?
                }
            };
            match found {
                Some((now, _)) => {
                    let kind = adjust_kind(next.get(path).map(|e| e.kind), on_disk(now.kind, &caps), &caps);
                    put(&mut next, path, FlatEntry { kind, ..now });
                }
                None => _ = next.remove(path),
            }
            if found.is_none() || found.map(|(now, _)| now) != entry {
                chosen.insert(path.clone(), found);
            }
        }
        batch.finish()?;

        let marks = self.marks_of(&index)?.carried(&staged, &next).without_intents(|_| true);
        let stats: BTreeMap<_, _> =
            chosen.iter().filter_map(|(path, found)| Some((path.clone(), (*found)?.1))).collect();
        let file = self.git_dir().join(format!("next-index-{}.lock", std::process::id()));
        // (Left behind by an earlier process with this number.)
        remove_if_exists(&file)?;
        let out = PartialCommit { repo: self.with_index_file(file), chosen };
        out.repo.write_new_index(&index, &next, &stats, &marks, &IndexConflicts::default())?;
        Ok(out)
    }

    /// Fail if an argument of `spec` selects none of the paths in `known`.
    fn refuse_unknown_paths(&self, spec: &Pathspec, known: &BTreeSet<BString>) -> Result<()> {
        let workdir = self.workdir()?;
        for arg in &spec.args {
            // (The top directory is everything, even if that is nothing. What `:!path` leaves out is known all the same.)
            if arg.path.is_empty() || known.iter().any(|path| arg.matches(path.as_ref())) {
                continue;
            }
            let is_there = |file: std::path::PathBuf| workdir.join(file).symlink_metadata().is_ok();
            let hint = match !arg.is_wildcard() && crate::repo::fs_path(arg.path.as_ref()).is_ok_and(is_there) {
                true => format!("\n  hint: it is new, so `veyra add {}` first", arg.text),
                false => String::new(),
            };
            bail!("pathspec '{}' did not match any tracked file, so nothing was committed{hint}", arg.text);
        }
        Ok(())
    }

    /// The submodule `entry` at `path` with the commit that is checked out there. It stays as it is if there is none.
    fn submodule_as_found(&self, path: &BString, entry: FlatEntry) -> Result<FlatEntry> {
        // (What is behind a link is something else.)
        let place = self.submodule_place(&path.to_str_lossy()).ok();
        let head = place.and_then(|place| crate::submodules::submodule_head(&place));
        Ok(head.map_or(entry, |id| FlatEntry { id, ..entry }))
    }
}

/// `kind` as a file system has it that can't tell links or executable files from others.
fn on_disk(kind: EntryKind, caps: &Capabilities) -> EntryKind {
    match kind {
        EntryKind::BlobExecutable if !caps.executable_bit => EntryKind::Blob,
        EntryKind::Link if !caps.symlink => EntryKind::Blob,
        kind => kind,
    }
}

/// Put `entry` at `path` in place of what can't be there with it: files below it, and one where it needs a directory.
fn put(tree: &mut FlatTree, path: &BString, entry: FlatEntry) {
    let mut dir = path.clone();
    dir.push(b'/');
    let below = tree.range(dir.clone()..).map(|(path, _)| path).take_while(|path| path.starts_with(&dir)).cloned();
    for path in below.chain(flat::ancestors(path)).collect::<Vec<_>>() {
        tree.remove(&path);
    }
    tree.insert(path.clone(), entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_takes_the_place_of_a_directory_and_the_other_way_round() {
        let entry = FlatEntry::new(EntryKind::Blob, gix::ObjectId::empty_blob(gix::hash::Kind::Sha1));
        let after = |paths: &[&str], path: &str| -> Vec<String> {
            let mut tree: FlatTree = paths.iter().map(|p| (BString::from(*p), entry)).collect();
            put(&mut tree, &path.into(), entry);
            tree.keys().map(|p| p.to_string()).collect()
        };
        assert_eq!(after(&["a", "d-e", "d/x", "d/y/z", "d0"], "d"), ["a", "d", "d-e", "d0"]);
        assert_eq!(after(&["a", "d", "e"], "d/x/y"), ["a", "d/x/y", "e"]);
        assert_eq!(after(&["a", "d/x"], "d/y"), ["a", "d/x", "d/y"]);
        assert_eq!(after(&["a"], "a"), ["a"]);
    }

    #[test]
    fn the_index_to_commit_from_is_another_file_that_goes_away() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), Some("main")).unwrap();
        let config = repo.config_path(crate::config::Scope::Local).unwrap();
        for (key, value) in [("user.name", "Test User"), ("user.email", "test@example.com")] {
            crate::config::set_in_file(&config, key, value).unwrap();
        }
        repo.reload().unwrap();
        for file in ["a", "b"] {
            std::fs::write(dir.path().join(file), file).unwrap();
        }
        repo.add(&Pathspec::all(), false).unwrap();
        let staged = repo.flat_index().unwrap();
        std::fs::write(dir.path().join("a"), "edited").unwrap();

        let a = Pathspec::new(&repo, dir.path(), &["a".into()]).unwrap();
        let partial = repo.partial_commit(&a).unwrap();
        let file = partial.repo.index_path();
        assert!(file.exists() && file != repo.index_path());
        let next = partial.repo.flat_index().unwrap();
        assert_eq!(next.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(repo.flat_index().unwrap(), staged);
        // Compared with that index, `a` is unchanged and `b` is new.
        let changes = partial.repo.worktree_changes().unwrap();
        assert_eq!((changes.modified.len(), changes.untracked), (0, vec!["b".into()]));

        let id = partial.commit(&repo, &CommitRequest { message: "a\n".into(), ..Default::default() }).unwrap();
        assert_eq!((repo.head_commit_id().unwrap(), repo.flat_from_commit(id).unwrap()), (Some(id), next.clone()));
        let after: Vec<_> = repo.flat_index().unwrap().into_values().collect();
        let expected = [next.values().next().unwrap(), staged.values().nth(1).unwrap()];
        assert_eq!(after.iter().collect::<Vec<_>>(), expected);
        drop(partial);
        assert!(!file.exists());
    }
}
