//! Linked worktrees (`git worktree`), via gitoxide's implementation of Git's layout:
//! `<common-dir>/worktrees/<id>/{HEAD,commondir,gitdir,index}` plus a `.git` file in the
//! worktree pointing back. Each linked worktree has its own Veyra journal (see `veyra_dir`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};

use crate::saving::{MAX_SAVED_FILE, Spellings};
use crate::worktree::SnapshotOptions;
use crate::{FlatTree, HeadState, IndexMarks, Repo};

static NEVER: AtomicBool = AtomicBool::new(false);

/// One worktree, main or linked.
#[derive(Debug, Clone)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    /// `None` for the main worktree.
    pub id: Option<String>,
    pub branch: Option<String>,
    pub head: Option<ObjectId>,
    pub locked: bool,
    /// The worktree directory is gone; `worktree prune` will remove its bookkeeping.
    pub prunable: bool,
}

/// A branch that a worktree relies on.
#[derive(Debug, Clone)]
pub struct BranchInUse {
    /// Its short name.
    pub branch: String,
    pub path: PathBuf,
    /// What it is doing there, such as "checked out".
    pub how: &'static str,
}

/// What to check out in a new worktree.
#[derive(Debug, Clone)]
pub enum NewWorktreeHead {
    /// An existing branch (`refs/heads/<name>`).
    Branch(String),
    /// Create this branch at `start` first.
    NewBranch { name: String, start: ObjectId },
    /// Detach at a commit.
    Detached(ObjectId),
}

/// Ignored directories with more files than this aren't saved when a worktree is removed. Neither are they if they
/// have more than [`MAX_SAVED_SIZE`] times `veyra.checkpointMaxFileSize` bytes, all together.
const MAX_SAVED_FILES: usize = 5000;
const MAX_SAVED_SIZE: u64 = 10;

/// Where a linked worktree is.
#[derive(Debug, Clone)]
pub struct LinkedPlace {
    pub path: PathBuf,
    /// Its name in `.git/worktrees`.
    pub id: String,
    /// `.git/worktrees/<id>`.
    pub git_dir: PathBuf,
}

/// The files of a worktree that a snapshot of it lacks.
#[derive(Debug, Default)]
pub struct NotInSnapshot {
    /// These can be saved.
    pub files: Vec<BString>,
    /// These can't, or are too many. The names of directories end with a slash.
    pub lost: Vec<BString>,
}

/// An ignored directory.
#[derive(Default)]
struct Directory {
    files: Vec<BString>,
    size: u64,
    lost: Vec<BString>,
}

fn info_for(repo: &gix::Repository, path: PathBuf, id: Option<String>, locked: bool) -> WorktreeInfo {
    let wrapped = Repo::from_gix(repo.clone());
    let (branch, head) = match wrapped.head_state() {
        Ok(HeadState::Branch { name, target }) => (Some(crate::refs::shorten(&name.to_str_lossy()).to_owned()), target),
        Ok(HeadState::Detached(id)) => (None, Some(id)),
        Err(_) => (None, None),
    };
    WorktreeInfo { path, id, branch, head, locked, prunable: false }
}

impl Repo {
    /// The repository of the main worktree (this repository, when it is the main one).
    fn main_gix(&self) -> Result<gix::Repository> {
        Ok(self.git.main_repo()?)
    }

    /// All worktrees: the main one first, then linked ones.
    pub fn worktree_list(&self) -> Result<Vec<WorktreeInfo>> {
        let main = self.main_gix()?;
        let mut out = Vec::new();
        if let Some(w) = main.workdir() {
            out.push(info_for(&main, w.to_owned(), None, false));
        }
        for proxy in main.worktrees()? {
            let id = proxy.id().map(|i| i.to_str_lossy().into_owned()).ok();
            let locked = proxy.is_locked();
            let prunable = proxy.is_prunable();
            let path = proxy.base().unwrap_or_default();
            if prunable {
                out.push(WorktreeInfo { path, id, branch: None, head: None, locked, prunable: true });
                continue;
            }
            match proxy.into_repo_with_possibly_inaccessible_worktree() {
                Ok(repo) => out.push(info_for(&repo, path, id, locked)),
                Err(_) => out.push(WorktreeInfo { path, id, branch: None, head: None, locked, prunable: true }),
            }
        }
        Ok(out)
    }

    /// The branches that must not move behind the back of a worktree, because they are checked out there, or will be again
    /// after what is in progress there.
    pub fn branches_in_use(&self) -> Result<Vec<BranchInUse>> {
        let main = self.main_gix()?.git_dir().to_owned();
        let mut out = Vec::new();
        for worktree in self.worktree_list()? {
            let dir = worktree.id.as_ref().map_or_else(|| main.clone(), |id| main.join("worktrees").join(id));
            let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok().map(|text| text.trim().to_owned());
            let rebased = ["rebase-merge/head-name", "rebase-apply/head-name"].into_iter().find_map(read);
            let rebased = rebased.and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned));
            // (Also if the folder is gone, as it can be for a while if it is on another drive.)
            let head = read("HEAD").and_then(|head| Some(head.strip_prefix("ref: refs/heads/")?.to_owned()));
            let branch = worktree.branch.or(head);
            for (branch, how) in
                [(branch, "checked out"), (rebased, "being rebased"), (read("BISECT_START"), "being bisected")]
            {
                let path = worktree.path.clone();
                out.extend(branch.map(|branch| BranchInUse { branch, path, how }));
            }
        }
        Ok(out)
    }

    /// Create a linked worktree at `dest` and check `head` out there.
    pub fn worktree_add(&self, dest: &Path, head: NewWorktreeHead) -> Result<PathBuf> {
        let main = self.main_gix()?;
        let head = match head {
            NewWorktreeHead::Branch(name) => {
                let full = crate::refs::branch_full_name(&name)?;
                if self.ref_target(&full)?.is_none() {
                    bail!("branch '{name}' does not exist\n  hint: use -b {name} to create it");
                }
                gix::worktree::add::Head::Attached(full.as_str().try_into()?)
            }
            NewWorktreeHead::NewBranch { name, start } => {
                let full = crate::refs::branch_full_name(&name)?;
                if self.ref_target(&full)?.is_some() {
                    bail!("a branch named '{name}' already exists");
                }
                self.set_ref(&full, start, Some(None), &format!("branch: Created for worktree {}", dest.display()))?;
                gix::worktree::add::Head::Attached(full.as_str().try_into()?)
            }
            NewWorktreeHead::Detached(id) => gix::worktree::add::Head::Detached(id),
        };
        let (repo, _) = main
            .add_worktree(dest, head, gix::progress::Discard, &NEVER)
            .map_err(|e| anyhow!("could not add the worktree: {e}"))?;
        Ok(repo.workdir().map(Path::to_path_buf).unwrap_or_else(|| dest.to_owned()))
    }

    /// The repository of the main worktree.
    pub fn main_repo(&self) -> Result<Repo> {
        Ok(Repo::from_gix(self.main_gix()?))
    }

    /// The linked worktree that `target` names: a path, or the end of one if it is unique.
    pub fn linked_worktree(&self, target: &Path) -> Result<LinkedPlace> {
        let main = self.main_gix()?;
        let found = main.prepare_remove_worktree(target).map_err(|e| anyhow!("{e}"))?;
        let git_dir = found.repository().map_err(|e| anyhow!("{e}"))?.git_dir().to_owned();
        let id = git_dir.file_name().context("a worktree without a name")?.to_string_lossy().into_owned();
        Ok(LinkedPlace { path: found.base().to_owned(), id, git_dir })
    }

    /// The linked worktrees whose directories are gone, and which aren't locked.
    pub fn prunable_worktrees(&self) -> Result<Vec<LinkedPlace>> {
        let main = self.main_gix()?;
        let mut out = Vec::new();
        for proxy in main.worktrees()?.into_iter().filter(|p| p.is_prunable() && !p.is_locked()) {
            let id = proxy.id()?.to_str_lossy().into_owned();
            let path = proxy.base().unwrap_or_default();
            out.push(LinkedPlace { path, id, git_dir: proxy.git_dir().to_owned() });
        }
        Ok(out)
    }

    /// Save what Git (and Veyra) keep about a linked worktree in `.git/worktrees/<id>`.
    pub fn save_worktree_notes(&self, git_dir: &Path) -> Result<FlatTree> {
        self.save_files_below(git_dir)
    }

    /// Where the notes about the linked worktree `id` are, or would be.
    pub fn worktree_notes_dir(&self, id: &str) -> PathBuf {
        self.common_dir().join("worktrees").join(id)
    }

    /// Make a linked worktree again from its notes. With `files`, also the directory, with the file `.git` that says
    /// `git_file`, and with these files, which are written with the attributes in `attributes`. There must be nothing at
    /// either place. If this fails, there is nothing afterwards.
    pub fn worktree_add_again(
        &self,
        path: &Path,
        id: &str,
        notes: &FlatTree,
        directory: Option<(&str, &FlatTree, &FlatTree)>,
    ) -> Result<()> {
        let dir = self.worktree_notes_dir(id);
        if dir.exists() {
            bail!("{} exists", dir.display());
        }
        // (If something fails, all that is there is deleted again.)
        if directory.is_some() && !is_free(path) {
            bail!("there is something at {}, and it isn't empty", path.display());
        }
        let result = (|| -> Result<()> {
            for (name, entry) in notes {
                let file = dir.join(crate::repo::fs_path(name.as_ref())?);
                std::fs::create_dir_all(file.parent().context("a file without a directory")?)?;
                let mut content = self.read_blob(entry.id)?;
                if name.starts_with(b"logs/") {
                    content = self.reflog_of_what_is_there(&content);
                }
                std::fs::write(&file, content).with_context(|| format!("could not write {}", file.display()))?;
            }
            let Some((git_file, files, attributes)) = directory else { return Ok(()) };
            std::fs::create_dir_all(path).with_context(|| format!("could not create {}", path.display()))?;
            std::fs::write(path.join(".git"), git_file)?;
            let linked = Repo::open(path)?;
            let changes: Vec<_> = files.iter().map(|(p, e)| (p.clone(), Some(*e))).collect();
            let attributes = crate::worktree::AttributeSource::Target(attributes);
            let mut stats = linked.write_worktree_with(&changes, attributes, None)?;
            // The index is the one from then, but the files are new.
            let staged = linked.flat_index()?;
            stats.retain(|file, _| files.get(file) == staged.get(file));
            linked.update_index_entries(&IndexMarks::default(), &stats)
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            if directory.is_some() {
                let _ = std::fs::remove_dir_all(path);
            }
        }
        result
    }

    /// The lines of a reflog about commits that still exist.
    fn reflog_of_what_is_there(&self, log: &[u8]) -> Vec<u8> {
        let is_there = |hex: Option<&[u8]>| {
            hex.and_then(|hex| ObjectId::from_hex(hex).ok()).is_some_and(|id| id.is_null() || self.git.has_object(id))
        };
        let mut out = Vec::new();
        for line in log.lines_with_terminator() {
            let mut words = line.split(|b| *b == b' ');
            if is_there(words.next()) && is_there(words.next()) {
                out.extend_from_slice(line);
            }
        }
        out
    }

    /// The files in this worktree that aren't in `snapshot`, or that are `unsaved` (not in it as they are). An ignored
    /// directory counts as lost as a whole if saving it would take too long.
    pub fn files_not_in(
        &self,
        snapshot: &FlatTree,
        unsaved: &BTreeSet<BString>,
        options: &SnapshotOptions,
    ) -> Result<NotInSnapshot> {
        let walk = Walk {
            workdir: self.workdir()?.to_owned(),
            has_links: self.git.filesystem_options()?.symlink,
            snapshot,
            names: Spellings::of(self, snapshot)?,
            unsaved,
            options,
        };
        let mut out = NotInSnapshot::default();
        let mut directories = Vec::new();
        walk.known(&BString::default(), &mut out, &mut directories)?;
        // Small ones first, so that one large directory doesn't keep the others from being saved.
        directories.sort_by_key(|(_, d): &(BString, Directory)| d.size);
        let (mut files, mut size) = (MAX_SAVED_FILES, walk.max_size());
        for (name, directory) in directories {
            if directory.files.len() > files || directory.size > size {
                out.lost.push(name);
                continue;
            }
            files -= directory.files.len();
            size -= directory.size;
            out.files.extend(directory.files);
            out.lost.extend(directory.lost);
        }
        out.lost.sort();
        Ok(out)
    }

    /// Remove a linked worktree (refusing if it has changes, unless `force`).
    pub fn worktree_remove(&self, target: &Path, force: bool) -> Result<()> {
        let main = self.main_gix()?;
        if cfg!(windows)
            && let Ok(found) = main.prepare_remove_worktree(target)
        {
            check_not_in_use(found.base())?;
        }
        let force =
            if force { gix::worktree::remove::Force::DiscardChanges } else { gix::worktree::remove::Force::Never };
        main.remove_worktree(target, force, gix::progress::Discard)
            .map_err(|e| anyhow!("could not remove the worktree: {e}\n  hint: --force discards its local changes"))?;
        Ok(())
    }

    /// Remove bookkeeping of worktrees whose directories no longer exist.
    pub fn worktree_prune(&self, places: &[LinkedPlace]) -> Result<()> {
        for LinkedPlace { git_dir, .. } in places {
            std::fs::remove_dir_all(git_dir).with_context(|| format!("could not remove {}", git_dir.display()))?;
        }
        Ok(())
    }
}

/// Is there nothing at `path`, or only an empty directory?
pub fn is_free(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => path.symlink_metadata().is_err(),
    }
}

/// Windows doesn't delete a directory that a program is working in. Find out before half of the files are gone: such a
/// directory can't be renamed, either.
fn check_not_in_use(path: &Path) -> Result<()> {
    if !path.is_dir() {
        return Ok(());
    }
    let Some(name) = path.file_name() else { return Ok(()) };
    let other = path.with_file_name(format!(".{}.veyra-removing", name.to_string_lossy()));
    if other.exists() {
        return Ok(());
    }
    // (Virus scanners and the like only hold files for a moment.)
    let rename = |from: &Path, to: &Path, attempts: u32| {
        let mut result = std::fs::rename(from, to);
        for _ in 1..attempts {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            result = std::fs::rename(from, to);
        }
        result
    };
    rename(path, &other, 20).map_err(|e| {
        anyhow!(
            "{} is in use, so it can't be removed: {e}\n  hint: close the programs and shells that are working in it",
            path.display()
        )
    })?;
    rename(&other, path, 200).with_context(|| format!("the worktree is now at {}", other.display()))
}

/// Looks for the files that a snapshot lacks.
struct Walk<'a> {
    workdir: PathBuf,
    has_links: bool,
    snapshot: &'a FlatTree,
    names: Spellings<'a>,
    unsaved: &'a BTreeSet<BString>,
    options: &'a SnapshotOptions,
}

impl Walk<'_> {
    fn max_size(&self) -> u64 {
        self.options.max_file_size.saturating_mul(MAX_SAVED_SIZE)
    }

    /// The entries of a directory: paths from the top, and whether they are directories.
    fn entries(&self, dir: &BString) -> Result<Vec<(BString, std::fs::Metadata)>> {
        let full = self.workdir.join(crate::repo::fs_path(dir.as_ref())?);
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&full).with_context(|| format!("could not read {}", full.display()))? {
            let entry = entry?;
            let mut path = dir.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(&gix::path::os_string_into_bstring(entry.file_name())?);
            if path != ".git" {
                out.push((path, entry.path().symlink_metadata()?));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Can the file be saved?
    fn is_saveable(&self, path: &BString, md: &std::fs::Metadata) -> bool {
        !self.options.excludes(path.as_ref()) && md.len() <= MAX_SAVED_FILE && (self.has_links || !md.is_symlink())
    }

    fn is_repository(&self, dir: &BString) -> Result<bool> {
        Ok(self.workdir.join(crate::repo::fs_path(dir.as_ref())?).join(".git").symlink_metadata().is_ok())
    }

    /// A directory with files that are in the snapshot, or the top.
    fn known(&self, dir: &BString, out: &mut NotInSnapshot, directories: &mut Vec<(BString, Directory)>) -> Result<()> {
        for (path, md) in self.entries(dir)? {
            if !md.is_dir() {
                let is_known = self.names.find(&path).is_some_and(|p| !self.unsaved.contains(p));
                // (A link would come back as a file with the name of its target.)
                if !is_known || (md.is_symlink() && !self.has_links) {
                    if self.is_saveable(&path, &md) { out.files.push(path) } else { out.lost.push(path) }
                }
                continue;
            }
            let below = with_slash(&path);
            if self.is_repository(&path)? {
                out.lost.push(below);
            } else if self.snapshot.range(below.clone()..).next().is_some_and(|(p, _)| p.starts_with(&below)) {
                self.known(&path, out, directories)?;
            } else {
                let mut directory = Directory::default();
                self.unknown(&path, &mut directory)?;
                directories.push((below, directory));
            }
        }
        Ok(())
    }

    /// A directory without such files.
    fn unknown(&self, dir: &BString, out: &mut Directory) -> Result<()> {
        for (path, md) in self.entries(dir)? {
            // (Then it isn't saved, so the rest makes no difference.)
            if out.files.len() > MAX_SAVED_FILES || out.size > self.max_size() {
                return Ok(());
            }
            if md.is_dir() {
                if self.is_repository(&path)? {
                    out.lost.push(with_slash(&path));
                } else {
                    self.unknown(&path, out)?;
                }
            } else if self.is_saveable(&path, &md) {
                out.size += md.len();
                out.files.push(path);
            } else {
                out.lost.push(path);
            }
        }
        Ok(())
    }
}

fn with_slash(path: &BString) -> BString {
    let mut path = path.clone();
    path.push(b'/');
    path
}

#[cfg(test)]
mod tests {
    use gix::objs::tree::EntryKind;

    use super::*;
    use crate::flat::FlatEntry;

    #[test]
    fn a_worktree_is_only_made_again_where_there_is_nothing() {
        let (main, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let repo = Repo::init(main.path(), Some("main")).unwrap();
        let place = other.path().join("linked");
        std::fs::create_dir(&place).unwrap();
        std::fs::write(place.join("mine"), "precious").unwrap();
        // This note can't be read, so making the worktree fails, and what was made is deleted again.
        let missing = FlatEntry::new(EntryKind::Blob, ObjectId::null(gix::hash::Kind::Sha1));
        let (notes, none) = (FlatTree::from([("HEAD".into(), missing)]), FlatTree::new());
        let add = || repo.worktree_add_again(&place, "linked", &notes, Some(("gitdir: x", &none, &none)));
        assert!(add().is_err());
        assert_eq!(std::fs::read_to_string(place.join("mine")).ok().as_deref(), Some("precious"));
        std::fs::remove_file(place.join("mine")).unwrap();
        assert!(add().is_err());
        assert!(!place.exists() && !repo.worktree_notes_dir("linked").exists());
    }
}
