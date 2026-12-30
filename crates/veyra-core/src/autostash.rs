//! What `--autostash` put aside.
//!
//! When Git begins a merge or rebase with `--autostash`, it first puts uncommitted changes into a stash that isn't in the
//! list: only a note names it, `MERGE_AUTOSTASH` or `rebase-merge/autostash`. So whatever ends the merge or rebase has to
//! bring the changes back, or they are gone. As in Git, that is into the files if they fit there, and into the stash list
//! otherwise, or if the merge was given up together with the files (`reset --hard`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};

use crate::Repo;
use crate::flat::FlatTree;
use crate::pick::remove_if_exists;
use crate::stash::StashApply;

/// The note of a merge.
const MERGE_NOTE: &str = "MERGE_AUTOSTASH";

/// All notes.
const NOTES: [&str; 3] = [MERGE_NOTE, "rebase-merge/autostash", "rebase-apply/autostash"];

/// What became of changes that were put aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Autostash {
    /// They are in this commit now.
    Created(ObjectId),
    /// They are in the files again.
    Applied,
    /// They are in the stash list, because they conflict with these files, which have conflict markers now.
    Conflicts(Vec<BString>),
    /// They are in the stash list, because they couldn't be applied.
    Refused(String),
    /// They are in the stash list, because the files were not to be touched.
    Stored,
    /// They are still only in this commit, because the stash list couldn't be written.
    NotStored { commit: ObjectId, why: String },
    /// This is no stash, although a note said so.
    Missing(String),
}

impl Repo {
    /// What became of changes that were put aside, on this handle since the last call.
    pub fn take_autostashes(&self) -> Vec<Autostash> {
        std::mem::take(&mut *self.autostashes.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Say so with the next [`Self::take_autostashes`].
    pub fn note_autostashes(&self, notes: impl IntoIterator<Item = Autostash>) {
        self.autostashes.lock().unwrap_or_else(|e| e.into_inner()).extend(notes);
    }

    /// The stashes that were put aside, by the files that say what is in progress (see [`crate::progress`]).
    pub fn autostashes_in(&self, progress: &FlatTree) -> Result<BTreeSet<ObjectId>> {
        let mut out = BTreeSet::new();
        for entry in NOTES.iter().filter_map(|note| progress.get(BStr::new(note))) {
            let id = ObjectId::from_hex(self.read_blob(entry.id)?.trim()).ok();
            out.extend(id.filter(|id| self.is_stash(*id)));
        }
        Ok(out)
    }

    /// Put changes that were put aside into the stash list, unless they are there already.
    pub fn store_autostash(&self, commit: ObjectId) -> Result<()> {
        if self.stash_log()?.contains(commit) { Ok(()) } else { self.stash_store(commit, "autostash") }
    }

    /// Put uncommitted changes aside before a merge. Returns if there were any.
    pub(crate) fn begin_merge_autostash(&self) -> Result<bool> {
        let note = self.git_dir().join(MERGE_NOTE);
        if note.exists() {
            bail!(
                "what an earlier merge had put aside is still there, so there is no place for more\n  \
                 hint: `veyra commit` brings it back, and `veyra merge --quit` puts it into the stash list"
            );
        }
        match self.stash_aside(&note) {
            Ok(commit) => {
                self.note_autostashes(commit.map(Autostash::Created));
                Ok(commit.is_some())
            }
            Err(err) => {
                self.end_merge_autostash(true)?;
                Err(err)
            }
        }
    }

    /// If a merge had put changes aside, bring them back: into the files, or with `apply` unset (because the merge was
    /// given up for good) into the stash list.
    pub fn end_merge_autostash(&self, apply: bool) -> Result<()> {
        self.end_autostash(&self.git_dir().join(MERGE_NOTE), apply)
    }

    /// Bring the changes back that the file `note` names, if there is one.
    pub(crate) fn end_autostash(&self, note: &Path, apply: bool) -> Result<()> {
        let id = match std::fs::read_to_string(note) {
            Ok(text) => text.trim().to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", note.display())),
        };
        let Some(commit) = ObjectId::from_hex(id.as_bytes()).ok().filter(|id| self.is_stash(*id)) else {
            self.note_autostashes([Autostash::Missing(id)]);
            return remove_if_exists(note);
        };
        let done = match apply.then(|| self.stash_apply(commit, false)) {
            Some(Ok(StashApply::Applied { .. })) => Autostash::Applied,
            Some(Ok(StashApply::Conflicts(paths))) => Autostash::Conflicts(paths),
            Some(Err(err)) => Autostash::Refused(format!("{err:#}")),
            None => Autostash::Stored,
        };
        if done != Autostash::Applied
            && let Err(err) = self.store_autostash(commit)
        {
            self.note_autostashes([Autostash::NotStored { commit, why: format!("{err:#}") }]);
            // The note of a merge stays, for the next command that ends one. That of a rebase becomes one.
            let merge_note = self.git_dir().join(MERGE_NOTE);
            if !merge_note.exists() {
                std::fs::write(&merge_note, format!("{commit}\n"))
                    .with_context(|| format!("could not write {}", merge_note.display()))?;
            }
            return Ok(());
        }
        self.note_autostashes([done]);
        remove_if_exists(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stash::tests::Fixture;

    /// Put the change of `k` to "edited" aside.
    fn put_aside(fx: &Fixture) -> ObjectId {
        fx.write("k", "edited\n");
        let commit = fx.stash("autostash");
        fx.repo.stash_clear().unwrap();
        std::fs::write(fx.repo.git_dir().join(MERGE_NOTE), format!("{commit}\n")).unwrap();
        commit
    }

    #[test]
    fn what_was_put_aside_is_never_lost() {
        let fx = Fixture::new();
        let note = fx.repo.git_dir().join(MERGE_NOTE);
        let end = |apply: bool| -> Autostash {
            fx.repo.end_merge_autostash(apply).unwrap();
            let mut done = fx.repo.take_autostashes();
            assert_eq!(done.len(), 1, "{done:?}");
            done.remove(0)
        };
        fx.repo.end_merge_autostash(true).unwrap();
        assert!(fx.repo.take_autostashes().is_empty(), "there was nothing");

        // It fits.
        let commit = put_aside(&fx);
        assert_eq!(end(true), Autostash::Applied);
        assert_eq!((fx.read("k"), fx.messages().len(), note.exists()), ("edited\n".into(), 0, false));
        // The file was edited since, so it stays as it is.
        std::fs::write(&note, format!("{commit}\n")).unwrap();
        fx.write("k", "again\n");
        assert!(matches!(end(true), Autostash::Refused(_)));
        assert_eq!((fx.read("k"), fx.messages(), note.exists()), ("again\n".into(), vec!["autostash".into()], false));
        // The files are not to be touched.
        put_aside(&fx);
        assert_eq!(end(false), Autostash::Stored);
        assert_eq!((fx.read("k"), fx.messages(), note.exists()), ("base\n".into(), vec!["autostash".into()], false));
        // The list can't be written.
        let commit = put_aside(&fx);
        let lock = fx.repo.common_dir().join("refs/stash.lock");
        std::fs::write(&lock, "").unwrap();
        assert!(matches!(end(false), Autostash::NotStored { commit: c, .. } if c == commit));
        assert_eq!(fx.messages().len(), 0);
        // The note of a rebase doesn't stay, so that of a merge says it.
        let rebase = fx.repo.git_dir().join("note");
        std::fs::rename(&note, &rebase).unwrap();
        fx.repo.end_autostash(&rebase, false).unwrap();
        assert!(matches!(fx.repo.take_autostashes()[..], [Autostash::NotStored { .. }]) && note.exists());
        std::fs::remove_file(&lock).unwrap();
        // It conflicts.
        fx.commit(&[("k", "different\n")]);
        assert_eq!(end(true), Autostash::Conflicts(vec!["k".into()]));
        assert_eq!((fx.messages(), note.exists()), (vec!["autostash".into()], false));
        assert!(fx.read("k").contains("<<<<<<<"));
        // It isn't one.
        let head = fx.repo.head_commit_id().unwrap().unwrap().to_string();
        for id in ["", "x", "1111111111111111111111111111111111111111", &head] {
            std::fs::write(&note, id).unwrap();
            assert_eq!((end(true), note.exists()), (Autostash::Missing(id.into()), false));
        }
    }
}
