//! What is in progress: a merge, cherry-pick, revert, rebase, `am` or bisection that stopped.
//!
//! Git keeps that in files below its directory, such as `MERGE_HEAD` or `rebase-merge/`, and Veyra uses the same ones.
//! The operation log saves them all, as they are, so that `undo` and `redo` bring back a state with which both tools
//! can go on, also if Git began it and notes things there that Veyra doesn't use.

use std::path::Path;

use anyhow::{Context, Result};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::flat::{FlatEntry, FlatTree};
use crate::objects::BlobBatch;

/// The files, and whether one that changes means that something else is in progress. Without that, it is only a note
/// that goes with it.
const FILES: &[(&str, bool)] = &[
    ("MERGE_HEAD", true),
    ("MERGE_MODE", true),
    ("MERGE_AUTOSTASH", true),
    ("MERGE_MSG", false),
    ("MERGE_RR", false),
    ("AUTO_MERGE", false),
    ("SQUASH_MSG", false),
    ("CHERRY_PICK_HEAD", true),
    ("REVERT_HEAD", true),
    ("REBASE_HEAD", false),
    ("ORIG_HEAD", false),
    ("BISECT_START", true),
    ("BISECT_TERMS", true),
    ("BISECT_NAMES", true),
    ("BISECT_LOG", true),
    ("BISECT_EXPECTED_REV", false),
    ("BISECT_ANCESTORS_OK", false),
    ("BISECT_FIRST_PARENT", true),
    ("BISECT_HEAD", true),
    ("BISECT_RUN", false),
    // Veyra before 1.3.
    ("veyra/rebase-state", true),
    ("veyra/bisect.json", true),
];

/// The directories. All files in them count.
const DIRECTORIES: &[&str] = &["sequencer", "rebase-merge", "rebase-apply"];

/// Does a change of the file `path` (below the Git directory) mean that something else is in progress?
fn is_essential(path: &BStr) -> bool {
    FILES.iter().find(|(name, _)| *name == path).is_none_or(|(_, essential)| *essential)
}

/// The files without the notes that only go with what is in progress.
pub fn essential(progress: &FlatTree) -> FlatTree {
    progress.iter().filter(|(path, _)| is_essential(path.as_ref())).map(|(p, e)| (p.clone(), *e)).collect()
}

/// What is in progress once the change `from → to` is made to `current`. `None` if that would end something that began
/// since, unless `force` is given.
pub fn three_way(from: &FlatTree, to: &FlatTree, current: &FlatTree, force: bool) -> Option<FlatTree> {
    let (before, after, now) = (essential(from), essential(to), essential(current));
    if before != after && now != after {
        // The files only make sense together, so all are as they were then.
        return (now == before || force).then(|| to.clone());
    }
    let mut out = current.clone();
    for path in from.keys().chain(to.keys()).filter(|path| !is_essential(path.as_ref())) {
        if from.get(path) != to.get(path) && current.get(path) == from.get(path) {
            match to.get(path) {
                Some(entry) => out.insert(path.clone(), *entry),
                None => out.remove(path),
            };
        }
    }
    Some(out)
}

/// The names of what is in progress according to these files, such as `rebase`.
pub fn names(progress: &FlatTree) -> Vec<&'static str> {
    let has = |file: &str| progress.contains_key(BStr::new(file));
    let has_dir = |dir: &str| progress.keys().any(|p| p.strip_prefix(dir.as_bytes()).is_some_and(|r| r[0] == b'/'));
    let mut out = Vec::new();
    if has("rebase-apply/applying") {
        out.push("am");
    } else if has_dir("rebase-apply") || has_dir("rebase-merge") || has("veyra/rebase-state") {
        out.push("rebase");
    }
    if has("MERGE_HEAD") {
        out.push("merge");
    }
    if has("REVERT_HEAD") {
        out.push("revert");
    } else if has("CHERRY_PICK_HEAD") {
        out.push("cherry-pick");
    } else if has_dir("sequencer") {
        out.push("cherry-pick or revert");
    }
    if has("BISECT_START") || has("veyra/bisect.json") {
        out.push("bisection");
    }
    out
}

/// What the files name: commits that `continue` or `abort` need, and trees.
#[derive(Debug, Default)]
pub struct Named {
    pub commits: Vec<ObjectId>,
    pub trees: Vec<ObjectId>,
}

impl Repo {
    /// The files that say what is in progress, by their paths below the Git directory. Their contents are saved.
    pub fn progress(&self) -> Result<FlatTree> {
        let mut found: Vec<(BString, Vec<u8>)> = Vec::new();
        let dir = self.git_dir();
        for (name, _) in FILES {
            read_file(&dir.join(name), (*name).into(), &mut found)?;
        }
        for name in DIRECTORIES {
            read_directory(&dir.join(name), (*name).into(), &mut found)?;
        }
        self.save_contents(found)
    }

    fn save_contents(&self, found: Vec<(BString, Vec<u8>)>) -> Result<FlatTree> {
        let mut out = FlatTree::new();
        if found.is_empty() {
            return Ok(out);
        }
        let mut batch = BlobBatch::new(self);
        for (path, content) in found {
            out.insert(path, FlatEntry::new(EntryKind::Blob, batch.add(content)?));
        }
        batch.finish()?;
        Ok(out)
    }

    /// Save all files below `dir` as they are, by their paths there. Lock files are left out.
    pub(crate) fn save_files_below(&self, dir: &Path) -> Result<FlatTree> {
        let mut found = Vec::new();
        read_directory(dir, BString::default(), &mut found)?;
        self.save_contents(found)
    }

    /// Make the files that say what is in progress those in `wanted`, and no others.
    pub fn set_progress(&self, wanted: &FlatTree) -> Result<()> {
        // Read first, so that nothing is changed if something is missing.
        let current = self.progress()?;
        let mut contents = Vec::new();
        for (path, entry) in wanted.iter().filter(|(path, entry)| current.get(*path) != Some(entry)) {
            contents.push((path, self.read_blob(entry.id)?));
        }
        let dir = self.git_dir();
        let below = |path: &BString| -> Result<std::path::PathBuf> { Ok(dir.join(gix::path::from_bstr(path)?)) };
        for path in current.keys().filter(|path| !wanted.contains_key(*path)) {
            let file = below(path)?;
            match std::fs::remove_file(&file) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    return Err(err).with_context(|| format!("could not remove {}", file.display()));
                }
                _ => {}
            }
        }
        for name in DIRECTORIES {
            crate::checkout::remove_empty_directories(&dir.join(name));
        }
        for (path, content) in contents {
            let file = below(path)?;
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&file, content).with_context(|| format!("could not write {}", file.display()))?;
        }
        Ok(())
    }

    /// The objects that the files name. Nothing else may keep them: an autostash, for example, or the commits still to
    /// be picked of a branch that was deleted. Of commits that are parents of others among them, only the latter.
    pub fn named_in_progress(&self, progress: &FlatTree) -> Result<Named> {
        let mut commits = std::collections::BTreeSet::new();
        let mut trees = Vec::new();
        let id = |text: &[u8]| ObjectId::from_hex(text).ok().filter(|id| self.git.has_object(*id));
        // Git abbreviates some of them.
        let short = |text: &[u8]| {
            let is_hex = text.len() >= 4 && text.iter().all(u8::is_ascii_hexdigit);
            is_hex.then(|| self.rev_parse_commit(text.to_str().ok()?).ok()).flatten()
        };
        for (path, entry) in progress {
            let Ok(content) = self.read_blob(entry.id) else { continue };
            let name = path.rsplit(|b| *b == b'/').next().unwrap_or_default();
            if path == "ORIG_HEAD" {
                // Only a note of where a branch was.
            } else if path == "AUTO_MERGE" {
                trees.extend(id(content.trim()));
            } else if matches!(name, b"git-rebase-todo" | b"done" | b"todo") {
                commits.extend(content.lines().filter_map(|line| short(line.split(|b| *b == b' ').nth(1)?)));
            } else if content.len() < 4096 {
                commits.extend(content.lines().filter_map(|line| id(line.trim())));
            }
        }
        commits.retain(|id| self.git.find_commit(*id).is_ok());
        let mut parents = std::collections::BTreeSet::new();
        for commit in &commits {
            parents.extend(self.commit_info(*commit)?.parents);
        }
        Ok(Named { commits: commits.difference(&parents).copied().collect(), trees })
    }
}

fn read_file(file: &Path, name: BString, found: &mut Vec<(BString, Vec<u8>)>) -> Result<()> {
    match file.symlink_metadata() {
        Ok(md) if md.is_file() => {
            found.push((name, std::fs::read(file).with_context(|| format!("could not read {}", file.display()))?));
        }
        _ => {}
    }
    Ok(())
}

fn read_directory(dir: &Path, name: BString, found: &mut Vec<(BString, Vec<u8>)>) -> Result<()> {
    if !dir.symlink_metadata().is_ok_and(|md| md.is_dir()) {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).with_context(|| format!("could not read {}", dir.display()))? {
        let entry = entry?;
        let mut path = name.clone();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&gix::path::os_string_into_bstring(entry.file_name())?);
        if entry.file_type()?.is_dir() {
            read_directory(&entry.path(), path, found)?;
        } else if !path.ends_with(b".lock") && path != "veyra/lock" {
            read_file(&entry.path(), path, found)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(files: &[&str]) -> FlatTree {
        let id = ObjectId::null(gix::hash::Kind::Sha1);
        files.iter().map(|f| ((*f).into(), FlatEntry::new(EntryKind::Blob, id))).collect()
    }

    #[test]
    fn what_is_in_progress_has_a_name() {
        for (files, expected) in [
            (&["ORIG_HEAD", "MERGE_MSG", "SQUASH_MSG"][..], &[][..]),
            (&["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG"], &["merge"]),
            (&["CHERRY_PICK_HEAD", "sequencer/todo"], &["cherry-pick"]),
            (&["REVERT_HEAD", "sequencer/todo"], &["revert"]),
            (&["sequencer/todo"], &["cherry-pick or revert"]),
            (&["rebase-merge/done", "REBASE_HEAD"], &["rebase"]),
            (&["rebase-apply/rebasing"], &["rebase"]),
            (&["rebase-apply/applying"], &["am"]),
            (&["veyra/rebase-state"], &["rebase"]),
            (&["BISECT_START", "BISECT_LOG", "MERGE_HEAD"], &["merge", "bisection"]),
        ] {
            assert_eq!(names(&progress(files)), expected, "{files:?}");
        }
    }

    #[test]
    fn notes_are_not_essential() {
        let all = progress(&["MERGE_HEAD", "MERGE_MSG", "ORIG_HEAD", "rebase-merge/done", "sequencer/opts"]);
        assert_eq!(essential(&all), progress(&["MERGE_HEAD", "rebase-merge/done", "sequencer/opts"]));
    }

    #[test]
    fn changes_are_made_to_what_is_in_progress_as_a_whole() {
        let (none, notes) = (progress(&[]), progress(&["ORIG_HEAD", "MERGE_MSG"]));
        let merge = progress(&["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG"]);
        let rebase = progress(&["rebase-merge/done", "ORIG_HEAD"]);
        // It ends, begins and is replaced.
        assert_eq!(three_way(&merge, &none, &merge, false), Some(none.clone()));
        assert_eq!(three_way(&none, &merge, &none, false), Some(merge.clone()));
        assert_eq!(three_way(&none, &merge, &notes, false), Some(merge.clone()), "notes are in nobody's way");
        assert_eq!(three_way(&merge, &rebase, &merge, false), Some(rebase.clone()));
        // It is like that already.
        assert_eq!(three_way(&none, &merge, &merge, false), Some(merge.clone()));
        // Something else began.
        assert_eq!(three_way(&merge, &none, &rebase, false), None);
        assert_eq!(three_way(&none, &merge, &rebase, false), None);
        assert_eq!(three_way(&none, &merge, &rebase, true), Some(merge.clone()));
        // Only notes changed.
        assert_eq!(three_way(&notes, &none, &rebase, false), Some(progress(&["rebase-merge/done"])));
        assert_eq!(three_way(&rebase, &rebase, &merge, false), Some(merge));
    }

    #[test]
    fn the_files_come_back_as_they_were() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repo::init(tmp.path(), Some("main")).unwrap();
        assert!(repo.progress().unwrap().is_empty());
        let git = repo.git_dir().to_owned();
        std::fs::create_dir_all(git.join("rebase-merge/sub")).unwrap();
        for (file, content) in [("rebase-merge/interactive", ""), ("rebase-merge/sub/x", "a\r\nb"), ("ORIG_HEAD", "x")]
        {
            std::fs::write(git.join(file), content).unwrap();
        }
        let rebase = repo.progress().unwrap();
        assert_eq!(rebase.len(), 3);
        let merge = {
            let id = repo.write_blob(b"no-ff").unwrap();
            FlatTree::from([("MERGE_MODE".into(), FlatEntry::new(EntryKind::Blob, id))])
        };
        repo.set_progress(&merge).unwrap();
        assert_eq!(repo.progress().unwrap(), merge);
        assert!(!git.join("rebase-merge").exists() && !git.join("ORIG_HEAD").exists());
        repo.set_progress(&rebase).unwrap();
        assert_eq!(repo.progress().unwrap(), rebase);
        assert_eq!(std::fs::read(git.join("rebase-merge/sub/x")).unwrap(), b"a\r\nb");
        // What can't be read leaves everything as it is.
        let gone = progress(&["MERGE_HEAD"]);
        assert!(repo.set_progress(&gone).is_err());
        assert_eq!(repo.progress().unwrap(), rebase);
        repo.set_progress(&FlatTree::new()).unwrap();
        assert!(repo.progress().unwrap().is_empty());
    }
}
