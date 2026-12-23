//! Files in conflict: those for which a stopped merge (or cherry-pick, stash, …) left up to three
//! versions in the index instead of one entry.
//!
//! [`FlatTree`]s don't have them. An index that is built from one without its conflicts looks as if the
//! files were deleted, and a commit then does delete them. So whatever builds an index from a [`FlatTree`]
//! has to say which conflicts it keeps, and what can't keep them has to refuse
//! ([`Repo::refuse_conflicts`]) or be meant to end the merge.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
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

    /// The files in conflict in the index file with this content, which was saved earlier.
    pub fn conflicts_in_saved_index(&self, bytes: &[u8]) -> Result<IndexConflicts> {
        // (Only the entries matter, not when they were written.)
        let time = State::new(self.object_hash()).timestamp();
        let (state, _) = State::from_bytes(bytes, time, self.object_hash(), Default::default())
            .map_err(|e| anyhow!("could not read the saved index: {e}"))?;
        Ok(IndexConflicts::of(&state))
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
}
