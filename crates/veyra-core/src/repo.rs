//! Opening, initialising and inspecting repositories.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};

/// A Git repository opened through gitoxide.
pub struct Repo {
    pub(crate) git: gix::Repository,
    /// Conflicts resolved automatically (structurally or from recorded resolutions) since the
    /// last `take_auto_resolutions` call.
    pub(crate) auto_resolutions: std::sync::Mutex<Vec<crate::semantic::AutoResolution>>,
    /// What became of changes that `--autostash` had put aside, since the last `take_autostashes` call.
    pub(crate) autostashes: std::sync::Mutex<Vec<crate::autostash::Autostash>>,
    /// What the configuration said about branches that were deleted, since the last `take_branch_settings` call.
    pub(crate) branch_settings: std::sync::Mutex<Vec<crate::refs::BranchSettings>>,
    /// While a command runs: the checkpoint before it, and the files that were saved since.
    pub(crate) saving: std::sync::Mutex<Option<crate::saving::Saving>>,
    /// Another file to use as the index, see [`Self::with_index_file`].
    index_file: Option<PathBuf>,
    /// See [`Self::short_id`].
    pub(crate) short_ids: crate::listing::ShortIds,
}

/// Where `HEAD` points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadState {
    /// `HEAD` is a symbolic reference to a branch, which may not exist yet (unborn).
    Branch { name: BString, target: Option<ObjectId> },
    /// `HEAD` points directly at a commit.
    Detached(ObjectId),
}

impl HeadState {
    /// The commit `HEAD` resolves to, if any.
    pub fn commit(&self) -> Option<ObjectId> {
        match self {
            HeadState::Branch { target, .. } => *target,
            HeadState::Detached(id) => Some(*id),
        }
    }

    /// The short branch name (`main` for `refs/heads/main`), if on a branch.
    pub fn branch_short(&self) -> Option<&str> {
        match self {
            HeadState::Branch { name, .. } => name.to_str().ok().map(|n| n.strip_prefix("refs/heads/").unwrap_or(n)),
            HeadState::Detached(_) => None,
        }
    }
}

impl Repo {
    /// Find the repository containing `start` (or one of its parents).
    pub fn discover(start: &Path) -> Result<Self> {
        let git = gix::discover(start).map_err(|err| {
            anyhow!("not a git repository (or any of the parent directories): {}\n  cause: {err}", start.display())
        })?;
        check_supported(&git)?;
        Ok(Self::from_gix(git))
    }

    /// Open the repository at exactly `path`.
    pub fn open(path: &Path) -> Result<Self> {
        let git = gix::open(path).with_context(|| format!("could not open repository at {}", path.display()))?;
        check_supported(&git)?;
        Ok(Self::from_gix(git))
    }

    /// Initialise a new repository with a worktree at `path`.
    pub fn init(path: &Path, initial_branch: Option<&str>) -> Result<Self> {
        Self::init_with_format(path, initial_branch, None)
    }

    /// Initialise a new repository, optionally with SHA-256 object ids (`--object-format sha256`).
    pub fn init_with_format(
        path: &Path,
        initial_branch: Option<&str>,
        object_hash: Option<gix::hash::Kind>,
    ) -> Result<Self> {
        std::fs::create_dir_all(path).with_context(|| format!("could not create {}", path.display()))?;
        let git = match object_hash {
            None => gix::init(path),
            Some(kind) => gix::ThreadSafeRepository::init_opts(
                path,
                gix::create::Kind::WithWorktree,
                gix::create::Options { object_hash: Some(kind), ..Default::default() },
                gix::open::Options::default(),
            )
            .map(|r| r.to_thread_local()),
        }
        .with_context(|| format!("could not initialise repository at {}", path.display()))?;
        let repo = Self::from_gix(git);
        if let Some(branch) = initial_branch {
            let name = crate::refs::branch_full_name(branch)?;
            repo.set_head_symbolic(&name, "veyra init")?;
        }
        Ok(repo)
    }

    /// Wrap an already opened gitoxide repository.
    pub fn from_gix(git: gix::Repository) -> Self {
        Repo {
            git,
            auto_resolutions: Default::default(),
            autostashes: Default::default(),
            branch_settings: Default::default(),
            saving: Default::default(),
            index_file: None,
            short_ids: Default::default(),
        }
    }

    /// The same repository, but with the index in `file`, also for hooks. (gitoxide has a setting for that, but there
    /// the environment comes first.)
    pub(crate) fn with_index_file(&self, file: PathBuf) -> Self {
        Repo { index_file: Some(file), ..Self::from_gix(self.git.clone()) }
    }

    /// Access the underlying gitoxide repository.
    pub fn git(&self) -> &gix::Repository {
        &self.git
    }

    /// Re-read configuration and caches after on-disk changes (e.g. config edits).
    pub fn reload(&mut self) -> Result<()> {
        let path = self.git.path().to_owned();
        self.git = gix::open(&path)?;
        Ok(())
    }

    /// The worktree root, or an error for bare repositories.
    pub fn workdir(&self) -> Result<&Path> {
        self.git.workdir().ok_or_else(|| anyhow!("this operation needs a working tree, but the repository is bare"))
    }

    /// The `.git` directory of this worktree.
    pub fn git_dir(&self) -> &Path {
        self.git.git_dir()
    }

    /// The directory shared by all worktrees (equal to `git_dir` for the main worktree).
    pub fn common_dir(&self) -> &Path {
        self.git.common_dir()
    }

    /// Where Veyra keeps its local, never-pushed state.
    pub fn veyra_dir(&self) -> PathBuf {
        // Each linked worktree keeps its own journal: their HEADs, indexes and files are separate.
        match self.linked_worktree_id() {
            Some(_) => self.git_dir().join("veyra"),
            None => self.common_dir().join("veyra"),
        }
    }

    /// The id of this linked worktree (`.git/worktrees/<id>`), or `None` for the main worktree.
    pub fn linked_worktree_id(&self) -> Option<String> {
        let (git_dir, common) = (self.git_dir(), self.common_dir());
        if git_dir == common || std::fs::canonicalize(git_dir).ok() == std::fs::canonicalize(common).ok() {
            return None;
        }
        git_dir.file_name().map(|n| n.to_string_lossy().into_owned())
    }

    /// The ref that keeps this worktree's journal objects alive: `refs/veyra/keep`, or
    /// `refs/veyra/keep-<id>` for a linked worktree.
    pub fn keep_ref(&self) -> String {
        match self.linked_worktree_id() {
            Some(id) => format!("refs/veyra/keep-{id}"),
            None => "refs/veyra/keep".into(),
        }
    }

    /// Path to the index file.
    pub fn index_path(&self) -> PathBuf {
        self.index_file.clone().unwrap_or_else(|| self.git.index_path())
    }

    /// Is this not the index of the working tree, but one from [`Self::with_index_file`]?
    pub(crate) fn has_index_of_its_own(&self) -> bool {
        self.index_file.is_some()
    }

    pub fn object_hash(&self) -> gix::hash::Kind {
        self.git.object_hash()
    }

    pub fn empty_tree_id(&self) -> ObjectId {
        ObjectId::empty_tree(self.git.object_hash())
    }

    /// Current state of `HEAD`.
    pub fn head_state(&self) -> Result<HeadState> {
        let head = self.git.head().context("could not read HEAD")?;
        Ok(match head.kind {
            gix::head::Kind::Symbolic(reference) => {
                let target = match reference.target {
                    gix::refs::Target::Object(id) => Some(id),
                    gix::refs::Target::Symbolic(_) => {
                        let mut r = self.git.find_reference(reference.name.as_ref())?;
                        Some(r.peel_to_id()?.detach())
                    }
                };
                HeadState::Branch { name: reference.name.as_bstr().to_owned(), target }
            }
            gix::head::Kind::Unborn(name) => HeadState::Branch { name: name.as_bstr().to_owned(), target: None },
            gix::head::Kind::Detached { target, peeled } => HeadState::Detached(peeled.unwrap_or(target)),
        })
    }

    /// The commit `HEAD` points to, or `None` if the current branch is unborn.
    pub fn head_commit_id(&self) -> Result<Option<ObjectId>> {
        Ok(self.head_state()?.commit())
    }

    /// The tree of `HEAD`, or the empty tree if unborn.
    pub fn head_tree_id(&self) -> Result<ObjectId> {
        match self.head_commit_id()? {
            Some(id) => self.commit_tree_id(id),
            None => Ok(self.empty_tree_id()),
        }
    }

    /// The tree a commit points to.
    pub fn commit_tree_id(&self, commit: ObjectId) -> Result<ObjectId> {
        let commit = self.git.find_commit(commit).with_context(|| format!("{commit} is not a commit"))?;
        Ok(commit.tree_id()?.detach())
    }

    /// Resolve any revision spec (`HEAD~2`, `main`, `v1.0^{tree}`, abbreviated ids…) to an object id.
    pub fn rev_parse(&self, spec: &str) -> Result<ObjectId> {
        let found = self.git.rev_parse(spec).or_else(|err| {
            // (gitoxide doesn't know upstreams that are branches here.)
            let named = self.with_local_upstream(spec).and_then(|spec| self.git.rev_parse(&*spec).ok());
            named.ok_or(err)
        });
        let found = found.map_err(|err| {
            if crate::magic::is_certainly_magic(spec) {
                return anyhow!(
                    "'{spec}' is a path with Git's pathspec magic, not a revision\n  hint: put `--` before paths"
                );
            }
            anyhow!("unknown revision '{spec}': {err}")
        })?;
        match found.single() {
            Some(id) => Ok(id.detach()),
            None => bail!("'{spec}' is a range of commits, but a single revision is needed here"),
        }
    }

    /// `spec` with the name of the branch here that `<branch>@{upstream}` at its start means.
    fn with_local_upstream(&self, spec: &str) -> Option<String> {
        let lower = spec.to_ascii_lowercase();
        let (at, end) = ["@{u}", "@{upstream}"].iter().find_map(|name| Some((lower.find(name)?, name.len())))?;
        let branch = match &spec[..at] {
            "" | "HEAD" => self.head_state().ok()?.branch_short()?.to_owned(),
            name => name.to_owned(),
        };
        let is_here = self.config_get(&format!("branch.{branch}.remote")).as_deref() == Some(".");
        let upstream = self.config_get(&format!("branch.{branch}.merge")).filter(|_| is_here)?;
        Some(format!("{upstream}{}", &spec[at + end..]))
    }

    /// Resolve a revision spec and peel it to a commit.
    pub fn rev_parse_commit(&self, spec: &str) -> Result<ObjectId> {
        let id = self.rev_parse(spec)?;
        let object = self.git.find_object(id)?;
        let commit = object
            .peel_to_kind(gix::object::Kind::Commit)
            .map_err(|_| anyhow!("'{spec}' does not point to a commit"))?;
        Ok(commit.id)
    }

    /// Resolve a revision spec and peel it to a tree.
    pub fn rev_parse_tree(&self, spec: &str) -> Result<ObjectId> {
        let id = self.rev_parse(spec)?;
        let object = self.git.find_object(id)?;
        if object.kind == gix::object::Kind::Tree {
            return Ok(id);
        }
        // Take the tree id from the commit without loading the tree, which a partial clone may
        // not have yet (it's fetched when the tree is read).
        if let Ok(commit) = object.peel_to_kind(gix::object::Kind::Commit) {
            return self.commit_tree_id(commit.id);
        }
        let tree = self
            .git
            .find_object(id)?
            .peel_to_kind(gix::object::Kind::Tree)
            .map_err(|_| anyhow!("'{spec}' does not point to a tree"))?;
        Ok(tree.id)
    }

    /// Point `HEAD` at the branch `full_name` (which may not exist yet).
    pub fn set_head_symbolic(&self, full_name: &str, reflog: &str) -> Result<()> {
        self.set_symbolic_ref("HEAD", full_name, reflog)
    }

    /// Point `HEAD` directly at `commit`.
    pub fn set_head_detached(&self, commit: ObjectId, reflog: &str) -> Result<()> {
        use gix::refs::transaction::{PreviousValue, RefEdit};
        self.git.edit_reference(RefEdit::update(
            "HEAD".try_into().expect("valid"),
            commit,
            PreviousValue::Any,
            reflog,
        ))?;
        Ok(())
    }

    /// The configured identity as `(name, email)`, if both are set.
    pub fn identity(&self) -> Option<(String, String)> {
        let committer = self.git.committer()?.ok()?;
        Some((committer.name.to_string(), committer.email.to_string()))
    }

    /// Fail with an actionable message unless `user.name` and `user.email` are configured.
    pub fn require_identity(&self) -> Result<()> {
        if self.identity().is_none() {
            bail!(
                "author identity unknown\n\n  Tell Veyra (and Git) who you are:\n\n    veyra config --global user.name \"Your Name\"\n    veyra config --global user.email \"you@example.com\""
            );
        }
        Ok(())
    }

    /// Git's in-progress operation (merge, rebase, cherry-pick, …), if any.
    pub fn in_progress(&self) -> Option<String> {
        self.git.state().map(|s| format!("{s:?}"))
    }

    /// Read a blob's raw (git-internal) content.
    pub fn read_blob(&self, id: ObjectId) -> Result<Vec<u8>> {
        match self.git.find_blob(id) {
            Ok(blob) => Ok(blob.data.clone()),
            // A partial clone: fetch the blob from the promisor remote, then read it.
            Err(_) if self.is_partial() && !self.git.has_object(id) => {
                self.ensure_objects([id])?;
                Ok(self
                    .git
                    .find_blob(id)
                    .with_context(|| format!("missing blob {id} (not on the promisor remote either)"))?
                    .data
                    .clone())
            }
            Err(e) => Err(anyhow::Error::from(e).context(format!("missing blob {id}"))),
        }
    }

    /// Write raw bytes as a blob.
    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId> {
        Ok(self.git.write_blob(data)?.detach())
    }

    /// Is `ancestor` reachable from `descendant` (or equal to it)?
    pub fn is_ancestor(&self, ancestor: ObjectId, descendant: ObjectId) -> Result<bool> {
        if ancestor == descendant {
            return Ok(true);
        }
        match self.git.merge_base(ancestor, descendant) {
            Ok(base) => Ok(base.map(|b| b.detach()) == Some(ancestor)),
            Err(_) => Ok(false),
        }
    }

    /// A worktree-relative path for display, using the platform separator.
    pub fn display_path(&self, rela: &gix::bstr::BStr) -> String {
        rela.to_str_lossy().into_owned()
    }

    /// Convert a user-supplied filesystem path (relative to `cwd`) into a repository-relative path.
    /// Neither the path nor the directories it is in have to exist. A path that names a link is the
    /// link, wherever that leads. Fails if the path is outside the repository or goes through a link
    /// in it: what is below a link is somewhere else.
    pub fn to_repo_path(&self, cwd: &Path, user_path: &str) -> Result<BString> {
        crate::worktree::refuse_empty(user_path)?;
        let workdir = std::fs::canonicalize(self.workdir()?)?;
        let outside = || anyhow!("'{user_path}' is outside the repository at {}", without_verbatim_prefix(&workdir));
        // `..` is relative to where the current directory really is.
        let mut abs = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned()).join(user_path);
        if abs.is_relative() {
            abs = std::env::current_dir()?.join(abs);
        }
        let abs = normalize_lexically(&abs);

        if let Some(below) = path_below(&abs, &workdir) {
            let mut dir = workdir.clone();
            let mut names = below.components().peekable();
            while let Some(name) = names.next() {
                dir.push(name);
                // `link/` asks for the directory it leads to.
                if names.peek().is_none() && !names_a_directory(user_path) {
                    break;
                }
                match std::fs::symlink_metadata(&dir) {
                    Ok(md) if md.is_symlink() => match std::fs::canonicalize(&dir) {
                        Err(_) => bail!("'{user_path}' goes through a broken link: {}", without_verbatim_prefix(&dir)),
                        Ok(target) if !target.starts_with(&workdir) => return Err(outside()),
                        Ok(_) => bail!(
                            "'{user_path}' is beyond a symbolic link: {}\n  hint: name the file by the path it really has",
                            without_verbatim_prefix(&dir)
                        ),
                    },
                    Ok(_) => {}
                    Err(_) => break, // nothing there, so nothing below it either
                }
            }
        }

        // The link itself, if it is one in the repository. (One elsewhere may lead into it.)
        let link = match (abs.parent(), abs.file_name()) {
            (Some(parent), Some(name)) if std::fs::symlink_metadata(&abs).is_ok_and(|md| md.is_symlink()) => {
                std::fs::canonicalize(parent)
                    .ok()
                    .filter(|dir| dir.starts_with(&workdir))
                    .map(|dir| dir.join(name_on_disk(&dir, name)))
            }
            _ => None,
        };
        let real = match link {
            Some(link) => link,
            None => canonicalize_existing(&abs, user_path)?,
        };
        let rel = real.strip_prefix(&workdir).map_err(|_| outside())?;
        let mut out = String::new();
        for (i, comp) in rel.components().enumerate() {
            if i > 0 {
                out.push('/');
            }
            out.push_str(&comp.as_os_str().to_string_lossy());
        }
        Ok(out.into())
    }
}

/// The part of `path` (absolute, without `.` or `..`) that is below `workdir` (canonical), as it is
/// written, also if the way to `workdir` leads through links. `None` if `path` doesn't pass `workdir`.
fn path_below<'p>(path: &'p Path, workdir: &Path) -> Option<&'p Path> {
    if let Ok(below) = path.strip_prefix(workdir) {
        return Some(below);
    }
    let passes = path.ancestors().filter(|dir| std::fs::canonicalize(dir).is_ok_and(|real| real == *workdir));
    path.strip_prefix(passes.last()?).ok()
}

/// Is `path` written in a way (`dir/`, `dir/.`) that only a directory can have?
pub(crate) fn names_a_directory(path: &str) -> bool {
    let path = path.strip_suffix('.').unwrap_or(path);
    path.ends_with(std::path::is_separator)
}

/// How the file `name`, which exists in `dir`, is spelled there: file systems that ignore case also
/// find it by another spelling.
fn name_on_disk(dir: &Path, name: &std::ffi::OsStr) -> std::ffi::OsString {
    let names: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
    let folded = name.to_string_lossy().to_lowercase();
    if names.iter().any(|n| n == name) {
        return name.to_owned();
    }
    names.into_iter().find(|n| n.to_string_lossy().to_lowercase() == folded).unwrap_or_else(|| name.to_owned())
}

/// Is `path` below a symbolic link in the working tree at `workdir`? Such a path isn't what is
/// tracked under that name: Git takes a tracked file there as deleted.
///
/// Windows also has junctions, which Git takes as directories. They can't be told from symbolic links
/// with an absolute target, so those are not counted here.
pub(crate) fn is_beyond_symlink(workdir: &Path, path: &gix::bstr::BStr) -> Result<bool> {
    let path = fs_path(path)?;
    let mut parents: Vec<&Path> = path.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()).collect();
    parents.reverse();
    Ok(parents.into_iter().any(|dir| is_certainly_symlink(&workdir.join(dir))))
}

/// Is `path` a symbolic link and, on Windows, certainly not a junction? See [`is_beyond_symlink`].
pub(crate) fn is_certainly_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|md| md.is_symlink())
        && (cfg!(not(windows)) || std::fs::read_link(path).is_ok_and(|target| target.is_relative()))
}

/// The target of the link at `path` as Git stores it, with `/` on every platform.
pub(crate) fn read_link_as_git(path: &Path) -> Result<Vec<u8>> {
    let target = gix::path::into_bstr(std::fs::read_link(path)?)?;
    Ok(gix::path::to_unix_separators_on_windows(target).into_owned().into())
}

/// Canonicalise the part of `path` that exists, and append the rest as it is. `path` is absolute and
/// has no `.` or `..`; `user_path` is how the user wrote it.
fn canonicalize_existing(path: &Path, user_path: &str) -> Result<PathBuf> {
    for ancestor in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(ancestor) {
            return Ok(match path.strip_prefix(ancestor) {
                Ok(missing) if !missing.as_os_str().is_empty() => real.join(missing),
                _ => real,
            });
        }
        // The path itself may be a broken link, which can be tracked. But what is below one is
        // wherever the link points, not here.
        if ancestor != path && std::fs::symlink_metadata(ancestor).is_ok_and(|md| md.is_symlink()) {
            bail!("'{user_path}' goes through a broken link: {}", ancestor.display());
        }
    }
    Ok(path.to_owned())
}

/// A canonical path for display. On Windows those start with `\\?\` (or `\\?\UNC\`), which nobody
/// types.
fn without_verbatim_prefix(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    }
}

/// Resolve `.` and `..` components without touching the filesystem.
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Convert a repository-relative, slash-separated path into a native relative path.
pub(crate) fn fs_path(path: &gix::bstr::BStr) -> Result<PathBuf> {
    Ok(gix::path::from_bstr(path)
        .map_err(|e| anyhow!("path {path:?} cannot be represented on this platform: {e}"))?
        .into_owned())
}

/// Refuse repository formats Veyra can't read correctly, and say how to convert them.
fn check_supported(git: &gix::Repository) -> Result<()> {
    let storage = git.config_snapshot().string("extensions.refStorage").map(|s| s.to_str_lossy().to_ascii_lowercase());
    if let Some(storage) = storage
        && storage != "files"
    {
        bail!(
            "this repository stores its references as `{storage}`, which Veyra can't read yet\n  hint: convert it to the classic format with `git refs migrate --ref-format=files` (Git 2.46+); Git works the same afterwards"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(&dir.path().join("repo"), Some("main")).unwrap();
        std::fs::create_dir_all(dir.path().join("repo/sub")).unwrap();
        std::fs::write(dir.path().join("repo/file"), "").unwrap();
        (dir, repo)
    }

    #[test]
    fn a_path_in_missing_directories_is_still_a_path_in_the_repository() {
        let (dir, repo) = repo();
        let root = dir.path().join("repo");
        for (cwd, path) in [
            ("", "a/b/c/d"),
            ("", "./a/b/./c/d"),
            ("", "a/b/x/../c/d"),
            ("", "missing/../a/b/c/d"),
            ("sub", "../a/b/c/d"),
            ("sub", "../../repo/a/b/c/d"),
        ] {
            assert_eq!(repo.to_repo_path(&root.join(cwd), path).unwrap(), "a/b/c/d", "{path} in {cwd:?}");
        }
        let absolute = root.join("a/b/c/d");
        assert_eq!(repo.to_repo_path(&root, absolute.to_str().unwrap()).unwrap(), "a/b/c/d");
        assert_eq!(repo.to_repo_path(&root.join("sub"), "a/b").unwrap(), "sub/a/b");
        // A file where a directory was.
        assert_eq!(repo.to_repo_path(&root, "file/a/b").unwrap(), "file/a/b");
    }

    #[test]
    fn a_path_outside_the_repository_is_refused_also_if_missing() {
        let (dir, repo) = repo();
        let root = dir.path().join("repo");
        let sibling = dir.path().join("repo-2/a/b");
        for path in ["..", "../x", "../missing/a/b", "a/../../missing/b", sibling.to_str().unwrap()] {
            let err = repo.to_repo_path(&root, path).unwrap_err().to_string();
            assert!(err.contains("outside the repository"), "{path}: {err}");
            assert!(!err.contains(r"\\?\"), "{err}");
        }
    }

    /// Make a symbolic link, or return false if that isn't permitted (Windows without developer mode).
    fn symlink(target: &str, link: &Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let made = if link.parent().unwrap().join(target).is_dir() {
            std::os::windows::fs::symlink_dir(target.replace('/', "\\"), link)
        } else {
            std::os::windows::fs::symlink_file(target.replace('/', "\\"), link)
        };
        made.is_ok()
    }

    #[test]
    fn a_link_is_itself_and_what_is_below_it_is_refused() {
        let (dir, repo) = repo();
        let root = dir.path().join("repo");
        std::fs::create_dir(dir.path().join("outside")).unwrap();
        for (link, target) in
            [("sub/File", "../file"), ("sub/dir", "../sub"), ("sub/broken", "no/where"), ("sub/out", "../../outside")]
        {
            if !symlink(target, &root.join(link)) {
                return;
            }
            for (cwd, path) in [("", link.to_owned()), ("sub", format!("../{link}")), ("sub/dir", format!("../{link}"))]
            {
                if cwd == "sub/dir" && !root.join(cwd).exists() {
                    continue;
                }
                assert_eq!(repo.to_repo_path(&root.join(cwd), &path).unwrap(), link, "{path} in {cwd:?}");
            }
            let absolute = root.join(link);
            assert_eq!(repo.to_repo_path(&root, absolute.to_str().unwrap()).unwrap(), link);
        }
        for (path, why) in [
            ("sub/dir/x", "beyond a symbolic link"),
            ("sub/dir/", "beyond a symbolic link"),
            ("sub/dir/.", "beyond a symbolic link"),
            ("sub/broken/x", "through a broken link"),
            ("sub/out/", "outside the repository"),
            ("sub/out/x/y", "outside the repository"),
        ] {
            let err = repo.to_repo_path(&root, path).unwrap_err().to_string();
            assert!(err.contains(why) && !err.contains(r"\\?\"), "{path}: {err}");
        }
        // The spelling on disk counts, as for other files.
        if root.join("sub/FILE").is_symlink() {
            assert_eq!(repo.to_repo_path(&root, "sub/FILE").unwrap(), "sub/File");
        }

        // Links outside the repository that lead into it are only a way to get there.
        assert!(symlink("repo", &dir.path().join("alias")) && symlink("repo/sub", &dir.path().join("inner")));
        for (path, expected) in [
            ("alias", ""),
            ("alias/", ""),
            ("alias/file", "file"),
            ("alias/sub/File", "sub/File"),
            ("alias/missing/x", "missing/x"),
            ("inner", "sub"),
            ("inner/broken", "sub/broken"),
        ] {
            let path = dir.path().join(path);
            assert_eq!(repo.to_repo_path(&root, path.to_str().unwrap()).unwrap(), expected, "{}", path.display());
            assert_eq!(repo.to_repo_path(&dir.path().join("alias/sub"), path.to_str().unwrap()).unwrap(), expected);
        }
        let through = dir.path().join("alias/sub/dir/x");
        assert!(repo.to_repo_path(&root, through.to_str().unwrap()).is_err());
    }

    #[test]
    fn canonical_paths_are_shown_as_people_write_them() {
        for (path, shown) in [
            (r"\\?\C:\work\repo", r"C:\work\repo"),
            (r"\\?\UNC\server\share\repo", r"\\server\share\repo"),
            ("/work/repo", "/work/repo"),
        ] {
            assert_eq!(without_verbatim_prefix(Path::new(path)), shown);
        }
    }
}
