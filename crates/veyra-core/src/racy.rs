//! Keeping edits visible that a file's size and modification time don't give away.
//!
//! An index entry records the size and modification time a file had when its content was last known
//! to be what is staged. A file that still has them is taken to be unchanged without reading it.
//! That is wrong if the file was edited, without changing its size, in the same tick of the clock.
//! So readers (Git and gitoxide) don't trust an entry whose modification time isn't older than the
//! index file itself: such an entry is *racy*, and the file is read.
//!
//! Replacing the index makes the index file newer, which takes that protection away from entries
//! carried over from the old one. Whoever writes the index therefore has to read the files of the
//! entries that stop being racy, and mark those that were edited. See Git's documentation,
//! `Documentation/technical/racy-git`.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use gix::bstr::BStr;
use gix::index::entry::{Flags, Mode, Stat};
use gix::index::{Entry, State};

use crate::Repo;

/// Seconds and nanoseconds since the epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Tick(i64, u32);

impl From<SystemTime> for Tick {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(d) => Tick(d.as_secs() as i64, d.subsec_nanos()),
            Err(_) => Tick(-1, 0),
        }
    }
}

/// The modification time of the index file that `index` was read from.
pub(crate) fn index_tick(index: &State) -> Tick {
    let t = index.timestamp();
    Tick(t.unix_seconds(), t.nanoseconds())
}

/// Would replacing an index file from `old` by one from `new` make readers trust an entry with this
/// modification time that they didn't trust before? Readers compare either whole seconds or
/// nanoseconds, so this must hold for neither.
fn becomes_trusted(mtime: Tick, old: Tick, new: Tick) -> bool {
    let seconds = old.0 <= mtime.0 && mtime.0 < new.0;
    let nanoseconds = old <= mtime && mtime < new;
    seconds || nanoseconds
}

/// Is this an entry for a file or link whose content can be compared with the worktree?
fn has_content(entry: &Entry) -> bool {
    entry.stage_raw() == 0
        && !entry.flags.contains(Flags::INTENT_TO_ADD)
        && matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK)
}

/// Reads worktree files to compare them with index entries.
struct ContentCheck<'r> {
    repo: &'r Repo,
    /// Made when the first file has to be read.
    pipeline: Option<gix::filter::Pipeline<'r>>,
}

impl ContentCheck<'_> {
    /// Does the file have the size and modification time in `entry`, but another content?
    fn is_hidden_edit(&mut self, index: &State, entry: &Entry, path: &BStr) -> Result<bool> {
        let file = self.repo.workdir()?.join(crate::repo::fs_path(path)?);
        let meta = match gix::index::fs::Metadata::from_path_no_follow(&file) {
            Ok(meta) => meta,
            // Readers see that it's gone.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        let stat = Stat::from_fs(&meta)?;
        // Veyra looked at this file moments ago. Edits since then show in the nanoseconds, if the
        // filesystem has them.
        if entry.flags.contains(Flags::UPTODATE) && stat == entry.stat && stat.mtime.nsecs != 0 {
            return Ok(false);
        }
        // Where the size or the time differs, readers see that too. Take only what they all compare.
        // (Implementations disagree on the size of links on Windows.)
        let same_size = stat.size == entry.stat.size || entry.mode == Mode::SYMLINK;
        if stat.mtime.secs != entry.stat.mtime.secs || !same_size {
            return Ok(false);
        }
        let pipeline = match &mut self.pipeline {
            Some(pipeline) => pipeline,
            none => none.insert(self.repo.git.filter_pipeline(None)?.0),
        };
        let Some(content) = self.repo.read_worktree_with(pipeline, index, path)? else { return Ok(false) };
        let id = gix::objs::compute_hash(self.repo.object_hash(), gix::objs::Kind::Blob, &content)?;
        Ok(id != entry.id)
    }
}

impl Repo {
    /// The positions of the entries in `index` that `candidate` selects and whose files were edited
    /// without that showing in their size and modification time.
    pub(crate) fn hidden_edits(&self, index: &State, candidate: impl Fn(&Entry, &BStr) -> bool) -> Vec<usize> {
        if self.workdir().is_err() {
            return Vec::new();
        }
        let mut check = ContentCheck { repo: self, pipeline: None };
        let mut hidden = Vec::new();
        for (i, entry) in index.entries().iter().enumerate() {
            let path = entry.path(index);
            // A file that can't be read counts as edited: then the next reader has to look at it.
            if has_content(entry) && candidate(entry, path) && check.is_hidden_edit(index, entry, path).unwrap_or(true)
            {
                hidden.push(i);
            }
        }
        hidden
    }

    /// The [`Self::hidden_edits`] that readers would no longer look for once `index`, read from a
    /// file from `old`, is written to one from `new`.
    pub(crate) fn newly_hidden_edits(&self, index: &State, new: Tick) -> Vec<usize> {
        let old = index_tick(index);
        self.hidden_edits(index, |entry, _| becomes_trusted(entry_tick(entry), old, new))
    }
}

/// Does the file with this metadata look like it is as recorded in `entry`? Not if in doubt.
pub(crate) fn is_as_recorded(index: &State, entry: &Entry, meta: &gix::index::fs::Metadata) -> bool {
    let Ok(stat) = Stat::from_fs(meta) else { return false };
    let marked_as_edited = entry.stat.size == 0 && !entry.id.is_empty_blob();
    stat.mtime == entry.stat.mtime
        && stat.size == entry.stat.size
        && !marked_as_edited
        && i64::from(entry.stat.mtime.secs) < index_tick(index).0
}

fn entry_tick(entry: &Entry) -> Tick {
    Tick(entry.stat.mtime.secs.into(), entry.stat.mtime.nsecs)
}

/// Make readers look at the content of the files of these entries. A size of 0 means that to Git,
/// unless what is staged is empty, and no file has a modification time of 0.
pub(crate) fn distrust(index: &mut State, positions: &[usize]) {
    let entries = index.entries_mut();
    for &i in positions {
        entries[i].stat = Stat::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_that_stop_being_racy_are_checked() {
        let (old, new) = (Tick(100, 500), Tick(102, 200));
        // Trusted already, under both ways to compare.
        assert!(!becomes_trusted(Tick(99, 999), old, new));
        // As old as the old index or newer, and older than the new one.
        assert!(becomes_trusted(Tick(100, 500), old, new));
        assert!(becomes_trusted(Tick(101, 0), old, new));
        assert!(becomes_trusted(Tick(102, 100), old, new));
        // Racy by whole seconds only: a reader that compares those loses the protection.
        assert!(becomes_trusted(Tick(100, 100), old, new));
        // Still racy after the write, so the next reader looks.
        assert!(!becomes_trusted(Tick(102, 200), old, new));
        assert!(!becomes_trusted(Tick(103, 0), old, new));
    }

    #[test]
    fn a_write_in_the_same_second_leaves_whole_second_readers_protected() {
        let (old, new) = (Tick(100, 500), Tick(100, 900));
        assert!(!becomes_trusted(Tick(100, 400), old, new));
        assert!(becomes_trusted(Tick(100, 500), old, new));
        assert!(becomes_trusted(Tick(100, 899), old, new));
        assert!(!becomes_trusted(Tick(100, 900), old, new));
        // In the same tick, nothing changes.
        assert!(!becomes_trusted(old, old, old));
    }

    #[test]
    fn times_before_the_epoch_are_older_than_every_entry() {
        assert!(Tick::from(UNIX_EPOCH - std::time::Duration::from_secs(5)) < Tick(0, 0));
        assert_eq!(Tick::from(UNIX_EPOCH + std::time::Duration::new(7, 800)), Tick(7, 800));
    }
    /// The file was edited between Veyra writing it (or reading it to stage it) and the index.
    #[test]
    fn an_edit_just_before_the_index_is_written_is_not_hidden() {
        use crate::worktree::Pathspec;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let time = UNIX_EPOCH + Duration::new(1_000_000_000, 500);
        let set_time = |path: &std::path::Path, time: SystemTime| {
            std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
        };
        let file = dir.path().join("f");
        std::fs::write(&file, "aaaa").unwrap();
        set_time(&file, time);
        repo.add(&Pathspec::all(), false).unwrap();
        let flat = repo.flat_index().unwrap();
        let size = || repo.load_index().unwrap().entries()[0].stat.size;
        let meta = gix::index::fs::Metadata::from_path_no_follow(&file).unwrap();
        let fresh = [("f".into(), Stat::from_fs(&meta).unwrap())].into();

        set_time(&repo.index_path(), time);
        repo.write_index_from_flat(&flat, &fresh).unwrap();
        assert_eq!(size(), 4);

        // The same size in the same second.
        std::fs::write(&file, "cccc").unwrap();
        set_time(&file, time + Duration::from_nanos(1000));
        set_time(&repo.index_path(), time);
        repo.write_index_from_flat(&flat, &fresh).unwrap();
        assert_eq!(size(), 0);
        assert_eq!(repo.worktree_changes().unwrap().modified, ["f"]);
    }
}
