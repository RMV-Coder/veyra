//! What is in progress: a merge, cherry-pick, revert, rebase, `am` or bisection that stopped.
//!
//! Git keeps that in files below its directory, such as `MERGE_HEAD` or `rebase-merge/`, and Veyra uses the same ones.
//! The operation log saves them all, as they are, so that `undo` and `redo` bring back a state with which both tools
//! can go on, also if Git began it and notes things there that Veyra doesn't use.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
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
    ("FETCH_HEAD", false),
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

/// Those that hold the message which is prepared for the next commit.
pub fn messages(progress: &FlatTree) -> [Option<FlatEntry>; 2] {
    ["MERGE_MSG", "SQUASH_MSG"].map(|file| progress.get(BStr::new(file)).copied())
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

/// What is in progress and has to be finished or given up before HEAD goes to another branch. (A bisection isn't in the
/// way: it moves HEAD itself.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    Merge,
    CherryPick,
    Revert,
    Rebase,
    /// `git rebase --apply`, with which Veyra can't go on.
    RebaseApply,
    /// `git am`, neither.
    Am,
}

impl Stopped {
    /// As in "the cherry-pick is over".
    pub fn name(self) -> &'static str {
        match self {
            Stopped::Merge => "merge",
            Stopped::CherryPick => "cherry-pick",
            Stopped::Revert => "revert",
            Stopped::Rebase | Stopped::RebaseApply => "rebase",
            Stopped::Am => "am",
        }
    }

    /// The program that can go on with it, or give it up.
    pub fn tool(self) -> &'static str {
        if matches!(self, Stopped::RebaseApply | Stopped::Am) { "git" } else { "veyra" }
    }

    /// Does it take one commit after the other from another place, to which HEAD goes back at the end?
    pub fn is_rebase(self) -> bool {
        matches!(self, Stopped::Rebase | Stopped::RebaseApply | Stopped::Am)
    }

    /// The error for something that can't be done meanwhile: "cannot `what` while merging", with the ways out.
    pub(crate) fn refusal(self, what: &str) -> anyhow::Error {
        let (tool, name) = (self.tool(), self.name());
        let when = match self {
            Stopped::Merge => "while merging",
            Stopped::CherryPick => "while cherry-picking",
            Stopped::Revert => "while reverting",
            Stopped::Rebase | Stopped::RebaseApply => "while rebasing",
            Stopped::Am => "in the middle of an am session",
        };
        let finish = if self == Stopped::Merge { "veyra commit".into() } else { format!("{tool} {name} --continue") };
        anyhow!(
            "cannot {what} {when}\n  hint: finish the {name} with `{finish}`, or give it up with `{tool} {name} --abort`"
        )
    }
}

/// What the files name: commits that `continue` or `abort` need, and trees.
#[derive(Debug, Default)]
pub struct Named {
    pub commits: Vec<ObjectId>,
    pub trees: Vec<ObjectId>,
}

impl Repo {
    /// What is in progress and would be left behind, or taken along, if HEAD went to another branch.
    pub fn stopped(&self) -> Option<Stopped> {
        let there = |file: &str| self.git_dir().join(file).exists();
        if there("MERGE_HEAD") {
            Some(Stopped::Merge)
        } else if there("rebase-apply/applying") {
            Some(Stopped::Am)
        } else if there("rebase-apply") {
            Some(Stopped::RebaseApply)
        } else if there("rebase-merge") || there("veyra/rebase-state") {
            Some(Stopped::Rebase)
        } else {
            // The commit that stopped may be committed already, and only the rest of the sequence be left.
            self.concluded_by_commit().or_else(|| {
                let todo = std::fs::read_to_string(self.git_dir().join("sequencer/todo")).ok()?;
                todo.lines().find_map(|line| match line.split_whitespace().next()? {
                    "pick" | "p" => Some(Stopped::CherryPick),
                    "revert" => Some(Stopped::Revert),
                    _ => None,
                })
            })
        }
    }

    /// The merge, cherry-pick or revert that the next commit concludes: its message, its author or its parents come
    /// from there.
    pub fn concluded_by_commit(&self) -> Option<Stopped> {
        let files = [
            ("MERGE_HEAD", Stopped::Merge),
            ("CHERRY_PICK_HEAD", Stopped::CherryPick),
            ("REVERT_HEAD", Stopped::Revert),
        ];
        files.into_iter().find(|(file, _)| self.git_dir().join(file).exists()).map(|(_, stopped)| stopped)
    }

    /// Fail with "cannot `what` while …" if something is in progress that has to be finished or given up first.
    pub fn refuse_while_stopped(&self, what: &str) -> Result<()> {
        self.stopped().map_or(Ok(()), |stopped| Err(stopped.refusal(what)))
    }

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
            if path == "ORIG_HEAD" || path == "FETCH_HEAD" {
                // Only notes of where branches were.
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
    use crate::checkout::{OnStopped, SwitchTarget};
    use crate::stash::tests::Fixture;

    fn progress(files: &[&str]) -> FlatTree {
        let id = ObjectId::null(gix::hash::Kind::Sha1);
        files.iter().map(|f| ((*f).into(), FlatEntry::new(EntryKind::Blob, id))).collect()
    }

    /// Only these files say what is in progress: `<path>=<content>`, or a path with `content`.
    fn set(repo: &Repo, files: &[&str], content: &str) {
        repo.set_progress(&FlatTree::new()).unwrap();
        for file in files {
            let (file, content) = file.split_once('=').unwrap_or((file, content));
            let file = repo.git_dir().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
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
    fn what_stopped_is_told_from_the_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repo::init(tmp.path(), Some("main")).unwrap();
        for (files, stopped, concluded) in [
            (&[][..], None, None),
            (&["MERGE_MSG", "SQUASH_MSG", "ORIG_HEAD", "BISECT_START", "BISECT_LOG"], None, None),
            (&["MERGE_HEAD"], Some(Stopped::Merge), Some(Stopped::Merge)),
            // A merge at a commit where a rebase stopped comes first.
            (&["MERGE_HEAD", "rebase-merge/done"], Some(Stopped::Merge), Some(Stopped::Merge)),
            (&["CHERRY_PICK_HEAD", "sequencer/todo=pick 1"], Some(Stopped::CherryPick), Some(Stopped::CherryPick)),
            (&["REVERT_HEAD", "sequencer/todo=revert 1"], Some(Stopped::Revert), Some(Stopped::Revert)),
            (&["sequencer/todo=# Commands\n\np 1 one\nrevert 2"], Some(Stopped::CherryPick), None),
            (&["sequencer/todo=revert 1 pick"], Some(Stopped::Revert), None),
            (&["sequencer/todo="], None, None),
            (&["sequencer/opts"], None, None),
            (&["rebase-merge/done", "REBASE_HEAD"], Some(Stopped::Rebase), None),
            (&["veyra/rebase-state"], Some(Stopped::Rebase), None),
            (&["rebase-apply/rebasing"], Some(Stopped::RebaseApply), None),
            (&["rebase-apply/applying"], Some(Stopped::Am), None),
        ] {
            set(&repo, files, "x\n");
            assert_eq!((repo.stopped(), repo.concluded_by_commit()), (stopped, concluded), "{files:?}");
            assert_eq!(repo.refuse_while_stopped("go").is_ok(), stopped.is_none(), "{files:?}");
        }
        for (stopped, said) in [
            (
                Stopped::Merge,
                "cannot go while merging\n  hint: finish the merge with `veyra commit`, or give it up with `veyra merge --abort`",
            ),
            (
                Stopped::Revert,
                "cannot go while reverting\n  \
                 hint: finish the revert with `veyra revert --continue`, or give it up with `veyra revert --abort`",
            ),
            (
                Stopped::RebaseApply,
                "cannot go while rebasing\n  \
                 hint: finish the rebase with `git rebase --continue`, or give it up with `git rebase --abort`",
            ),
        ] {
            assert_eq!(stopped.refusal("go").to_string(), said);
        }
    }

    /// The next commit must not conclude a merge at another commit than the one where it began.
    #[test]
    fn a_switch_takes_no_merge_along() {
        use OnStopped::{End, GoOn, Refuse};
        let fx = Fixture::new();
        let repo = &fx.repo;
        let other = repo.head_commit_id().unwrap().unwrap();
        fx.commit(&[("z", "z\n")]);
        let here = repo.head_commit_id().unwrap().unwrap();
        let main = SwitchTarget::Branch("refs/heads/main".into());
        for (file, stopped, to, moves, stays) in [
            // What is in progress, and what shall become of it: does HEAD move, and does it stay in progress?
            ("MERGE_HEAD", Refuse, other, false, true),
            ("MERGE_HEAD", Refuse, here, false, true),
            ("MERGE_HEAD", GoOn, other, false, true),
            ("MERGE_HEAD", GoOn, here, true, true),
            ("MERGE_HEAD", End, other, true, false),
            ("MERGE_HEAD", End, here, true, false),
            ("CHERRY_PICK_HEAD", Refuse, other, false, true),
            ("REVERT_HEAD", End, other, true, false),
            ("sequencer/todo=pick 1", Refuse, other, false, true),
            ("sequencer/todo=pick 1", End, other, true, true),
            ("rebase-merge/done", Refuse, here, false, true),
            ("rebase-merge/done", End, other, true, true),
            ("rebase-apply/applying", GoOn, other, false, true),
            ("SQUASH_MSG", Refuse, other, true, false),
            ("BISECT_LOG", Refuse, other, true, true),
        ] {
            for force in [false, true] {
                repo.switch(main.clone(), true).unwrap();
                set(repo, &[file], &format!("{other}\n"));
                let done = repo.switch_with(SwitchTarget::Detach(to), force, stopped);
                let moved = repo.head_state().unwrap().branch_short().is_none();
                let left = !repo.progress().unwrap().is_empty();
                let what = format!("{file}, {stopped:?}, to {to}, force: {force}: {done:?}");
                assert_eq!((done.is_ok(), moved), (moves || force, moves || force), "{what}");
                // (With `force`, what a commit would conclude is over, but not a rebase or bisection.)
                let kept = file.contains('/') || file == "BISECT_LOG";
                assert_eq!(left, if force { kept } else { stays }, "{what}");
            }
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
