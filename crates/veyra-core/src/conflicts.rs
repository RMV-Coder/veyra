//! Files in conflict: those for which a stopped merge (or cherry-pick, stash, …) left up to three
//! versions in the index instead of one entry.
//!
//! [`FlatTree`]s don't have them. An index that is built from one without its conflicts looks as if the
//! files were deleted, and a commit then does delete them. So whatever builds an index from a [`FlatTree`]
//! has to say which conflicts it keeps, and what can't keep them has to refuse
//! ([`Repo::refuse_conflicts`]) or be meant to end the merge. For the same reason, what compares the index
//! with a commit uses [`Repo::flat_staged`].

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::BString;
use gix::index::State;
use gix::index::entry::{Flags, Mode, Stage, Stat};

use crate::Repo;
use crate::flat::{self, FlatTree};

/// One version of a file in conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictVersion {
    pub stage: Stage,
    pub mode: Mode,
    pub id: ObjectId,
}

/// The files in conflict in an index, with their versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexConflicts(BTreeMap<BString, Vec<ConflictVersion>>);

impl IndexConflicts {
    pub fn of(index: &State) -> IndexConflicts {
        let mut out = IndexConflicts::default();
        for entry in index.entries().iter().filter(|e| e.stage_raw() != 0) {
            let version = ConflictVersion { stage: entry.stage(), mode: entry.mode, id: entry.id };
            out.0.entry(entry.path(index).to_owned()).or_default().push(version);
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &BString> {
        self.0.keys()
    }

    pub fn contains(&self, path: &BString) -> bool {
        self.0.contains_key(path)
    }

    /// Is `path` in conflict, and a symbolic link in one of the versions?
    pub fn is_link(&self, path: &BString) -> bool {
        self.0.get(path).is_some_and(|versions| versions.iter().any(|v| v.mode == Mode::SYMLINK))
    }

    /// Forget the conflict in `path`, if there is one.
    pub fn remove(&mut self, path: &BString) {
        self.0.remove(path);
    }

    fn set(&mut self, path: BString, versions: Option<Vec<ConflictVersion>>) {
        match versions {
            Some(versions) => self.0.insert(path, versions),
            None => self.0.remove(&path),
        };
    }

    /// Add the versions of the files that `flat` has no entry for to `state`, which must be sorted after.
    pub(crate) fn push_beside(&self, flat: &FlatTree, state: &mut State) {
        for (path, versions) in self.0.iter().filter(|(p, _)| !flat.contains_key(*p)) {
            for v in versions {
                state.dangerously_push_entry(Stat::default(), v.id, Flags::from_stage(v.stage), v.mode, path.as_ref());
            }
        }
    }
}

/// The content of an index: its entries and conflicts. (Its marks are in [`crate::marks::IndexMarks`].)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexContent {
    pub entries: FlatTree,
    pub conflicts: IndexConflicts,
}

impl IndexContent {
    /// The paths for which `new` has something else, with what became of them: `A`dded, `M`odified (also a
    /// conflict that was resolved), `D`eleted, or `U`nmerged for a file that is in conflict then.
    pub fn changes_to(&self, new: &IndexContent) -> BTreeMap<BString, char> {
        let mut out: BTreeMap<BString, char> = flat::diff(&self.entries, &new.entries)
            .into_iter()
            .map(|change| (change.path.clone(), change.status_letter()))
            .collect();
        for path in self.conflicts.paths().chain(new.conflicts.paths()) {
            let conflict = new.conflicts.0.get(path);
            if conflict == self.conflicts.0.get(path) {
                continue;
            }
            let resolved = if new.entries.contains_key(path) { 'M' } else { 'D' };
            out.insert(path.clone(), if conflict.is_some() { 'U' } else { resolved });
        }
        out
    }
}

/// The result of [`three_way`].
#[derive(Debug, Default)]
pub struct IndexThreeWay {
    /// The new value of `current` after applying the change.
    pub result: IndexContent,
    /// Paths that changed again after `from → to` and therefore were not touched.
    pub blocked: Vec<BString>,
    /// Paths that were actually changed in `current`.
    pub applied: BTreeSet<BString>,
}

/// [`flat::three_way`] for the content of an index: a file may get in conflict by the change, or stop being
/// in conflict.
pub fn three_way(from: &IndexContent, to: &IndexContent, current: &IndexContent, force: bool) -> IndexThreeWay {
    fn at<'a>(index: &'a IndexContent, path: &BString) -> (Option<flat::FlatEntry>, Option<&'a Vec<ConflictVersion>>) {
        (index.entries.get(path).copied(), index.conflicts.0.get(path))
    }
    let mut paths: BTreeSet<BString> =
        flat::diff(&from.entries, &to.entries).into_iter().map(|change| change.path).collect();
    paths.extend(from.conflicts.paths().chain(to.conflicts.paths()).cloned());
    let mut out = IndexThreeWay { result: current.clone(), ..Default::default() };
    for path in paths {
        let (old, new, now) = (at(from, &path), at(to, &path), at(current, &path));
        if old == new || now == new {
            continue;
        }
        if now != old && !force {
            out.blocked.push(path);
            continue;
        }
        match new.0 {
            Some(entry) => out.result.entries.insert(path.clone(), entry),
            None => out.result.entries.remove(&path),
        };
        out.result.conflicts.set(path.clone(), new.1.cloned());
        out.applied.insert(path);
    }
    out
}

impl Repo {
    /// The files in conflict in the current index.
    pub fn index_conflicts(&self) -> Result<IndexConflicts> {
        Ok(IndexConflicts::of(&*self.load_index()?))
    }

    /// The content of an index file to save for later: the file that `index` was just loaded from as it is, but
    /// with all entries. (A split index has most of them in another file, which Git deletes some time.)
    pub fn index_to_save(&self, index: &gix::index::File) -> Result<Vec<u8>> {
        let bytes = std::fs::read(self.index_path()).context("could not read the index file")?;
        let is_whole = self
            .parse_saved_index(&bytes)
            .is_ok_and(|(state, checksum)| state.link().is_none() && checksum == index.checksum());
        if is_whole {
            return Ok(bytes);
        }
        let mut out = Vec::new();
        index
            .write_to(&mut out, gix::index::write::Options::default())
            .map_err(|e| anyhow!("could not save the index: {e}"))?;
        Ok(out)
    }

    fn parse_saved_index(&self, bytes: &[u8]) -> Result<(State, Option<ObjectId>)> {
        // (Only the entries matter, not when they were written.)
        let time = State::new(self.object_hash()).timestamp();
        State::from_bytes(bytes, time, self.object_hash(), Default::default())
            .map_err(|e| anyhow!("could not read the saved index: {e}"))
    }

    /// The files in conflict in the index file with this content, which was saved earlier.
    pub fn conflicts_in_saved_index(&self, bytes: &[u8]) -> Result<IndexConflicts> {
        Ok(IndexConflicts::of(&self.parse_saved_index(bytes)?.0))
    }

    /// Are the same files in conflict in these two saved index files, with the same versions? Not if that can't be
    /// told, because one is a split index that an earlier version saved.
    pub fn same_saved_conflicts(&self, a: &[u8], b: &[u8]) -> Result<bool> {
        let (a, b) = (self.parse_saved_index(a)?.0, self.parse_saved_index(b)?.0);
        let whole = a.link().is_none() && b.link().is_none();
        Ok(whole && IndexConflicts::of(&a) == IndexConflicts::of(&b))
    }

    /// Fail if a file is in conflict. `what` can't be done then: "cannot `what`: …".
    pub fn refuse_conflicts(&self, what: &str) -> Result<()> {
        if self.index_conflicts()?.is_empty() {
            return Ok(());
        }
        bail!(
            "cannot {what}: there are unresolved conflicts\n  \
             hint: edit the files and `veyra add` them (`veyra status` lists them), or abort what stopped with them"
        );
    }
}

/// The error for something that can't be done with `path` because it is in conflict.
pub(crate) fn in_conflict(path: &BString) -> anyhow::Error {
    anyhow!(
        "'{path}' is in conflict\n  \
         hint: edit it and `veyra add {path}`, or delete it with `veyra rm {path}`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flat::FlatEntry;
    use gix::objs::tree::EntryKind;

    fn id(n: u8) -> ObjectId {
        ObjectId::from_bytes_or_panic(&[n; 20])
    }

    /// `("a", &[1])` is an entry, and `("c", &[1, 2, 3])` a conflict.
    fn index(list: &[(&str, &[u8])]) -> IndexContent {
        let mut out = IndexContent::default();
        for (path, versions) in list {
            if let [one] = versions {
                out.entries.insert((*path).into(), FlatEntry::new(EntryKind::Blob, id(*one)));
            } else {
                let stages = [Stage::Base, Stage::Ours, Stage::Theirs].into_iter().zip(*versions);
                let versions = stages.map(|(stage, n)| ConflictVersion { stage, mode: Mode::FILE, id: id(*n) });
                out.conflicts.set((*path).into(), Some(versions.collect()));
            }
        }
        out
    }

    #[test]
    fn saved_conflicts_are_compared_without_what_a_refresh_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let save = |seconds: u32, versions: &[(Stage, Mode, u8)]| {
            let mut state = State::new(repo.object_hash());
            let mut stat = Stat::default();
            stat.mtime.secs = seconds;
            state.dangerously_push_entry(stat, id(9), Flags::empty(), Mode::FILE, "a".into());
            for (stage, mode, n) in versions {
                state.dangerously_push_entry(Stat::default(), id(*n), Flags::from_stage(*stage), *mode, "c".into());
            }
            state.sort_entries();
            let file = gix::index::File::from_state(state, repo.index_path());
            let mut out = Vec::new();
            file.write_to(&mut out, Default::default()).unwrap();
            out
        };
        let (ours, theirs) = ((Stage::Ours, Mode::FILE, 2), (Stage::Theirs, Mode::FILE, 3));
        let saved = save(1, &[ours, theirs]);
        assert_ne!(saved, save(2, &[ours, theirs]));
        assert!(repo.same_saved_conflicts(&saved, &save(2, &[ours, theirs])).unwrap());
        for other in [
            &[ours] as &[_],
            &[],
            &[ours, (Stage::Theirs, Mode::FILE, 4)],
            &[ours, (Stage::Theirs, Mode::FILE_EXECUTABLE, 3)],
            &[(Stage::Base, Mode::FILE, 2), theirs],
        ] {
            assert!(!repo.same_saved_conflicts(&saved, &save(1, other)).unwrap(), "{other:?}");
        }
        assert!(repo.same_saved_conflicts(&saved, b"DIRC").is_err());
    }

    #[test]
    fn a_conflict_comes_back_and_goes_again() {
        let (conflict, resolved) = (index(&[("a", &[1]), ("c", &[1, 2, 3])]), index(&[("a", &[1]), ("c", &[4])]));
        let undo = three_way(&resolved, &conflict, &resolved, false);
        assert_eq!((undo.result, undo.blocked.len()), (conflict.clone(), 0));
        let redo = three_way(&conflict, &resolved, &conflict, false);
        assert_eq!((redo.result, redo.blocked.len()), (resolved, 0));
        // `rm --cached c`: there is no entry before or after.
        let removed = index(&[("a", &[1])]);
        let redo = three_way(&conflict, &removed, &conflict, false);
        assert_eq!((redo.result, redo.applied), (removed, BTreeSet::from(["c".into()])));
    }

    #[test]
    fn other_conflicts_stay_and_later_changes_block() {
        let from = index(&[("a", &[1]), ("c", &[1, 2, 3]), ("d", &[1, 2, 3])]);
        let to = index(&[("a", &[2]), ("c", &[1, 2, 3]), ("d", &[5])]);
        // `c` was resolved since: that stays.
        let now = index(&[("a", &[1]), ("c", &[4]), ("d", &[1, 2, 3])]);
        let change = three_way(&from, &to, &now, false);
        assert_eq!(change.result, index(&[("a", &[2]), ("c", &[4]), ("d", &[5])]));
        assert!(change.blocked.is_empty());
        // `d` was resolved in another way since.
        let now = index(&[("a", &[1]), ("d", &[6])]);
        let change = three_way(&from, &to, &now, false);
        assert_eq!(change.blocked, ["d"]);
        assert_eq!(three_way(&from, &to, &now, true).result, index(&[("a", &[2]), ("d", &[5])]));
        // Going back to the conflict replaces the resolution, and never adds to it.
        let back = three_way(&to, &from, &now, true);
        assert_eq!(back.result, index(&[("a", &[1]), ("d", &[1, 2, 3])]));
    }

    #[test]
    fn changes_tell_conflicts_from_deletions() {
        let changes = |from: &IndexContent, to: &IndexContent| {
            from.changes_to(to).iter().map(|(path, what)| format!("{what} {path}")).collect::<Vec<_>>()
        };
        let before = index(&[("a", &[1]), ("b", &[1]), ("c", &[1]), ("d", &[1, 2, 3])]);
        let stopped = index(&[("a", &[2]), ("c", &[1, 2, 3]), ("d", &[1, 2, 3]), ("e", &[1, 2, 3]), ("f", &[1])]);
        assert_eq!(changes(&before, &stopped), ["M a", "D b", "U c", "U e", "A f"]);
        // `c` is resolved with a version of it, and `e` by deleting it.
        let resolved = index(&[("a", &[2]), ("c", &[4]), ("d", &[1, 2, 3]), ("f", &[1])]);
        assert_eq!(changes(&stopped, &resolved), ["M c", "D e"]);
        assert_eq!(changes(&resolved, &stopped), ["U c", "U e"]);
    }

    /// A repository with this index.
    fn repo_with(index: &IndexContent) -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        repo.write_index_with_marks(&index.entries, &BTreeMap::new(), &Default::default(), &index.conflicts).unwrap();
        (dir, repo)
    }

    #[test]
    fn nothing_is_staged_for_files_in_conflict() {
        // (`theirs` is in conflict, and HEAD doesn't have it.)
        let head = index(&[("a", &[1]), ("c", &[2]), ("gone", &[3]), ("same", &[4])]).entries;
        let content = index(&[("a", &[9]), ("c", &[1, 2, 3]), ("new", &[5]), ("same", &[4]), ("theirs", &[1, 2, 3])]);
        let (_dir, repo) = repo_with(&content);
        let staged = flat::diff(&head, &repo.flat_staged(&head).unwrap());
        let staged: Vec<_> = staged.iter().map(|c| format!("{} {}", c.status_letter(), c.path)).collect();
        assert_eq!(staged, ["M a", "D gone", "A new"]);
    }

    /// Where links aren't supported, one is a file with the target in it.
    #[test]
    fn files_in_conflict_are_files_of_the_working_tree() {
        let mut content = index(&[("c", &[1, 2, 3]), ("gone", &[1, 2, 3])]);
        let link = [Stage::Ours, Stage::Theirs].map(|stage| ConflictVersion { stage, mode: Mode::SYMLINK, id: id(1) });
        content.conflicts.set("link".into(), Some(link.into()));
        let (dir, repo) = repo_with(&content);
        crate::config::set_in_file(&repo.git_dir().join("config"), "core.symlinks", "false").unwrap();
        for file in ["c", "link", "new"] {
            std::fs::write(dir.path().join(file), "x").unwrap();
        }
        let repo = Repo::open(dir.path()).unwrap();
        assert_eq!(repo.worktree_files().unwrap(), ["c", "new"]);
    }
}
