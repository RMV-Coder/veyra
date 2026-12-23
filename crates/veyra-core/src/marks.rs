//! What the user told Git about files in the index, besides their content: that a file is
//! *assumed unchanged* or *not in the worktree* (skip-worktree), or that it is *going to be added*
//! (`git add -N`).
//!
//! [`FlatTree`]s don't have these marks, so whatever builds an index from one has to say which marks
//! the entries get. As in Git, a mark stays while the entry stays and is gone when the entry is
//! replaced by another one, except that moving to another tree keeps skip-worktree marks.
//!
//! Changes to files marked in the first two ways don't show up in the status. They are the user's
//! work all the same: [`Repo::changed_marked_files`] finds them, for snapshots and for everything that
//! would overwrite or delete them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::State;
use gix::index::entry::{Flags, Mode};
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::flat::{self, FlatEntry, FlatTree};

/// The marks of one path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
    pub assume_unchanged: bool,
    pub skip_worktree: bool,
    /// There is only the intent to add this path. It has no content, just a mode, and is not in the
    /// [`FlatTree`] of the index.
    pub intent_to_add: Option<EntryKind>,
}

impl Marks {
    pub(crate) fn of(entry: &gix::index::Entry) -> Marks {
        let intent = entry.flags.contains(Flags::INTENT_TO_ADD);
        Marks {
            assume_unchanged: entry.flags.contains(Flags::ASSUME_VALID),
            skip_worktree: entry.flags.contains(Flags::SKIP_WORKTREE),
            intent_to_add: intent.then(|| FlatEntry::kind_from_index_mode(entry.mode)).flatten(),
        }
    }

    pub(crate) fn flags(&self) -> Flags {
        let mut flags = Flags::empty();
        flags.set(Flags::ASSUME_VALID, self.assume_unchanged);
        flags.set(Flags::SKIP_WORKTREE | Flags::EXTENDED, self.skip_worktree);
        if self.intent_to_add.is_some() {
            flags |= Flags::INTENT_TO_ADD | Flags::EXTENDED;
        }
        flags
    }
}

/// The paths in an index that have marks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexMarks(BTreeMap<BString, Marks>);

impl IndexMarks {
    pub(crate) fn of(index: &State) -> IndexMarks {
        let marked = index.entries().iter().filter(|e| e.stage_raw() == 0);
        let marked = marked.map(|e| (e.path(index).to_owned(), Marks::of(e)));
        IndexMarks(marked.filter(|(_, m)| *m != Marks::default()).collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, path: &BString) -> Marks {
        self.0.get(path).copied().unwrap_or_default()
    }

    pub fn set(&mut self, path: BString, marks: Marks) {
        if marks == Marks::default() {
            self.0.remove(&path);
        } else {
            self.0.insert(path, marks);
        }
    }

    /// The paths that are only going to be added.
    pub fn intents(&self) -> impl Iterator<Item = (&BString, EntryKind)> {
        self.0.iter().filter_map(|(p, m)| Some((p, m.intent_to_add?)))
    }

    /// The marks that remain when the content of the index changes from `old` to `new`: those of the
    /// entries that stay the same.
    pub fn carried(mut self, old: &FlatTree, new: &FlatTree) -> IndexMarks {
        self.0.retain(|p, m| if m.intent_to_add.is_some() { !new.contains_key(p) } else { old.get(p) == new.get(p) });
        self
    }

    /// [`Self::carried`] for a move of index and worktree to another tree, such as `switch` or `reset`.
    /// Git then keeps the skip-worktree mark also on entries that are replaced.
    pub fn carried_in_move(mut self, old: &FlatTree, new: &FlatTree) -> IndexMarks {
        for (path, marks) in &mut self.0 {
            if marks.intent_to_add.is_none() && old.get(path) != new.get(path) {
                marks.assume_unchanged = false;
                marks.skip_worktree &= old.contains_key(path) && new.contains_key(path);
            }
        }
        self.0.retain(|p, m| if m.intent_to_add.is_some() { !new.contains_key(p) } else { *m != Marks::default() });
        self
    }

    pub fn without_intents(mut self, forget: impl Fn(&BString) -> bool) -> IndexMarks {
        self.0.retain(|p, m| m.intent_to_add.is_none() || !forget(p));
        self
    }

    pub(crate) fn without_skip_worktree(self) -> IndexMarks {
        let mut out = IndexMarks::default();
        for (path, marks) in self.0 {
            out.set(path, Marks { skip_worktree: false, ..marks });
        }
        out
    }

    /// Of the intents to add, those that an index with the content `flat` has room for: it can't have
    /// the path itself, nor a file where the path needs a directory or the other way round.
    pub(crate) fn intents_beside<'a>(&'a self, flat: &'a FlatTree) -> impl Iterator<Item = (&'a BString, EntryKind)> {
        self.intents().filter(|(path, _)| {
            let mut below = BString::from(path.as_slice());
            below.push(b'/');
            let is_dir = flat.range(below.clone()..).next().is_some_and(|(p, _)| p.starts_with(&below));
            !flat.contains_key(*path) && !is_dir && !flat::ancestors(path).any(|a| flat.contains_key(&a))
        })
    }

    /// Take over the changes between `from` and `to`, where the marks here are still those in `from`
    /// (or everywhere, with `force`) and `changes` selects the path.
    pub fn apply(&mut self, from: &IndexMarks, to: &IndexMarks, force: bool, changes: impl Fn(&BString) -> bool) {
        let paths: BTreeSet<&BString> = from.0.keys().chain(to.0.keys()).collect();
        for path in paths {
            let (old, new) = (from.get(path), to.get(path));
            if old != new && (force || self.get(path) == old) && changes(path) {
                self.set(path.clone(), new);
            }
        }
    }

    /// One record per path, ending with NUL: letters for the marks, a space and the path. `a` stands for
    /// assume-unchanged, `s` for skip-worktree and `i`, followed by the octal mode, for the intent to add.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (path, marks) in &self.0 {
            if marks.assume_unchanged {
                out.push(b'a');
            }
            if marks.skip_worktree {
                out.push(b's');
            }
            if let Some(kind) = marks.intent_to_add {
                out.push(b'i');
                out.extend_from_slice(format!("{:o}", mode_of(kind).bits()).as_bytes());
            }
            out.push(b' ');
            out.extend_from_slice(path);
            out.push(0);
        }
        out
    }

    pub fn decode(data: &[u8]) -> Result<IndexMarks> {
        let mut out = IndexMarks::default();
        for record in data.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let (letters, path) = record.split_once_str(b" ").context("invalid list of index flags")?;
            let mut marks = Marks::default();
            for (i, letter) in letters.iter().enumerate() {
                match letter {
                    b'a' => marks.assume_unchanged = true,
                    b's' => marks.skip_worktree = true,
                    b'i' => {
                        let mode =
                            std::str::from_utf8(&letters[i + 1..]).ok().and_then(|m| u32::from_str_radix(m, 8).ok());
                        let mode = mode.and_then(Mode::from_bits).context("invalid mode in a list of index flags")?;
                        marks.intent_to_add = FlatEntry::kind_from_index_mode(mode);
                        break;
                    }
                    _ => {} // From a newer version.
                }
            }
            out.set(path.into(), marks);
        }
        Ok(out)
    }
}

fn mode_of(kind: EntryKind) -> Mode {
    FlatEntry::new(kind, ObjectId::null(gix::hash::Kind::Sha1)).index_mode()
}

/// A file that differs from the index without the status showing it, because of its marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkedChange {
    pub marks: Marks,
    /// The file is gone. (Only for files that are assumed unchanged: that a file with the
    /// skip-worktree mark isn't there is what the mark is about.)
    pub deleted: bool,
}

/// The files that differ from the index without the status showing it.
pub type MarkedChanges = BTreeMap<BString, MarkedChange>;

impl Repo {
    /// The marks in the current index, except the skip-worktree marks that only say what the
    /// sparse checkout leaves out: writing the index sets those anyway.
    pub fn index_marks(&self) -> Result<IndexMarks> {
        self.marks_of(&*self.load_index()?)
    }

    pub fn marks_of(&self, index: &State) -> Result<IndexMarks> {
        let all = IndexMarks::of(index);
        let Some(sparse) = (if all.is_empty() { None } else { self.sparse()? }) else { return Ok(all) };
        let mut out = IndexMarks::default();
        for (path, marks) in all.0 {
            let implied = !sparse.includes(path.as_ref());
            out.set(path, Marks { skip_worktree: marks.skip_worktree && !implied, ..marks });
        }
        Ok(out)
    }

    /// The files among those that `selected` selects that are assumed unchanged or have the
    /// skip-worktree mark, but were changed.
    pub fn changed_marked_files(&self, index: &State, selected: impl Fn(&BStr) -> bool) -> Result<MarkedChanges> {
        let mut out = MarkedChanges::new();
        let Ok(workdir) = self.workdir() else { return Ok(out) };
        let mut pipeline = None;
        let mut dirs = BTreeMap::new();
        for entry in index.entries() {
            let path = entry.path(index);
            if entry.stage_raw() != 0
                || !entry.flags.intersects(Flags::ASSUME_VALID | Flags::SKIP_WORKTREE)
                || entry.flags.contains(Flags::INTENT_TO_ADD)
                || !matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK)
                || !selected(path)
            {
                continue;
            }
            let marks = Marks::of(entry);
            let file = workdir.join(crate::repo::fs_path(path)?);
            // A sparse checkout leaves out whole directories: don't look for each file in them.
            let meta = if !marks.skip_worktree || is_dir(workdir, file.parent().unwrap_or(workdir), &mut dirs) {
                gix::index::fs::Metadata::from_path_no_follow(&file).ok().filter(|m| !m.is_dir())
            } else {
                None
            };
            if let Some(meta) = &meta
                && crate::racy::is_as_recorded(index, entry, meta)
            {
                continue;
            }
            let content = match &meta {
                None => None,
                Some(_) => {
                    let pipeline = match &mut pipeline {
                        Some(p) => p,
                        none => none.insert(self.git().filter_pipeline(None)?.0),
                    };
                    self.read_worktree_with(pipeline, index, path)?
                }
            };
            let changed = match &content {
                Some(data) => gix::objs::compute_hash(self.object_hash(), gix::objs::Kind::Blob, data)? != entry.id,
                None => !marks.skip_worktree,
            };
            if changed {
                out.insert(path.to_owned(), MarkedChange { marks, deleted: content.is_none() });
            }
        }
        Ok(out)
    }

    /// For moving index and worktree from `index` to `target` without regard for local changes: decide
    /// about the changed files that the status doesn't show. The move fails if it has another version of
    /// one, as in Git. Otherwise such a file is left alone (which this notes in `current`, what the
    /// worktree is taken to contain), unless it is only assumed unchanged and `reset_assumed` is set.
    pub(crate) fn keep_marked_changes(
        &self,
        changes: &MarkedChanges,
        index: &FlatTree,
        target: &FlatTree,
        current: &mut FlatTree,
        reset_assumed: bool,
    ) -> Result<()> {
        let sparse = self.sparse()?;
        let mut lost = Vec::new();
        for (path, change) in changes {
            let (old, new) = (index.get(path), target.get(path));
            if old == new {
                if (change.marks.skip_worktree || !reset_assumed)
                    && let Some(entry) = new
                {
                    current.insert(path.clone(), *entry);
                }
            } else if !change.deleted && !(new.is_some() && sparse.as_ref().is_some_and(|s| !s.includes(path.as_ref())))
            {
                lost.push(path.to_string());
            }
        }
        if !lost.is_empty() {
            bail!(
                "these files are marked assume-unchanged or skip-worktree and have local changes that would be overwritten:\n    {}\n  \
                 hint: move your version away, or take the mark off with `git update-index --no-assume-unchanged <file>` or `--no-skip-worktree <file>`",
                lost.join("\n    ")
            );
        }
        Ok(())
    }
}

/// Is `dir`, in `workdir`, a directory? Remembers the answers.
fn is_dir(workdir: &Path, dir: &Path, known: &mut BTreeMap<PathBuf, bool>) -> bool {
    if dir == workdir {
        return true;
    }
    if let Some(known) = known.get(dir) {
        return *known;
    }
    let answer = dir.parent().is_none_or(|parent| is_dir(workdir, parent, known)) && dir.is_dir();
    known.insert(dir.to_owned(), answer);
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTENT: Marks =
        Marks { assume_unchanged: false, skip_worktree: false, intent_to_add: Some(EntryKind::BlobExecutable) };
    const ASSUMED: Marks = Marks { assume_unchanged: true, skip_worktree: false, intent_to_add: None };

    fn marks(list: &[(&str, Marks)]) -> IndexMarks {
        IndexMarks(list.iter().map(|(p, m)| ((*p).into(), *m)).collect())
    }

    fn tree(list: &[(&str, u8)]) -> FlatTree {
        let entry = |n: u8| FlatEntry::new(EntryKind::Blob, ObjectId::from_bytes_or_panic(&[n; 20]));
        list.iter().map(|(p, n)| ((*p).into(), entry(*n))).collect()
    }

    #[test]
    fn marks_stay_with_entries_that_stay() {
        let all = marks(&[("a", ASSUMED), ("b", ASSUMED), ("c", ASSUMED), ("n", INTENT), ("new", INTENT)]);
        let (old, new) = (tree(&[("a", 1), ("b", 1), ("c", 1)]), tree(&[("a", 1), ("b", 2), ("new", 3)]));
        assert_eq!(all.clone().carried(&old, &new), marks(&[("a", ASSUMED), ("n", INTENT)]));
        assert_eq!(all.carried_in_move(&old, &new), marks(&[("a", ASSUMED), ("n", INTENT)]));

        let skipped = Marks { assume_unchanged: false, skip_worktree: true, intent_to_add: None };
        let both = Marks { assume_unchanged: true, ..skipped };
        let all = marks(&[("a", skipped), ("b", both), ("c", skipped)]);
        assert_eq!(all.clone().carried(&old, &new), marks(&[("a", skipped)]));
        assert_eq!(all.carried_in_move(&old, &new), marks(&[("a", skipped), ("b", skipped)]));
    }

    #[test]
    fn intents_need_room() {
        let all = marks(&[("a", INTENT), ("d", INTENT), ("e/x", INTENT), ("e.x", INTENT), ("f/y/z", INTENT)]);
        let flat = tree(&[("a", 1), ("d/x", 1), ("e", 1), ("f/y", 1)]);
        let left: Vec<_> = all.intents_beside(&flat).map(|(p, _)| p.to_string()).collect();
        assert_eq!(left, ["e.x"]);
    }

    #[test]
    fn applying_a_change_respects_later_marks() {
        let (from, to) = (marks(&[("a", ASSUMED), ("b", ASSUMED)]), marks(&[("n", INTENT)]));
        let both = Marks { skip_worktree: true, ..ASSUMED };
        let mut now = marks(&[("a", ASSUMED), ("b", both), ("later", ASSUMED)]);
        let mut forced = now.clone();
        now.apply(&from, &to, false, |_| true);
        assert_eq!(now, marks(&[("b", both), ("later", ASSUMED), ("n", INTENT)]));
        forced.apply(&from, &to, true, |p| p != "n");
        assert_eq!(forced, marks(&[("later", ASSUMED)]));
    }

    #[test]
    fn encoding_round_trips() {
        let all = Marks { assume_unchanged: true, skip_worktree: true, intent_to_add: Some(EntryKind::Link) };
        let list = marks(&[("a b", ASSUMED), ("new\nline", INTENT), ("z", all)]);
        assert_eq!(list.encode(), b"a a b\0i100755 new\nline\0asi120000 z\0");
        assert_eq!(IndexMarks::decode(&list.encode()).unwrap(), list);
        assert_eq!(IndexMarks::decode(b"xa later\0").unwrap(), marks(&[("later", ASSUMED)]));
        assert!(IndexMarks::decode(b"nopath\0").is_err());
        assert!(IndexMarks::decode(b"").unwrap().is_empty());
    }
}
