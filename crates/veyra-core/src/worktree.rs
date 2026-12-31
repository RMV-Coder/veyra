//! The working tree: status, snapshots, and writing files back through Git's filters.
//!
//! All content that goes *into* the object database passes the clean filter
//! (`core.autocrlf`, `.gitattributes`, `filter.*.clean`), and all content written *out*
//! passes the smudge filter — exactly the pipeline Git itself uses. This is what keeps
//! Veyra and Git agreeing on what is "modified", especially on Windows.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::conflicts::IndexConflicts;
use crate::flat::{self, FlatEntry, FlatTree, PathChange};
use crate::magic::{self, Magic, Wildcards};
use crate::marks::{MarkedChanges, Marks};
use crate::repo::names_a_directory;

/// Index-vs-worktree differences for tracked files, plus untracked files.
#[derive(Debug, Default, Clone)]
pub struct WorktreeChanges {
    /// Tracked files whose content, mode or type differ from the index.
    pub modified: Vec<BString>,
    /// Tracked files missing from the worktree.
    pub deleted: Vec<BString>,
    /// Untracked, non-ignored files (individual files, never collapsed directories).
    pub untracked: Vec<BString>,
    /// Paths with unresolved merge conflicts in the index.
    pub conflicted: Vec<BString>,
    /// What else is there: ignored files and directories, and other repositories. Directories end with a slash.
    pub ignored: Vec<BString>,
}

impl Repo {
    /// Is anything changed that Git tracks, staged or not?
    pub fn has_uncommitted_changes(&self) -> Result<bool> {
        Ok(!self.worktree_changes()?.is_clean() || self.flat_index()? != self.flat_head()?)
    }
}

impl WorktreeChanges {
    pub fn is_clean(&self) -> bool {
        self.modified.is_empty() && self.deleted.is_empty() && self.conflicted.is_empty()
    }

    /// Every path that differs from the index in any way (excluding untracked files).
    pub fn dirty_tracked(&self) -> BTreeSet<BString> {
        self.modified.iter().chain(&self.deleted).chain(&self.conflicted).cloned().collect()
    }
}

/// `git status`, structured.
#[derive(Debug, Default, Clone)]
pub struct Status {
    /// HEAD → index. (Files in conflict are only in [`WorktreeChanges::conflicted`].)
    pub staged: Vec<PathChange>,
    /// Index → worktree, for tracked files.
    pub worktree: WorktreeChanges,
}

/// Where the `.gitattributes` that decide a file's line endings and filters are read from while
/// files are written to the worktree. `.git/info/attributes` and the global files always apply.
#[derive(Debug, Clone, Copy)]
pub enum AttributeSource<'a> {
    /// The state being checked out (what the index holds afterwards), and the file on disk for
    /// directories where it has none. This is what Git does in a checkout: the `.gitattributes`
    /// on disk still belong to the state that is being replaced.
    Target(&'a FlatTree),
    /// The files on disk as they are before anything is written, then the index: for commands
    /// that patch the current files in place, like `git apply`.
    Worktree,
}

/// A captured snapshot of the working tree.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The snapshot tree id (as `git add -A && git write-tree` would produce, without touching the index).
    pub tree: ObjectId,
    pub flat: FlatTree,
    /// Untracked or modified files that were too large to snapshot. (`flat` has the index's version of the latter.)
    pub skipped: Vec<BString>,
    /// Those that were left out because they match [`SnapshotOptions::exclude`].
    pub excluded: Vec<BString>,
    /// See [`WorktreeChanges::ignored`].
    pub ignored: Vec<BString>,
    /// Number of paths that differ from the index, not counting `marked`.
    pub changed_vs_index: usize,
    /// The files that differ from the index without the status showing it.
    pub marked: MarkedChanges,
}

/// The working tree as it is, for comparing.
pub(crate) struct WorktreeState {
    /// The id is null for a file that is larger than [`crate::saving::MAX_SAVED_FILE`], and for a large untracked one.
    pub flat: FlatTree,
    /// The files that differ from the index without the status showing it.
    pub marked: MarkedChanges,
}

/// Options for [`Repo::snapshot`].
#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    /// Files larger than this are not captured (default 20 MiB).
    pub max_file_size: u64,
    /// Extra glob patterns to exclude (in addition to `.gitignore`).
    pub exclude: Vec<String>,
    /// Capture files as they are even if they are marked assume-unchanged or skip-worktree (default).
    /// Otherwise those count as unchanged, like in the status.
    pub marked_files: bool,
}

impl SnapshotOptions {
    /// Is `path` one of those that are not captured?
    pub fn excludes(&self, path: &BStr) -> bool {
        self.exclude.iter().any(|p| pattern_selects(p, path))
    }
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        SnapshotOptions { max_file_size: 20 * 1024 * 1024, exclude: Vec::new(), marked_files: true }
    }
}

/// Paths selected by the user: files, directories, or wildcards like `*.rs`, without those that are left out with
/// `:!path`. See [`magic`] for what else an argument can say.
#[derive(Debug, Clone)]
pub struct Pathspec {
    /// Select everything, whatever `args` says.
    all: bool,
    /// The individual arguments that select something, also for "did not match" errors.
    pub args: Vec<PathArg>,
    /// Those that take something away from that.
    excluded: Vec<PathArg>,
}

/// The directories that have tracked files in them, for [`Pathspec::leaves_out_untracked`].
#[derive(Debug, Default)]
pub struct TrackedDirectories(HashSet<BString>);

impl TrackedDirectories {
    pub fn of<'a>(tracked: impl IntoIterator<Item = &'a BString>) -> Self {
        TrackedDirectories(tracked.into_iter().flat_map(flat::ancestors).collect())
    }

    pub fn contains(&self, dir: &BString) -> bool {
        self.0.contains(dir)
    }
}

/// How [`Pathspec::read`] takes the arguments, where commands differ.
#[derive(Debug, Default, Clone, Copy)]
pub struct PathReading {
    /// Exclusions alone are taken from the current directory, not from the whole repository.
    pub from_here: bool,
    /// Arguments without magic are names, even if they have wildcard characters.
    pub names: bool,
}

/// One path argument. Like in Git, it selects the file or directory of that very name and, if it
/// has wildcard characters, every path the pattern matches: `src/[id]/page.tsx` is a file name as
/// well as a pattern (which also matches `src/i/page.tsx`).
#[derive(Debug, Clone)]
pub struct PathArg {
    /// The argument as the user wrote it.
    pub text: String,
    /// The argument as a repository path.
    pub path: BString,
    wildcard: Option<Wildcard>,
    /// It is written as a directory (`a/`), so it isn't the file of that name.
    directory: bool,
    /// From this byte on, upper and lower case are the same. The part before is the current directory.
    any_case_from: Option<usize>,
}

#[derive(Debug, Clone)]
struct Wildcard {
    /// The directory the pattern is relative to, with its trailing slash (or empty). It comes from
    /// the current directory, so it is a name even if it has wildcard characters.
    dir: BString,
    pattern: BString,
    /// `*` and `?` don't match a slash, but `**` does.
    glob: bool,
    any_case: bool,
}

impl Wildcard {
    fn matches(&self, path: &BStr) -> bool {
        use gix::glob::{wildmatch, wildmatch::Mode};
        let Some(rest) = path.strip_prefix(self.dir.as_bytes()) else { return false };
        if !self.glob && !self.any_case {
            return glob::matches(&self.pattern, rest);
        }
        let mut mode = Mode::empty();
        mode.set(Mode::NO_MATCH_SLASH_LITERAL, self.glob);
        mode.set(Mode::IGNORE_CASE, self.any_case);
        wildmatch(self.pattern.as_ref(), rest.as_bstr(), mode)
    }
}

impl PathArg {
    fn name(text: impl Into<String>, path: BString) -> Self {
        PathArg { text: text.into(), path, wildcard: None, directory: false, any_case_from: None }
    }

    pub fn matches(&self, path: &BStr) -> bool {
        self.names(path) || self.wildcard.as_ref().is_some_and(|w| w.matches(path))
    }

    /// Is `path` the file or directory with the name of this argument, or in that directory?
    fn names(&self, path: &BStr) -> bool {
        let len = self.path.len();
        len == 0
            || path.len() >= len
                && self.same_start(path, self.path.iter())
                && path.get(len).map_or(!self.directory, |b| *b == b'/')
    }

    /// Is this written as a directory, like `a/`? Then it doesn't select a file of that name.
    pub fn is_written_as_directory(&self) -> bool {
        self.directory
    }

    /// Is `path` in the directory with the name of this argument?
    pub fn is_directory_of(&self, path: &BStr) -> bool {
        self.names(path) && path.len() > self.path.len()
    }

    /// Does this argument have wildcard characters?
    pub fn is_wildcard(&self) -> bool {
        self.wildcard.is_some()
    }

    /// Does this select `path` and also everything that could be below it?
    fn covers(&self, path: &BStr) -> bool {
        self.names(path)
            || self.wildcard.as_ref().is_some_and(|w| !w.glob && w.pattern.ends_with(b"*") && w.matches(path))
    }

    /// Could this select something below the directory `dir` (which ends with a slash)?
    fn reaches_into(&self, dir: &BStr) -> bool {
        self.names(dir)
            || self.path.len() >= dir.len() && self.same_start(dir, self.path.iter())
            || self.wildcard.as_ref().is_some_and(|w| {
                // Everything that it matches starts with the part before the first wildcard.
                self.same_start(dir, w.dir.iter().chain(w.pattern.iter().take_while(|c| !b"*?[\\".contains(c))))
            })
    }

    /// Are `path` and `name` the same as far as both go?
    fn same_start<'a>(&self, path: &BStr, name: impl Iterator<Item = &'a u8>) -> bool {
        let any_case = |at: usize| self.any_case_from.is_some_and(|from| at >= from);
        path.iter().zip(name).enumerate().all(|(at, (a, b))| a == b || any_case(at) && a.eq_ignore_ascii_case(b))
    }
}

/// Does `text` have wildcard characters?
pub fn has_wildcards(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

impl Pathspec {
    /// Match everything.
    pub fn all() -> Self {
        Pathspec { all: true, args: Vec::new(), excluded: Vec::new() }
    }

    /// Match exactly these repository paths (and what is below them). They are names, never
    /// wildcards, so this is the one to use for paths that don't come from the user.
    pub fn literal<'a>(paths: impl IntoIterator<Item = &'a BString>) -> Self {
        let args = paths.into_iter().map(|p| PathArg::name(p.to_str_lossy(), p.clone())).collect();
        Pathspec { all: false, args, excluded: Vec::new() }
    }

    /// Build a pathspec from user arguments relative to `cwd`.
    pub fn new(repo: &Repo, cwd: &Path, args: &[String]) -> Result<Self> {
        Self::read(repo, cwd, args, PathReading::default())
    }

    /// [`Self::new`], for commands that take the arguments in another way.
    pub fn read(repo: &Repo, cwd: &Path, args: &[String], how: PathReading) -> Result<Self> {
        if args.is_empty() {
            return Ok(Self::all());
        }
        let mut spec = Pathspec { all: false, args: Vec::new(), excluded: Vec::new() };
        for text in args {
            refuse_empty(text)?;
            let (mut magic, path) = magic::parse(text)?;
            if how.names && !magic::is_magic(text) {
                magic.wildcards = Wildcards::Literal;
            }
            let dir = if magic.top { repo.workdir()? } else { cwd };
            // Only the magic is left without a path: `:/`, `:!` or `:`.
            let path = if path.is_empty() && path.len() < text.len() { "." } else { path };
            let wild = magic.wildcards != Wildcards::Literal && has_wildcards(path);
            if cfg!(not(windows)) && wild && magic::is_magic(text) && path.contains('\\') {
                bail!(
                    "'{text}': a backslash in a pattern isn't supported\n  hint: `:(literal)` takes wildcards as they are"
                );
            }
            let arg = if wild || magic.icase {
                wildcard_arg(repo, dir, path, magic)
            } else {
                repo.to_repo_path(dir, path).map(|path| PathArg::name("", path))
            };
            // (An error only knows the part after the magic.)
            let mut arg = arg.map_err(|err| if path == text { err } else { anyhow!("'{text}': {err}") })?;
            arg.text = text.clone();
            if magic.exclude {
                spec.excluded.push(arg);
            } else {
                refuse_directory_elsewhere(repo, &arg)?;
                // (What is left out is left out as a file too.)
                arg.directory = !arg.path.is_empty() && names_a_directory(path) && !is_submodule(repo, &arg.path)?;
                spec.args.push(arg);
            }
        }
        if spec.args.is_empty() {
            spec.args.push(match how.from_here {
                true => PathArg::name(".", repo.to_repo_path(cwd, ".")?),
                false => PathArg::name(":/", BString::default()),
            });
        }
        Ok(spec)
    }

    pub fn matches(&self, path: &BStr) -> bool {
        self.selects(path) && !self.leaves_out(path)
    }

    /// Does an argument select `path`, whether or not another one leaves it out?
    pub fn selects(&self, path: &BStr) -> bool {
        self.all || self.args.iter().any(|a| a.matches(path))
    }

    /// Does a wildcard match the name of the directory `dir`, like `*/`? Files in there aren't selected by that, see
    /// [`Repo::clean`].
    pub fn wildcard_selects_directory(&self, dir: &BString) -> bool {
        let dir = BString::from([dir.as_bytes(), b"/"].concat());
        self.args.iter().any(|arg| arg.wildcard.is_some() && arg.matches(dir.as_ref()))
            && !self.leaves_out(dir.as_ref())
    }

    /// Is `path` one of those that are left out with `:!path`?
    pub fn leaves_out(&self, path: &BStr) -> bool {
        self.excluded.iter().any(|a| a.matches(path))
    }

    /// [`Self::leaves_out`] for an untracked file. A pattern can also leave out the directory that it is in, if there
    /// are no `tracked` files in there: like Git, this looks for `dir/`, which `dir/*` matches, but not `di*`.
    /// With `in_doubt` it is enough to match `dir`, for commands that would delete the file.
    pub fn leaves_out_untracked(&self, path: &BString, tracked: &TrackedDirectories, in_doubt: bool) -> bool {
        let leaves_out_dir = |dir: BString| {
            let inside = BString::from([dir.as_bytes(), b"/"].concat());
            !tracked.0.contains(&dir) && (self.leaves_out(inside.as_ref()) || in_doubt && self.leaves_out(dir.as_ref()))
        };
        self.leaves_out(path.as_ref()) || self.has_exclusions() && flat::ancestors(path).any(leaves_out_dir)
    }

    /// Is there anything that is left out? (It can be that it doesn't exist.)
    pub fn has_exclusions(&self) -> bool {
        !self.excluded.is_empty()
    }

    /// Does this select `path` and also everything that could be below it? (It can be that it does,
    /// although this says no.)
    pub fn covers(&self, path: &BStr) -> bool {
        (self.all || self.args.iter().any(|a| a.covers(path)))
            && (self.excluded.is_empty() || {
                let dir = BString::from([path.as_bytes(), b"/"].concat());
                !self.excluded.iter().any(|a| a.matches(path) || a.reaches_into(dir.as_ref()))
            })
    }

    /// Could this select something below the directory `dir` (which ends with a slash)?
    pub fn reaches_into(&self, dir: &BStr) -> bool {
        self.all || self.args.iter().any(|a| a.reaches_into(dir))
    }
}

/// Fail if this path argument is empty, as Git does. That is what a script passes if a variable isn't set, and it doesn't
/// mean the current directory with everything in it.
pub fn refuse_empty(arg: &str) -> Result<()> {
    if arg.is_empty() {
        bail!("an empty path isn't valid\n  hint: use `.` for everything in the current directory");
    }
    Ok(())
}

/// Fail if one of these path arguments uses Git's pathspec magic, for the commands that don't support it: those that
/// don't look paths up with a [`Pathspec`]. Taken as a name, `:!a` would select nothing, and `a` wouldn't be left out.
/// An empty one isn't valid anywhere.
pub fn refuse_magic(args: &[String]) -> Result<()> {
    args.iter().try_for_each(|arg| refuse_empty(arg))?;
    match args.iter().find(|arg| magic::is_magic(arg)) {
        Some(arg) => bail!(
            "'{arg}' uses Git's pathspec magic, which isn't supported by this command\n  \
             hint: a file of that name is `./{arg}`"
        ),
        None => Ok(()),
    }
}

/// The path arguments in a file made for `--pathspec-from-file`: one per line, in double quotes with C-style
/// escapes if needed (as Git prints unusual names), or with `nul` separated by NUL characters and as they are.
pub fn parse_path_list(data: &[u8], nul: bool) -> Result<Vec<String>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let end = if nul { 0 } else { b'\n' };
    data.strip_suffix(&[end])
        .unwrap_or(data)
        .split(|b| *b == end)
        .map(|line| {
            let mut path = std::borrow::Cow::Borrowed(line.as_bstr());
            if !nul {
                let line = line.strip_suffix(b"\r").unwrap_or(line).as_bstr();
                path = match gix::quote::ansi_c::undo(line) {
                    Ok((path, used)) if used == line.len() => path,
                    _ => bail!("the list of paths has a line that is not quoted correctly: {line}"),
                };
            }
            if path.is_empty() {
                bail!("the list of paths has an empty line\n  hint: use `.` for everything");
            }
            let path = path.to_str().map_err(|_| anyhow!("the list has a path that is not UTF-8: {path}"))?;
            Ok(path.to_owned())
        })
        .collect()
}

/// Is there a submodule at `path`? Its directory is one entry, which `path/` selects too.
fn is_submodule(repo: &Repo, path: &BString) -> Result<bool> {
    Ok(repo.load_index()?.entry_by_path(path.as_ref()).is_some_and(|e| e.mode == gix::index::entry::Mode::COMMIT)
        || repo.workdir()?.join(crate::repo::fs_path(path.as_ref())?).join(".git").exists())
}

/// Git tracks the files below a junction. Veyra takes it as a link, so it names files that are
/// outside the repository if that is where it leads. See [`crate::repo::is_beyond_symlink`].
fn refuse_directory_elsewhere(repo: &Repo, arg: &PathArg) -> Result<()> {
    if arg.path.is_empty() || cfg!(not(windows)) {
        return Ok(());
    }
    let workdir = std::fs::canonicalize(repo.workdir()?)?;
    let full = workdir.join(crate::repo::fs_path(arg.path.as_ref())?);
    if std::fs::symlink_metadata(&full).is_ok_and(|md| md.is_symlink())
        && !crate::repo::is_certainly_symlink(&full)
        && std::fs::canonicalize(&full).is_ok_and(|target| !target.starts_with(&workdir))
        && repo.flat_index()?.keys().any(|p| p != &arg.path && flat::path_is_within(p.as_ref(), arg.path.as_ref()))
    {
        bail!("'{}' has tracked files, but leads outside the repository at {}", arg.text, repo.workdir()?.display());
    }
    Ok(())
}

/// A path that a user gave, with wildcard characters or in any case, relative to `cwd`.
fn wildcard_arg(repo: &Repo, cwd: &Path, arg: &str, magic: Magic) -> Result<PathArg> {
    let slashed = arg.replace('\\', "/");
    let typed = Path::new(&slashed);
    // An absolute path starts from the part of it that exists, a relative one from `cwd`.
    let (base, rest) = if typed.has_root() {
        let base = typed.ancestors().find(|p| p.exists()).unwrap_or(typed);
        let rest = typed.strip_prefix(base).unwrap_or(typed).to_string_lossy().replace('\\', "/");
        // What the rest is in has to be a directory, not a link to one.
        let slash = if rest.is_empty() { "" } else { "/" };
        (repo.to_repo_path(cwd, &format!("{}{slash}", base.to_string_lossy()))?, rest)
    } else {
        (repo.to_repo_path(cwd, ".")?, slashed.clone())
    };
    let base = base.to_str_lossy().into_owned();
    let mut parts: Vec<&str> = base.split('/').filter(|c| !c.is_empty()).collect();
    let mut dir_len = if typed.has_root() { 0 } else { parts.len() };
    for comp in rest.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    bail!("'{arg}' is outside the repository at {}", repo.workdir()?.display());
                }
                dir_len = dir_len.min(parts.len());
            }
            name => parts.push(name),
        }
    }
    let name = BString::from(parts.join("/"));
    // If it names something that exists, take the spelling on disk, as for any other path.
    let path = if cwd.join(&slashed).exists() { repo.to_repo_path(cwd, &slashed).unwrap_or(name) } else { name };
    let mut pattern = parts[dir_len..].join("/");
    // `*/` matches directories, not files. (But an exclusion leaves out more rather than less.)
    if names_a_directory(&slashed) && !magic.exclude {
        pattern.push('/');
    }
    let mut dir = parts[..dir_len].join("/");
    if !dir.is_empty() {
        dir.push('/');
    }
    let any_case_from = magic.icase.then_some(dir.len());
    let wildcard = (magic.wildcards != Wildcards::Literal && has_wildcards(&pattern)).then(|| Wildcard {
        dir: dir.into(),
        pattern: pattern.into(),
        glob: magic.wildcards == Wildcards::Glob,
        any_case: magic.icase,
    });
    Ok(PathArg { text: arg.to_owned(), path, wildcard, directory: false, any_case_from })
}

/// Does a configured `pattern` (a file, a directory, or a wildcard; relative to the repository's
/// root) select `path`?
fn pattern_selects(pattern: &str, path: &BStr) -> bool {
    flat::path_is_within(path, pattern.into()) || (has_wildcards(pattern) && glob::matches(pattern.as_bytes(), path))
}

/// A tiny glob matcher (`*`, `**`, `?`, `[...]`) so the core crate stays dependency-light.
mod glob {
    /// Match `path` against `pattern`. `*` and `?` also match `/`, like in Git pathspecs
    /// (`*.rs` matches `src/a.rs`).
    pub fn matches(p: &[u8], s: &[u8]) -> bool {
        // Classic backtracking matcher.
        let (mut pi, mut si) = (0, 0);
        let (mut star_p, mut star_s) = (usize::MAX, 0);
        while si < s.len() {
            if pi < p.len() {
                match p[pi] {
                    b'*' => {
                        while pi < p.len() && p[pi] == b'*' {
                            pi += 1;
                        }
                        star_p = pi;
                        star_s = si;
                        continue;
                    }
                    b'?' => {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                    b'[' => {
                        if let Some((matched, next)) = class(&p[pi..], s[si]) {
                            if matched {
                                pi += next;
                                si += 1;
                                continue;
                            }
                        } else if s[si] == b'[' {
                            pi += 1;
                            si += 1;
                            continue;
                        }
                    }
                    c if c == s[si] => {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            if star_p != usize::MAX {
                star_s += 1;
                si = star_s;
                pi = star_p;
                continue;
            }
            return false;
        }
        while pi < p.len() && p[pi] == b'*' {
            pi += 1;
        }
        pi == p.len()
    }

    /// Match a `[...]` class at the start of `p`. Returns (matched, length of class).
    fn class(p: &[u8], c: u8) -> Option<(bool, usize)> {
        let mut i = 1;
        let negate = p.get(1).is_some_and(|b| *b == b'!' || *b == b'^');
        if negate {
            i += 1;
        }
        let mut matched = false;
        let start = i;
        while i < p.len() && (p[i] != b']' || i == start) {
            if i + 2 < p.len() && p[i + 1] == b'-' && p[i + 2] != b']' {
                if p[i] <= c && c <= p[i + 2] {
                    matched = true;
                }
                i += 3;
            } else {
                if p[i] == c {
                    matched = true;
                }
                i += 1;
            }
        }
        if i >= p.len() {
            return None;
        }
        Some((matched != negate, i + 1))
    }

    #[cfg(test)]
    mod tests {
        use super::matches;

        #[test]
        fn globs() {
            assert!(matches(b"*.rs", b"main.rs"));
            assert!(matches(b"*.rs", b"src/main.rs"));
            assert!(matches(b"src/*.rs", b"src/main.rs"));
            assert!(!matches(b"*.rs", b"main.rsx"));
            assert!(matches(b"file?.txt", b"file1.txt"));
            assert!(matches(b"[ab].txt", b"a.txt"));
            assert!(!matches(b"[!ab].txt", b"a.txt"));
            assert!(matches(b"docs/**", b"docs/a/b.md"));
        }
    }
}

#[cfg(test)]
mod pathspec_tests {
    use super::*;

    /// Which of these paths does `arg`, typed in the directory `cwd`, select?
    fn selected(cwd: &str, arg: &str) -> Vec<&'static str> {
        const PATHS: [&str; 7] = [
            "src/[id]/page.tsx",
            "src/[id]/deep/q.tsx",
            "src/[idx]",
            "src/i/page.tsx",
            "src/a/page.tsx",
            "src/b/x.rs",
            "k",
        ];
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        for path in PATHS {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let arg = arg.replace("ROOT", &dir.path().to_string_lossy());
        let spec = Pathspec::new(&repo, &dir.path().join(cwd), &[arg]).unwrap();
        PATHS.into_iter().filter(|p| spec.matches((*p).into())).collect()
    }

    #[test]
    fn path_lists() {
        let parse = |data: &str, nul| super::parse_path_list(data.as_bytes(), nul).ok();
        let paths = |list: &[&str]| Some(list.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        assert_eq!(parse("", false), paths(&[]));
        assert_eq!(parse("a\nd/x\n", false), paths(&["a", "d/x"]));
        assert_eq!(parse("a\r\n b c \r\nlast", false), paths(&["a", " b c ", "last"]));
        assert_eq!(parse("\"a\\tb\"\n\"\\303\\244\"\r\na\"b\n", false), paths(&["a\tb", "ä", "a\"b"]));
        assert_eq!(parse("a\0\"b\"\0c\nd\r", true), paths(&["a", "\"b\"", "c\nd\r"]));
        for wrong in ["\"a\n", "\"a\"b\n", "\"\\q\"\n", "a\n\nb\n", "\n"] {
            assert_eq!(parse(wrong, false), None, "{wrong:?}");
        }
        assert_eq!(parse("a\0\0b", true), None);
    }

    #[test]
    fn a_name_with_wildcard_characters_is_also_a_name() {
        let page = ["src/[id]/page.tsx", "src/i/page.tsx"];
        assert_eq!(selected("", "src/[id]/page.tsx"), page);
        assert_eq!(selected("", "./src/x/../[id]/page.tsx"), page);
        assert_eq!(selected("", "ROOT/src/[id]/page.tsx"), page);
        assert_eq!(selected("src/i", "../[id]/page.tsx"), page);
        let below = ["src/[id]/page.tsx", "src/[id]/deep/q.tsx"];
        for arg in ["src/[id]", "src/[id]/", "./src/[id]", "src\\[id]"] {
            assert_eq!(selected("", arg), below, "{arg}");
        }
    }

    #[test]
    fn wildcards() {
        assert_eq!(selected("", "src/[ab]/page.tsx"), ["src/a/page.tsx"]);
        assert_eq!(selected("", "./src/[ab]/*"), ["src/a/page.tsx", "src/b/x.rs"]);
        assert_eq!(selected("", "*.rs"), ["src/b/x.rs"]);
        assert_eq!(selected("", "ROOT/src/b/*.rs"), ["src/b/x.rs"]);
        assert!(selected("", "src/[xy]").is_empty());
        // The current directory is a name, not part of the pattern.
        assert_eq!(selected("src/[id]", "*.tsx"), ["src/[id]/page.tsx", "src/[id]/deep/q.tsx"]);
    }

    /// `a/` is not the file `a`, and `*/` matches no files.
    #[test]
    fn a_path_written_as_a_directory_is_no_file() {
        for arg in ["k/", "k/.", "k//", "./k/", "src/[idx]/", ":(literal)k/", ":(icase)K/", "*/", "k*/", ":(glob)*/"] {
            assert!(selected("", arg).is_empty(), "{arg}");
        }
        assert_eq!(selected("src", ":/k/"), [""; 0]);
        for arg in ["src/b/", "src/b/.", ":(glob)src/b/", ":(icase)SRC/B/", "src/b/*"] {
            assert_eq!(selected("", arg), ["src/b/x.rs"], "{arg}");
        }
        for (cwd, arg) in [("", "./"), ("", ":/"), ("src", "../"), ("src/b", ":(top)")] {
            assert_eq!(selected(cwd, arg).len(), 7, "{arg} in {cwd}");
        }
        // What is left out is left out as a file too.
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        std::fs::write(dir.path().join("k"), "").unwrap();
        let spec = Pathspec::new(&repo, dir.path(), &[".".into(), ":!k/".into(), ":!m*/".into()]).unwrap();
        assert!(!spec.matches("k".into()) && !spec.matches("mm".into()) && spec.matches("l".into()));
        // The entry of a submodule is a directory.
        std::fs::create_dir_all(dir.path().join("sub/.git")).unwrap();
        assert!(Pathspec::new(&repo, dir.path(), &["sub/".into()]).unwrap().matches("sub".into()));
    }

    #[test]
    fn an_empty_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        for args in [&[""][..], &["a", ""], &["", ":!a"]] {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let err = Pathspec::new(&repo, dir.path(), &args).unwrap_err().to_string();
            assert!(err.contains("empty path") && err.contains("`.`"), "{err}");
            assert!(refuse_magic(&args).is_err());
        }
        assert!(repo.to_repo_path(dir.path(), "").is_err());
        assert!(refuse_magic(&[]).is_ok());
    }

    #[test]
    fn literal_paths_are_never_wildcards() {
        let spec = Pathspec::literal([&BString::from("src/[id]/page.tsx")]);
        assert!(spec.matches("src/[id]/page.tsx".into()) && !spec.matches("src/i/page.tsx".into()));
        assert!(!Pathspec::literal([]).matches("a".into()), "no paths select nothing");
    }

    #[test]
    fn magic() {
        let slashes = ["src/[id]/page.tsx", "src/i/page.tsx", "src/a/page.tsx"];
        // From the top, or from the current directory.
        assert_eq!(selected("src/b", ":/k"), ["k"]);
        assert_eq!(selected("src/b", ":(top)src/b"), ["src/b/x.rs"]);
        assert_eq!(selected("src/b", ":"), ["src/b/x.rs"]);
        assert_eq!(selected("src/b", ":x.rs"), ["src/b/x.rs"]);
        assert_eq!(selected("src/b", ":/").len(), 7);
        assert_eq!(selected("src/b", ":/*.rs"), ["src/b/x.rs"]);
        // Names and patterns.
        assert_eq!(selected("", ":(literal)src/[id]/page.tsx"), ["src/[id]/page.tsx"]);
        assert_eq!(selected("", ":(glob)src/[id]/page.tsx"), ["src/[id]/page.tsx", "src/i/page.tsx"]);
        assert!(selected("", ":(literal)*.rs").is_empty());
        assert_eq!(selected("", ":(glob)*"), ["k"]);
        assert_eq!(selected("", ":(glob)src/*/page.tsx"), slashes);
        assert_eq!(selected("", ":(glob)src/*"), ["src/[idx]"]);
        assert_eq!(selected("", ":(glob)**/page.tsx"), slashes);
        assert_eq!(selected("", ":(glob)src/**/*.rs"), ["src/b/x.rs"]);
        assert_eq!(selected("", ":(glob)src/b"), ["src/b/x.rs"]);
        assert!(selected("", ":(glob)**/b").is_empty(), "a pattern matches files, not directories");
        // Upper and lower case, but not in the current directory.
        assert_eq!(selected("", ":(icase)SRC/B"), ["src/b/x.rs"]);
        assert_eq!(selected("src", ":(icase)*.RS"), ["src/b/x.rs"]);
        assert_eq!(selected("src/b", ":(icase)../A/Page.TSX"), ["src/a/page.tsx"]);
        assert_eq!(selected("", ":(icase,literal)SRC/[ID]"), ["src/[id]/page.tsx", "src/[id]/deep/q.tsx"]);
        assert!(selected("", ":(icase,glob)SRC/*.TSX").is_empty());
        let spec = Pathspec {
            all: false,
            args: vec![PathArg { any_case_from: Some(4), ..PathArg::name("", "Src/B".into()) }],
            excluded: Vec::new(),
        };
        assert!(spec.matches("Src/b/x".into()) && !spec.matches("src/b/x".into()) && !spec.matches("Src/bb".into()));
    }

    #[test]
    fn exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        std::fs::create_dir_all(dir.path().join("d/[id]")).unwrap();
        let read = |cwd: &str, args: &str, how: PathReading| {
            let args: Vec<String> = args.split(' ').map(str::to_owned).collect();
            let spec = Pathspec::read(&repo, &dir.path().join(cwd), &args, how).unwrap();
            let paths = ["f", "d/f", "d/[id]/p", "d/i/p", "e/f"];
            paths.into_iter().filter(|p| spec.matches((*p).into())).collect::<Vec<_>>()
        };
        let default = PathReading::default();
        assert_eq!(read("", ". :!f", default), ["d/f", "d/[id]/p", "d/i/p", "e/f"]);
        assert_eq!(read("", ":!f .", default), ["d/f", "d/[id]/p", "d/i/p", "e/f"]);
        assert_eq!(read("", "d :!d/[id]", default), ["d/f", "d/i/p"]);
        assert_eq!(read("", "d :!d/[id]/p", default), ["d/f"]);
        assert_eq!(read("", "d :(exclude,literal)d/[id]/p", default), ["d/f", "d/i/p"]);
        assert_eq!(read("", ". :!*f", default), ["d/[id]/p", "d/i/p"]);
        assert_eq!(read("", ". :(exclude,glob)*", default), ["d/f", "d/[id]/p", "d/i/p", "e/f"]);
        assert!(read("", "f :!f", default).is_empty());
        assert_eq!(read("d", ":!f", default), ["f", "d/[id]/p", "d/i/p", "e/f"]);
        assert_eq!(read("d", ":!f", PathReading { from_here: true, ..default }), ["d/[id]/p", "d/i/p"]);
        assert!(read("d", ":!", PathReading { from_here: true, ..default }).is_empty());
        // Wildcards only with magic.
        let names = PathReading { names: true, ..default };
        assert_eq!(read("", "d/[id]/p", names), ["d/[id]/p"]);
        assert_eq!(read("", ". :!*f", names), ["d/[id]/p", "d/i/p"]);
        assert!(read("", "*f", names).is_empty());
    }

    /// What `covers` and `reaches_into` say is true, so that whole directories can be taken or passed over.
    #[test]
    fn directories_are_only_taken_as_a_whole_if_nothing_in_them_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let paths = ["a", "b/a", "b/c/a", "b/c/d", "B/c", "bc/a"];
        let args = [
            ".",
            ":!a",
            ":!b/c",
            ":!b/c/d",
            ":!*/d",
            ":(exclude,glob)b/*",
            ":(exclude,icase)B/C/A",
            "b",
            ":(icase)B",
            ":(glob)b/*",
            ":(glob)**/a",
            "b*",
        ];
        for first in args {
            for second in args {
                let spec = Pathspec::new(&repo, dir.path(), &[first.into(), second.into()]).unwrap();
                for d in ["b", "b/c", "B", "bc"] {
                    let inside: Vec<&str> = paths.into_iter().filter(|p| p.starts_with(&format!("{d}/"))).collect();
                    let is_selected = |p: &&str| spec.matches((*p).into());
                    if spec.covers(d.into()) {
                        assert!(inside.iter().all(is_selected), "{first} {second} covers {d}");
                    }
                    if !spec.covers(d.into()) && !spec.reaches_into(format!("{d}/").as_str().into()) {
                        assert!(!inside.iter().any(is_selected), "{first} {second} doesn't reach into {d}");
                    }
                }
            }
        }
    }

    /// (What Git does is in the end-to-end tests.)
    #[test]
    fn untracked_directories_are_left_out_by_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let tracked = TrackedDirectories::of(&[BString::from("d/s/f")]);
        let left_out = |args: &str, path: &str| {
            let args: Vec<String> = args.split(' ').map(str::to_owned).collect();
            let spec = Pathspec::new(&repo, dir.path(), &args).unwrap();
            [false, true].map(|in_doubt| spec.leaves_out_untracked(&path.into(), &tracked, in_doubt))
        };
        assert_eq!(left_out(". :!n/a", "n/a"), [true, true]);
        assert_eq!(left_out(". :!n/a", "n/b"), [false, false]);
        assert_eq!(left_out(". :(exclude,glob)n/*", "n/s/t/a"), [true, true]);
        assert_eq!(left_out(". :(exclude,glob)*/*", "n/s/a"), [true, true]);
        assert_eq!(left_out(". :(exclude,glob)n/s*", "n/s/a"), [false, true]);
        assert_eq!(left_out(". :!n/?", "n/s/a"), [false, true]);
        assert_eq!(left_out(". :!*/s", "n/s/a"), [false, true]);
        assert_eq!(left_out(". :(exclude,glob)*", "n/a"), [false, true]);
        assert_eq!(left_out(". :(exclude,glob)d/*", "d/n/a"), [false, true]);
        // These have tracked files in them.
        assert_eq!(left_out(". :(exclude,glob)d/*", "d/s/a"), [false, false]);
        assert_eq!(left_out("d/s :!*/s", "d/s/a"), [false, false]);
    }

    #[test]
    fn magic_that_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let new = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            Pathspec::new(&repo, dir.path(), &args).map_err(|err| err.to_string())
        };
        for wrong in [":(attr:x)a", ":(excluded)a", ":%a", ":!../a", ":(top)../a"] {
            assert!(new(&["b", wrong]).is_err(), "{wrong}");
        }
        assert_eq!(new(&["b", r":!a\*"]).is_err(), cfg!(not(windows)));
        assert!(new(&["./:!a"]).unwrap().matches(":!a".into()));
        // Paths that don't come from the user are never magic.
        assert!(Pathspec::literal([&BString::from(":!a")]).matches(":!a".into()));
        for magic in [":!a", ":/a", ":(top)a", ":a", ":"] {
            assert!(refuse_magic(&["a".into(), magic.into()]).is_err(), "{magic}");
        }
        assert!(refuse_magic(&["./:!a".into(), "a:!".into()]).is_ok());
    }

    #[test]
    fn a_wildcard_cannot_leave_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let err = Pathspec::new(&repo, dir.path(), &["../*.rs".into()]).unwrap_err();
        assert!(err.to_string().contains("outside the repository"), "{err}");
    }
}

/// Reject repository paths that could escape the worktree or write into `.git`.
pub fn validate_worktree_path(path: &BStr) -> Result<()> {
    if path.is_empty() || path.starts_with(b"/") {
        bail!("refusing unsafe path {path:?}");
    }
    for comp in path.split(|b| *b == b'/') {
        let lower = comp.to_ascii_lowercase();
        let trimmed: Vec<u8> = lower.iter().rev().skip_while(|b| **b == b'.' || **b == b' ').copied().collect();
        let trimmed: Vec<u8> = trimmed.into_iter().rev().collect();
        if comp.is_empty() || comp == b"." || comp == b".." || trimmed == b".git" || lower == b"git~1" {
            bail!("refusing unsafe path {path:?}");
        }
        if cfg!(windows) && comp.iter().any(|b| matches!(b, b'\\' | b':' | b'<' | b'>' | b'"' | b'|' | b'?' | b'*')) {
            bail!("path {path:?} contains characters that are not allowed on Windows");
        }
    }
    Ok(())
}

impl Repo {
    /// Load the index from disk (fresh, not cached), or an empty one if it doesn't exist. It has an entry for each file,
    /// also if the one on disk is sparse.
    pub fn load_index(&self) -> Result<gix::index::File> {
        let path = self.index_path();
        let mut index = if !path.exists() {
            gix::index::File::from_state(gix::index::State::new(self.git.object_hash()), path)
        } else if self.has_index_of_its_own() {
            gix::index::File::at(path, self.git.object_hash(), false, Default::default())
                .map_err(|e| anyhow!("could not read the index: {e}"))?
        } else {
            self.load_index_of_worktree()?
        };
        self.expand_folders(&mut index)?;
        Ok(index)
    }

    /// Git's sparse index (`git sparse-checkout set --sparse-index`) has one entry for a folder outside the sparse checkout.
    /// Put the files in their place, which are then marked skip-worktree. Otherwise they look deleted, and a commit deletes them.
    fn expand_folders(&self, index: &mut gix::index::File) -> Result<()> {
        use gix::index::entry::{Mode, Stat};
        let folders: Vec<(BString, ObjectId)> =
            index.entries().iter().filter(|e| e.mode == Mode::DIR).map(|e| (e.path(index).to_owned(), e.id)).collect();
        if folders.is_empty() {
            return Ok(());
        }
        let flags = Marks { skip_worktree: true, ..Default::default() }.flags();
        index.remove_entries(|_, _, entry| entry.mode == Mode::DIR);
        for (folder, tree) in folders {
            let files = self.flat_from_tree(tree).with_context(|| format!("could not read the folder {folder}"))?;
            for (path, entry) in files {
                let mut full = folder.clone();
                full.extend_from_slice(&path);
                index.dangerously_push_entry(Stat::default(), entry.id, flags, entry.index_mode(), full.as_ref());
            }
        }
        index.sort_entries();
        Ok(())
    }

    /// The index of the working tree, whichever one this is for. It has to be there.
    pub(crate) fn load_index_of_worktree(&self) -> Result<gix::index::File> {
        self.git.open_index().context("could not read the index")
    }

    /// The index's stage-0 entries as a flat tree. Files in conflict aren't in it. What compares it with a
    /// commit takes them for deleted, so use [`Self::flat_staged`] for that.
    pub fn flat_index(&self) -> Result<FlatTree> {
        Ok(flat::flat_from_index_state(&*self.load_index()?))
    }

    /// The index as it is to be compared with `base`, usually HEAD, to see what is staged. Nothing is staged for
    /// files in conflict, so they are as in `base`.
    pub fn flat_staged(&self, base: &FlatTree) -> Result<FlatTree> {
        let index = self.load_index()?;
        let mut flat = flat::flat_from_index_state(&index);
        for path in IndexConflicts::of(&index).paths() {
            if let Some(entry) = base.get(path) {
                flat.entry(path.clone()).or_insert(*entry);
            }
        }
        Ok(flat)
    }

    /// The staged changes: HEAD → index.
    pub fn staged_changes(&self) -> Result<Vec<PathChange>> {
        let head = self.flat_head()?;
        Ok(flat::diff(&head, &self.flat_staged(&head)?))
    }

    /// Compare index and worktree. Uses gix's stat cache, so unchanged files are not re-read.
    pub fn worktree_changes(&self) -> Result<WorktreeChanges> {
        retry_while_files_change(SCAN_ATTEMPTS, || self.scan_worktree_changes())
    }

    /// One pass of [`Self::worktree_changes`].
    fn scan_worktree_changes(&self) -> Result<WorktreeChanges> {
        use gix::index::entry::Flags;
        use gix::status::index_worktree::Item;
        use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};

        self.workdir()?;
        let mut out = WorktreeChanges::default();
        let mut conflicted = BTreeSet::new();
        let mut platform = self.git.status(gix::progress::Discard)?;
        let index = self.git.index_or_empty()?;
        // (The entries of a sparse index are other ones than `load_index` has.)
        let is_other = self.has_index_of_its_own() || index.is_sparse();
        let mut scanned = None;
        if is_other || index.entries().iter().any(|e| e.flags.contains(Flags::SKIP_WORKTREE)) {
            let mut index = self.load_index()?;
            // Where file names are case-sensitive, gitoxide looks for no new files in a directory whose files are all marked
            // skip-worktree. It compares the ones that are marked assume-unchanged as little.
            for entry in index.entries_mut().iter_mut().filter(|e| e.flags.contains(Flags::SKIP_WORKTREE)) {
                entry.flags.remove(Flags::SKIP_WORKTREE);
                entry.flags.insert(Flags::ASSUME_VALID);
            }
            scanned = index.checksum().filter(|_| !is_other);
            platform = platform.index(index.into());
        }
        let platform = platform
            .untracked_files(gix::status::UntrackedFiles::Files)
            // (Without looking into the directories that are ignored.)
            .dirwalk_options(|options| options.emit_ignored(Some(gix::dir::walk::EmissionMode::Matching)))
            .index_worktree_rewrites(None)
            .index_worktree_submodules(gix::status::Submodule::Given {
                ignore: gix::submodule::config::Ignore::All,
                check_dirty: false,
            });
        let mut iter = platform.into_index_worktree_iter(Vec::<BString>::new())?;
        let mut refreshed: Vec<(usize, gix::index::entry::Stat)> = Vec::new();
        let mut links: Vec<BString> = Vec::new();
        for item in iter.by_ref() {
            let item = item.map_err(scan_error)?;
            match item {
                Item::Modification { rela_path, status, entry_index, .. } => match status {
                    EntryStatus::Conflict { .. } => {
                        conflicted.insert(rela_path);
                    }
                    EntryStatus::Change(Change::Removed) => out.deleted.push(rela_path),
                    EntryStatus::Change(Change::Type { .. } | Change::Modification { .. }) => {
                        out.modified.push(rela_path)
                    }
                    EntryStatus::Change(Change::SubmoduleModification(_)) => {}
                    EntryStatus::IntentToAdd => out.modified.push(rela_path),
                    EntryStatus::NeedsUpdate(stat) => refreshed.push((entry_index, stat)),
                },
                Item::DirectoryContents { entry, .. } => {
                    use gix::dir::entry::Kind;
                    let is_directory = matches!(entry.disk_kind, Some(Kind::Directory | Kind::Repository));
                    if matches!(entry.status, gix::dir::entry::Status::Ignored(_)) || is_directory {
                        let mut path = entry.rela_path;
                        if is_directory && !path.ends_with(b"/") {
                            path.push(b'/');
                        }
                        out.ignored.push(path);
                    } else if entry.status == gix::dir::entry::Status::Untracked
                        && matches!(entry.disk_kind, Some(gix::dir::entry::Kind::File | gix::dir::entry::Kind::Symlink))
                    {
                        if entry.disk_kind == Some(gix::dir::entry::Kind::Symlink) {
                            links.push(entry.rela_path.clone());
                        }
                        out.untracked.push(entry.rela_path);
                    }
                }
                Item::Rewrite { .. } => {}
            }
        }
        // Persist refreshed stat information like `git status` does, so the next scan is fast —
        // but only onto the exact index the scan read (checked under the lock); it's just a cache.
        let marked = iter.outcome_mut().map(|o| self.emptied_files_marked_as_edited(&o.worktree_index));
        let scanned = iter.outcome_mut().and_then(|o| match &o.worktree_index {
            gix::worktree::IndexPersistedOrInMemory::Persisted(f) => f.checksum(),
            _ => scanned,
        });
        if !refreshed.is_empty()
            && let Some(base) = scanned
            && let Ok(mut fresh) = self.load_index()
            && fresh.checksum() == Some(base)
        {
            let entries = fresh.entries_mut();
            if refreshed.iter().all(|(i, _)| *i < entries.len()) {
                for (i, stat) in refreshed {
                    entries[i].stat = stat;
                    entries[i].flags |= Flags::UPTODATE;
                }
                let _ = self.write_index_checked(&mut fresh, Some(base));
            }
        }
        for path in marked.unwrap_or_default() {
            if !out.modified.contains(&path) && !out.deleted.contains(&path) {
                out.modified.push(path);
            }
        }
        // Where file names are case-sensitive, gitoxide also reports files in conflict as untracked if our side
        // doesn't have them. Listed twice, `add` would put them into the index twice.
        out.untracked.retain(|path| !conflicted.contains(path));
        out.conflicted = conflicted.into_iter().collect();
        self.take_files_beyond_links_as_deleted(&links, &mut out)?;
        out.modified.sort();
        out.deleted.sort();
        out.deleted.dedup();
        out.untracked.sort();
        out.ignored.sort();
        Ok(out)
    }

    /// A size of 0 in the index marks the file as edited, unless what is staged is empty (see
    /// [`crate::racy`]). gitoxide takes a file that was emptied after that for unchanged.
    fn emptied_files_marked_as_edited(&self, index: &gix::index::State) -> Vec<BString> {
        use gix::index::entry::{Flags, Mode};
        let Ok(workdir) = self.workdir() else { return Vec::new() };
        let is_empty = |path: &BStr| {
            crate::repo::fs_path(path)
                .is_ok_and(|p| std::fs::symlink_metadata(workdir.join(p)).is_ok_and(|md| md.is_file() && md.len() == 0))
        };
        let emptied = self.hidden_edits(index, |entry, path| {
            entry.stat.size == 0
                && entry.stat.mtime.secs != 0
                && !entry.id.is_empty_blob()
                && entry.mode != Mode::SYMLINK
                && !entry.flags.intersects(Flags::ASSUME_VALID | Flags::SKIP_WORKTREE)
                && is_empty(path)
        });
        emptied.into_iter().map(|i| index.entries()[i].path(index).to_owned()).collect()
    }

    /// Where an untracked link took the place of a directory with tracked files, the scan looks at the
    /// files the link leads to. Those are other files: the tracked ones are gone, as Git has it.
    fn take_files_beyond_links_as_deleted(&self, links: &[BString], changes: &mut WorktreeChanges) -> Result<()> {
        let workdir = self.workdir()?;
        let mut replaced: Vec<BString> = Vec::new();
        for link in links {
            if crate::repo::is_certainly_symlink(&workdir.join(crate::repo::fs_path(link.as_ref())?)) {
                replaced.push(link.clone());
            }
        }
        if replaced.is_empty() {
            return Ok(());
        }
        let beyond = |path: &BStr| replaced.iter().any(|l| flat::path_is_within(path, l.as_ref()));
        changes.modified.retain(|p| !beyond(p.as_ref()));
        let index = self.load_index()?;
        for entry in index.entries() {
            let path = entry.path(&index);
            if entry.stage_raw() == 0 && !entry.flags.contains(gix::index::entry::Flags::SKIP_WORKTREE) && beyond(path)
            {
                changes.deleted.push(path.to_owned());
            }
        }
        Ok(())
    }

    /// Full status: staged changes (HEAD → index) and worktree changes (index → worktree).
    pub fn status(&self) -> Result<Status> {
        Ok(Status { staged: self.staged_changes()?, worktree: self.worktree_changes()? })
    }

    /// Hash a worktree file through the clean filter and write it to the object database, if there is a `batch`.
    /// Returns `None` if the file doesn't exist or can't be tracked.
    pub(crate) fn hash_worktree_file(
        &self,
        pipeline: &mut gix::filter::Pipeline<'_>,
        index: &gix::index::State,
        path: &BStr,
        previous_kind: Option<EntryKind>,
        batch: Option<&mut crate::objects::BlobBatch<'_>>,
    ) -> Result<Option<(FlatEntry, gix::index::entry::Stat)>> {
        use gix::filter::plumbing::pipeline::convert::ToGitOutcome;
        let rela = crate::repo::fs_path(path)?;
        let workdir = self.workdir()?;
        let fs_path = workdir.join(&rela);
        if crate::repo::is_beyond_symlink(workdir, path)? {
            return Ok(None);
        }
        let md = match std::fs::symlink_metadata(&fs_path) {
            Ok(md) => md,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("could not read {path}")),
        };
        // Taken before the content is read: an edit in between must not look like it was read.
        let meta = gix::index::fs::Metadata::from_path_no_follow(&fs_path)
            .with_context(|| format!("could not stat {path}"))?;
        let stat = gix::index::entry::Stat::from_fs(&meta).unwrap_or_default();
        let (data, kind) = if md.is_symlink() {
            let target = crate::repo::read_link_as_git(&fs_path).with_context(|| format!("could not read {path}"))?;
            (target, EntryKind::Link)
        } else if md.is_file() {
            let file = std::fs::File::open(&fs_path).with_context(|| format!("could not read {path}"))?;
            let mut data = Vec::with_capacity(md.len() as usize);
            match pipeline
                .convert_to_git(file, &rela, index)
                .with_context(|| format!("clean filter failed for {path}"))?
            {
                ToGitOutcome::Unchanged(mut f) => {
                    f.read_to_end(&mut data)?;
                }
                ToGitOutcome::Buffer(buf) => data.extend_from_slice(buf),
                ToGitOutcome::Process(mut r) => {
                    r.read_to_end(&mut data)?;
                }
            }
            let kind = if gix::fs::is_executable(&md) { EntryKind::BlobExecutable } else { EntryKind::Blob };
            (data, kind)
        } else {
            // Directories (nested repositories) and special files are not snapshotted or added implicitly.
            return Ok(None);
        };
        let id = match batch {
            Some(batch) => batch.add(data)?,
            None => gix::objs::compute_hash(self.object_hash(), gix::objs::Kind::Blob, &data)?,
        };
        let caps = self.git.filesystem_options()?;
        let kind = adjust_kind(previous_kind, kind, &caps);
        Ok(Some((FlatEntry { kind, id }, stat)))
    }

    /// Capture the working tree as a tree object without touching the index or HEAD.
    pub fn snapshot(&self, options: &SnapshotOptions) -> Result<Snapshot> {
        let mut snapshot = self.look_at_worktree(options, options.max_file_size, true)?;
        snapshot.tree = self.write_flat(&snapshot.flat)?;
        Ok(snapshot)
    }

    /// [`Self::snapshot`] with all tracked files, however large, and with all untracked ones or, as far as possible,
    /// none.
    pub(crate) fn snapshot_to_stash(&self, untracked: bool) -> Result<Snapshot> {
        let options = SnapshotOptions { max_file_size: u64::MAX, ..Default::default() };
        self.look_at_worktree(&options, if untracked { u64::MAX } else { 0 }, true)
    }

    /// What is in the working tree now, however large and whether or not checkpoints exclude it. Unlike
    /// [`Self::snapshot`], this saves nothing: it is for finding out what to change.
    pub(crate) fn worktree_state(&self) -> Result<WorktreeState> {
        let options = SnapshotOptions { max_file_size: crate::saving::MAX_SAVED_FILE, ..Default::default() };
        // Untracked files hardly ever matter, so large ones aren't read.
        let max_untracked = SnapshotOptions::default().max_file_size;
        let mut state = self.look_at_worktree(&options, max_untracked, false)?;
        for path in state.skipped {
            let kind = state.flat.get(&path).map_or(EntryKind::Blob, |e| e.kind);
            state.flat.insert(path, FlatEntry::new(kind, ObjectId::null(self.object_hash())));
        }
        Ok(WorktreeState { flat: state.flat, marked: state.marked })
    }

    /// [`Self::snapshot`] without the tree. Only with `store`, the contents of the files are saved. Untracked files
    /// are skipped if they are larger than `max_untracked`.
    fn look_at_worktree(&self, options: &SnapshotOptions, max_untracked: u64, store: bool) -> Result<Snapshot> {
        let changes = self.worktree_changes()?;
        let index = self.load_index()?;
        let mut flat = flat::flat_from_index_state(&index);

        let marked =
            if options.marked_files { self.changed_marked_files(&index, |_| true)? } else { Default::default() };

        let mut skipped = Vec::new();
        let mut excluded = Vec::new();
        let mut changed = 0usize;
        if !(changes.modified.is_empty()
            && changes.deleted.is_empty()
            && changes.untracked.is_empty()
            && changes.conflicted.is_empty()
            && marked.is_empty())
        {
            let (mut pipeline, _) = self.git.filter_pipeline(None)?;
            let mut batch = crate::objects::BlobBatch::new(self);
            let workdir = self.workdir()?.to_owned();
            for path in changes.deleted.iter() {
                if flat.remove(path).is_some() {
                    changed += 1;
                }
            }
            let tracked = changes.modified.iter().chain(&changes.conflicted).chain(marked.keys());
            let tracked = tracked.map(|p| (p, options.max_file_size));
            for (path, max_size) in tracked.chain(changes.untracked.iter().map(|p| (p, max_untracked))) {
                if options.excludes(path.as_ref()) {
                    excluded.push(path.clone());
                    continue;
                }
                let fs_path = workdir.join(crate::repo::fs_path(path.as_bstr())?);
                if let Ok(md) = std::fs::symlink_metadata(&fs_path)
                    && md.len() > max_size
                {
                    skipped.push(path.clone());
                    continue;
                }
                let previous = flat.get(path).map(|e| e.kind);
                let batch = if store { Some(&mut batch) } else { None };
                match self.hash_worktree_file(&mut pipeline, &index, path.as_ref(), previous, batch)? {
                    Some((entry, _)) => {
                        if flat.insert(path.clone(), entry) != Some(entry) && !marked.contains_key(path) {
                            changed += 1;
                        }
                    }
                    None => {
                        if flat.remove(path).is_some() && !marked.contains_key(path) {
                            changed += 1;
                        }
                    }
                }
            }
            batch.finish()?;
        }
        let tree = ObjectId::null(self.object_hash());
        Ok(Snapshot { tree, flat, skipped, excluded, ignored: changes.ignored, changed_vs_index: changed, marked })
    }

    /// What `commit -a` would record, or `commit -i` with the files in `spec`, without touching the index: the index's
    /// entries with the working-tree change (modification, deletion, conflict) of every selected tracked file applied.
    /// The changed files' blobs are written to the object database, as `git commit -a --dry-run` also does.
    pub fn flat_index_with_tracked_changes(&self, spec: &Pathspec) -> Result<FlatTree> {
        let changes = self.worktree_changes()?;
        let index = self.load_index()?;
        let is_known =
            |arg: &PathArg| arg.path.is_empty() || index.entries().iter().any(|entry| arg.matches(entry.path(&index)));
        if let Some(arg) = spec.args.iter().find(|arg| !is_known(arg)) {
            bail!("pathspec '{}' did not match any tracked file", arg.text);
        }
        let mut flat = flat::flat_from_index_state(&index);
        for path in changes.deleted.iter().filter(|path| spec.matches(path.as_ref())) {
            flat.remove(path);
        }
        let changed = || changes.modified.iter().chain(&changes.conflicted).filter(|path| spec.matches(path.as_ref()));
        if changed().next().is_none() {
            return Ok(flat);
        }
        let (mut pipeline, _) = self.git.filter_pipeline(None)?;
        let mut batch = crate::objects::BlobBatch::new(self);
        for path in changed() {
            let previous = flat.get(path).map(|e| e.kind);
            match self.hash_worktree_file(&mut pipeline, &index, path.as_ref(), previous, Some(&mut batch))? {
                Some((entry, _)) => {
                    flat.insert(path.clone(), entry);
                }
                None => {
                    flat.remove(path);
                }
            }
        }
        batch.finish()?;
        Ok(flat)
    }

    /// Where the regular file `path` is on disk, for reading its bytes as they are. `None` if it is
    /// anything else or not there. A link is never followed: neither `path` itself nor a directory
    /// (or, on Windows, a junction) on the way to it, so what is read belongs to the repository.
    pub fn regular_file(&self, path: &BStr) -> Result<Option<PathBuf>> {
        let file = self.workdir()?.join(crate::repo::fs_path(path)?);
        let is_file = std::fs::symlink_metadata(&file).is_ok_and(|md| md.is_file());
        Ok((is_file && !self.is_through_link(path)?).then_some(file))
    }

    /// Is `path` below a link or junction in the working tree? On disk it is then another file than
    /// the tracked one, maybe outside the repository.
    pub fn is_through_link(&self, path: &BStr) -> Result<bool> {
        let workdir = self.workdir()?;
        Ok(has_link_above(workdir, &workdir.join(crate::repo::fs_path(path)?)))
    }

    /// The files in the working tree, sorted: the tracked ones that aren't deleted, and the untracked
    /// ones that aren't ignored. Links, and what is only there through one, are not among them.
    pub fn worktree_files(&self) -> Result<Vec<BString>> {
        let workdir = self.workdir()?;
        let changes = self.worktree_changes()?;
        let deleted: BTreeSet<&BString> = changes.deleted.iter().collect();
        let changed: BTreeSet<&BString> =
            changes.modified.iter().chain(&changes.conflicted).chain(&changes.untracked).collect();
        let links_supported = self.git.filesystem_options()?.symlink;
        let index = self.load_index()?;
        let conflicts = IndexConflicts::of(&index);
        let index = flat::flat_from_index_state(&index);
        let mut through_link: BTreeMap<PathBuf, bool> = BTreeMap::new();
        let mut out = Vec::new();
        for path in index.keys().chain(&changes.conflicted).chain(&changes.untracked).collect::<BTreeSet<_>>() {
            if deleted.contains(path) {
                continue;
            }
            let file = workdir.join(crate::repo::fs_path(path.as_ref())?);
            // A file in conflict may be missing, for example because one side deleted it.
            if conflicts.contains(path) && !file.is_file() {
                continue;
            }
            // Without support for links, a tracked one is a file that holds the target.
            let tracked_link = index.get(path).is_some_and(|e| e.kind == EntryKind::Link) || conflicts.is_link(path);
            let is_link = if changed.contains(path) {
                file.is_symlink() || (tracked_link && !links_supported)
            } else {
                tracked_link
            };
            let dir = file.parent().unwrap_or(workdir).to_owned();
            if !is_link && !*through_link.entry(dir).or_insert_with(|| has_link_above(workdir, &file)) {
                out.push(path.clone());
            }
        }
        Ok(out)
    }

    /// The text of the settings file `path` in the working tree (`.veyra/…`), if there is one. See
    /// [`Self::refuse_outside`]. If the sparse checkout leaves it out, what is staged counts, see [`Self::settings_left_out`].
    pub fn read_settings(&self, path: &str) -> Result<Option<String>> {
        let file = self.workdir()?.join(path);
        self.refuse_outside(&file)?;
        match std::fs::read(&file) {
            Ok(data) => settings_text(&data, path).map(Some),
            Err(err) if is_missing(&err) => Ok(self.settings_left_out(path)?.pop().map(|(_, text)| text)),
            Err(err) => Err(err).with_context(|| {
                format!("could not read {path}, so nothing was done\n  hint: it has to be a file that you may read")
            }),
        }
    }

    /// The settings files (`.toml`) at or below `path` (`.veyra/…`) that are not in the working tree because they have the
    /// skip-worktree mark, as outside the sparse checkout: their names, and the text that is staged. The user didn't delete
    /// them, so they count. It is an error if one of them can't be read, or is in conflict and not there.
    pub fn settings_left_out(&self, path: &str) -> Result<Vec<(String, String)>> {
        use gix::index::entry::{Flags, Mode};
        let workdir = self.workdir()?;
        let index = self.load_index()?;
        let mut out = Vec::new();
        for entry in index.entries() {
            let name = entry.path(&index);
            let is_link = entry.mode == Mode::SYMLINK && flat::path_is_within(path.into(), name);
            let is_wanted = is_link || (flat::path_is_within(name, path.into()) && name.ends_with(b".toml"));
            let in_conflict = entry.stage_raw() != 0;
            if !is_wanted || !(in_conflict || entry.flags.contains(Flags::SKIP_WORKTREE)) {
                continue;
            }
            match workdir.join(crate::repo::fs_path(name)?).symlink_metadata() {
                Err(err) if is_missing(&err) => {}
                there => {
                    there.with_context(|| format!("could not read {name}, so nothing was done"))?;
                    continue;
                }
            }
            if in_conflict {
                bail!(
                    "{name} is in conflict, and it isn't in the working tree, so nothing was done\n  \
                     hint: write the file as it is to be and `veyra add {name}`, or `veyra rm {name}`"
                );
            }
            if entry.mode == Mode::SYMLINK {
                bail!(
                    "{name} is a link that isn't checked out, so {path} can't be read, and nothing was done\n  hint: {}",
                    self.how_to_check_out(name)?
                );
            }
            let text = self
                .read_blob(entry.id)
                .with_context(|| format!("could not read {name}, which isn't checked out, so nothing was done"))
                .and_then(|data| settings_text(&data, &name.to_string()))?;
            out.push((name.to_string(), text));
        }
        Ok(out)
    }

    /// The files that aren't in the working tree because they have the skip-worktree mark, as outside the sparse checkout.
    pub fn files_left_out(&self) -> Result<FlatTree> {
        use gix::index::entry::{Flags, Mode};
        let workdir = self.workdir()?;
        let index = self.load_index()?;
        let mut out = FlatTree::new();
        for entry in index.entries().iter().filter(|e| e.stage_raw() == 0 && e.flags.contains(Flags::SKIP_WORKTREE)) {
            let path = entry.path(&index);
            let kind = match entry.mode {
                Mode::FILE => EntryKind::Blob,
                Mode::FILE_EXECUTABLE => EntryKind::BlobExecutable,
                _ => continue,
            };
            if workdir.join(crate::repo::fs_path(path)?).symlink_metadata().is_err_and(|err| is_missing(&err)) {
                out.insert(path.to_owned(), FlatEntry { kind, id: entry.id });
            }
        }
        Ok(out)
    }

    /// Before the settings file `path` (`.veyra/…`) is changed: fail if it is only in the index, see
    /// [`Self::settings_left_out`]. A file written there would be outside the sparse checkout.
    pub fn refuse_left_out(&self, path: &str) -> Result<()> {
        if self.settings_left_out(path)?.is_empty() {
            return Ok(());
        }
        bail!("{path} isn't checked out, so nothing was changed\n  hint: {}", self.how_to_check_out(path.into())?)
    }

    fn how_to_check_out(&self, path: &BStr) -> Result<String> {
        Ok(match self.sparse()? {
            Some(sparse) if !sparse.includes(path) => "`veyra sparse add .veyra` checks it out".to_owned(),
            _ => format!(
                "it has the skip-worktree mark: `git update-index --no-skip-worktree {path}`, then `veyra restore {path}`"
            ),
        })
    }

    /// Fail if `file`, in the working tree, is a link out of the repository (or to nowhere), or is
    /// reached through one. The file itself doesn't have to exist.
    pub fn refuse_outside(&self, file: &Path) -> Result<()> {
        let workdir = self.workdir()?;
        if !file.is_symlink() && !has_link_above(workdir, file) {
            return Ok(());
        }
        let there = file.ancestors().find(|p| std::fs::symlink_metadata(p).is_ok()).unwrap_or(file);
        let workdir_really = std::fs::canonicalize(workdir)?;
        if !std::fs::canonicalize(there).is_ok_and(|real| real.starts_with(&workdir_really)) {
            bail!(
                "{} leads outside the repository through a link, which Veyra doesn't follow\n  \
                 hint: put the file itself there instead of a link",
                file.strip_prefix(workdir).unwrap_or(file).display()
            );
        }
        Ok(())
    }

    /// Read a worktree file and convert it to its git-internal form (clean filter) without
    /// writing it to the object database. Used for diffs.
    pub fn read_worktree_as_git(&self, path: &BStr) -> Result<Option<Vec<u8>>> {
        let (mut pipeline, index) = self.git.filter_pipeline(None)?;
        self.read_worktree_with(&mut pipeline, &index, path)
    }

    /// [`Self::read_worktree_as_git`] for reading many files.
    pub(crate) fn read_worktree_with(
        &self,
        pipeline: &mut gix::filter::Pipeline<'_>,
        index: &gix::index::State,
        path: &BStr,
    ) -> Result<Option<Vec<u8>>> {
        let workdir = self.workdir()?;
        let fs_path = workdir.join(crate::repo::fs_path(path)?);
        if crate::repo::is_beyond_symlink(workdir, path)? {
            return Ok(None);
        }
        let md = match std::fs::symlink_metadata(&fs_path) {
            Ok(md) => md,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("could not read {path}")),
        };
        if md.is_symlink() {
            return Ok(Some(crate::repo::read_link_as_git(&fs_path)?));
        }
        if !md.is_file() {
            return Ok(None);
        }
        let file = std::fs::File::open(&fs_path)?;
        let rela = crate::repo::fs_path(path)?;
        let mut out = Vec::new();
        use gix::filter::plumbing::pipeline::convert::ToGitOutcome;
        match pipeline.convert_to_git(file, &rela, index)? {
            ToGitOutcome::Unchanged(mut f) => {
                f.read_to_end(&mut out)?;
            }
            ToGitOutcome::Buffer(buf) => out.extend_from_slice(buf),
            ToGitOutcome::Process(mut r) => {
                r.read_to_end(&mut out)?;
            }
        }
        Ok(Some(out))
    }

    /// Write the given entries into the worktree (through the smudge filter), or delete the
    /// path when the entry is `None`. Deletions happen first so that file↔directory swaps work.
    /// `attributes` says which `.gitattributes` govern the written files.
    /// Returns fresh stat information for every written file.
    pub fn write_worktree(
        &self,
        changes: &[(BString, Option<FlatEntry>)],
        attributes: AttributeSource<'_>,
    ) -> Result<BTreeMap<BString, gix::index::entry::Stat>> {
        let sparse = self.sparse()?;
        self.write_worktree_with(changes, attributes, sparse.as_ref())
    }

    /// Delete the given files from the worktree, along with directories this leaves empty.
    pub fn delete_from_worktree(&self, paths: &[BString]) -> Result<()> {
        let deletions: Vec<_> = paths.iter().map(|p| (p.clone(), None)).collect();
        self.write_worktree(&deletions, AttributeSource::Worktree)?;
        Ok(())
    }

    /// The filter pipeline for writing `paths` to the worktree, reading `.gitattributes` from
    /// `attributes`.
    fn checkout_pipeline<'p>(
        &self,
        paths: impl Iterator<Item = &'p BString>,
        attributes: AttributeSource<'_>,
    ) -> Result<gix::filter::Pipeline<'_>> {
        let AttributeSource::Target(tree) = attributes else {
            return Ok(self.git.filter_pipeline(None)?.0);
        };
        let index = self.index_of_rules(".gitattributes", paths, tree)?;
        let source = gix::worktree::stack::state::attributes::Source::IdMappingThenWorktree;
        let stack = self.git.attributes_only(&index, source)?.detach();
        Ok(gix::filter::Pipeline::new(&self.git, stack)?)
    }

    /// An index with only the files called `name` in `tree` that govern `paths`, for reading them from there.
    fn index_of_rules<'p>(
        &self,
        name: &str,
        paths: impl Iterator<Item = &'p BString>,
        tree: &FlatTree,
    ) -> Result<gix::index::State> {
        let governing = governing_files(name, paths, tree);
        // Partial clones: they may not be among the files being written.
        if self.is_partial() {
            self.ensure_objects(governing.iter().map(|(_, e)| e.id))?;
        }
        let mut index = gix::index::State::new(self.object_hash());
        for (path, entry) in governing {
            index.dangerously_push_entry(
                Default::default(),
                entry.id,
                gix::index::entry::Flags::empty(),
                gix::index::entry::Mode::FILE,
                path.as_ref(),
            );
        }
        index.sort_entries();
        Ok(index)
    }

    /// Those of `files` that may have been ignored at `time` (in seconds), when the files in `tree` were there: because of
    /// the `.gitignore` files in it, of those that are there now (one that ignores itself isn't in `tree`), or of the rules
    /// that are elsewhere. If these may have changed since, that is all of `files`.
    pub fn maybe_ignored_at(&self, time: i64, tree: &FlatTree, files: Vec<BString>) -> Result<BTreeSet<BString>> {
        use gix::worktree::stack::state::ignore::Source;
        if files.is_empty() || self.other_ignore_rules_changed_since(time)? {
            return Ok(files.into_iter().collect());
        }
        let index = self.index_of_rules(".gitignore", files.iter(), tree)?;
        let mut out = BTreeSet::new();
        for source in [Source::IdMapping, Source::WorktreeThenIdMappingIfNotSkipped] {
            let mut stack = self.git.excludes(&index, None, source)?;
            for path in &files {
                let file = gix::path::from_bstr(path.as_bstr())?;
                if stack.at_path(file.as_ref(), Some(gix::index::entry::Mode::FILE))?.is_excluded() {
                    out.insert(path.clone());
                }
            }
        }
        Ok(out)
    }

    /// Was `.git/info/exclude`, the file of `core.excludesFile`, or the configuration that names it, written after `time`?
    fn other_ignore_rules_changed_since(&self, time: i64) -> Result<bool> {
        let config = self.git.config_snapshot();
        let mut files: BTreeSet<PathBuf> =
            config.plumbing().sections().filter_map(|section| section.meta().path.clone()).collect();
        files.insert(self.common_dir().join("info").join("exclude"));
        match config.trusted_path("core.excludesFile")? {
            Some(file) => files.insert(file),
            None => {
                let default = gix::path::env::xdg_config("ignore", &mut |name| gix::path::env::var(name));
                default.is_some_and(|file| files.insert(file))
            }
        };
        Ok(files.iter().filter_map(|file| file.metadata().ok()?.modified().ok()).any(|modified| {
            let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            since_epoch.as_secs() as i64 > time
        }))
    }

    /// Like [`Repo::write_worktree`], with an explicit sparse cone: paths outside it are never
    /// written (but may be deleted).
    ///
    /// What the checkpoint before the command doesn't have is saved first. If that can't be done, this fails without
    /// changing anything, unless the command asked [`Self::before_overwriting`] for something else.
    pub fn write_worktree_with(
        &self,
        changes: &[(BString, Option<FlatEntry>)],
        attributes: AttributeSource<'_>,
        sparse: Option<&crate::sparse::Sparse>,
    ) -> Result<BTreeMap<BString, gix::index::entry::Stat>> {
        let workdir = self.workdir()?.to_owned();
        let caps = self.git.filesystem_options()?;
        let mut stats = BTreeMap::new();
        if changes.is_empty() {
            return Ok(stats);
        }
        self.before_overwriting(changes, sparse, crate::saving::Loss::Refuse)?;
        // Partial clones: fetch the blobs about to be written in one round trip.
        if self.is_partial() {
            self.ensure_objects(changes.iter().filter_map(|(p, e)| {
                e.filter(|e| e.kind != EntryKind::Commit && sparse.is_none_or(|s| s.includes(p.as_ref()))).map(|e| e.id)
            }))?;
        }

        self.note_writing();
        // 1) Deletions, deepest first.
        let mut deletions: Vec<&BString> = changes.iter().filter(|(_, e)| e.is_none()).map(|(p, _)| p).collect();
        deletions.sort_by(|a, b| b.cmp(a));
        for path in deletions {
            let fs_path = workdir.join(crate::repo::fs_path(path.as_bstr())?);
            // Below a link are other files than the one to delete, maybe outside the repository.
            if has_link_above(&workdir, &fs_path) {
                continue;
            }
            match std::fs::symlink_metadata(&fs_path) {
                Ok(md) if md.is_dir() && !md.is_symlink() => {
                    // A submodule directory or an empty dir: only remove if empty.
                    let _ = std::fs::remove_dir(&fs_path);
                }
                Ok(_) => {
                    remove_file_force(&fs_path).with_context(|| format!("could not delete {}", fs_path.display()))?;
                }
                Err(_) => {}
            }
            prune_empty_parents(&workdir, &fs_path);
        }

        // 2) Writes.
        let written = changes.iter().filter(|(_, e)| e.is_some()).map(|(p, _)| p);
        let mut pipeline = self.checkout_pipeline(written, attributes)?;
        // Links last: on Windows a link has to be made for a file or for a directory, so what it
        // leads to should be there.
        let is_link = |e: &FlatEntry| e.kind == EntryKind::Link;
        let writes = changes.iter().filter_map(|(p, e)| e.map(|e| (p, e)));
        let (links, files): (Vec<_>, Vec<_>) = writes.partition(|(_, e)| is_link(e));
        for (path, entry) in files.into_iter().chain(links) {
            if sparse.is_some_and(|s| !s.includes(path.as_ref())) {
                continue; // outside the sparse checkout: stays skip-worktree
            }
            let fs_path = workdir.join(crate::repo::fs_path(path.as_bstr())?);
            if let Some(parent) = fs_path.parent() {
                ensure_dir(&workdir, parent)?;
            }
            // A directory may be in the way of a file.
            if let Ok(md) = std::fs::symlink_metadata(&fs_path)
                && md.is_dir()
                && !md.is_symlink()
            {
                if entry.kind == EntryKind::Commit {
                    continue;
                }
                crate::checkout::remove_empty_directories(&fs_path);
                if fs_path.is_dir() {
                    bail!("cannot write {}: a non-empty directory is in the way", fs_path.display());
                }
            }
            match entry.kind {
                EntryKind::Commit => {
                    std::fs::create_dir_all(&fs_path)?;
                    continue;
                }
                EntryKind::Tree => continue,
                EntryKind::Link if caps.symlink => {
                    let target = self.read_blob(entry.id)?;
                    let _ = remove_file_force(&fs_path);
                    create_symlink(&crate::repo::fs_path(target.as_bstr())?, &fs_path)?;
                }
                EntryKind::Link => {
                    let target = self.read_blob(entry.id)?;
                    write_file(&fs_path, &target)?;
                }
                EntryKind::Blob | EntryKind::BlobExecutable => {
                    let data = self.read_blob(entry.id)?;
                    let opts = gix::filter::plumbing::pipeline::convert::to_worktree::Options::default();
                    let mut outcome = pipeline
                        .convert_to_worktree(&data, path.as_ref(), opts)
                        .with_context(|| format!("smudge filter failed for {path}"))?;
                    if let Some(bytes) = outcome.as_bytes() {
                        write_file(&fs_path, bytes)?;
                    } else if let Some(read) = outcome.as_read() {
                        let mut buf = Vec::new();
                        read.read_to_end(&mut buf)?;
                        write_file(&fs_path, &buf)?;
                    } else {
                        bail!("delayed filter output is not supported (path {path})");
                    }
                    set_executable(&fs_path, entry.kind == EntryKind::BlobExecutable && caps.executable_bit)?;
                }
            }
            if let Ok(meta) = gix::index::fs::Metadata::from_path_no_follow(&fs_path) {
                stats.insert(path.clone(), gix::index::entry::Stat::from_fs(&meta).unwrap_or_default());
            }
        }
        Ok(stats)
    }

    /// Make the worktree match `target` for the paths where `current` and `target` differ.
    /// `attributes` is the state whose `.gitattributes` apply: usually `target` itself, but
    /// `target` may hold only the paths being changed. Returns stats for written files.
    pub fn apply_worktree(
        &self,
        current: &FlatTree,
        target: &FlatTree,
        attributes: &FlatTree,
    ) -> Result<BTreeMap<BString, gix::index::entry::Stat>> {
        let changes: Vec<_> = flat::diff(current, target).into_iter().map(|c| (c.path, c.new)).collect();
        self.write_worktree(&changes, AttributeSource::Target(attributes))
    }
}

/// Is `path` a `.gitattributes` file, in any directory?
pub fn is_attributes_file(path: &BStr) -> bool {
    path.rsplit(|b| *b == b'/').next() == Some(b".gitattributes")
}

/// The `.gitattributes` files in `tree` that apply to any of `paths`: those in the root and in
/// each directory above a path.
fn governing_files<'p>(
    name: &str,
    paths: impl Iterator<Item = &'p BString>,
    tree: &FlatTree,
) -> Vec<(BString, FlatEntry)> {
    let mut dirs: BTreeSet<&[u8]> = BTreeSet::new();
    for path in paths {
        let mut dir: &[u8] = path.as_ref();
        // Parents of a known directory are known too.
        while let Some(slash) = dir.rfind_byte(b'/') {
            dir = &dir[..slash];
            if !dirs.insert(dir) {
                break;
            }
        }
        dirs.insert(b"");
    }
    dirs.into_iter()
        .filter_map(|dir| {
            let mut file = BString::from(dir);
            if !dir.is_empty() {
                file.push(b'/');
            }
            file.extend_from_slice(name.as_bytes());
            // Git doesn't follow such a file if it is a symbolic link.
            let entry = tree.get(&file).filter(|e| matches!(e.kind, EntryKind::Blob | EntryKind::BlobExecutable))?;
            Some((file, *entry))
        })
        .collect()
}

/// Keep an existing index mode when the filesystem can't express it.
pub(crate) fn adjust_kind(previous: Option<EntryKind>, found: EntryKind, caps: &gix::fs::Capabilities) -> EntryKind {
    match (previous, found) {
        (Some(EntryKind::BlobExecutable), EntryKind::Blob) if !caps.executable_bit => EntryKind::BlobExecutable,
        (Some(EntryKind::Link), EntryKind::Blob | EntryKind::BlobExecutable) if !caps.symlink => EntryKind::Link,
        (_, kind) => kind,
    }
}

fn ensure_dir(workdir: &Path, dir: &Path) -> Result<()> {
    // If a file is in the way of a directory, remove it (it was deleted/replaced as part of the change set).
    let mut cur = PathBuf::new();
    for comp in dir.strip_prefix(workdir).unwrap_or(dir).components() {
        cur.push(comp);
        let full = workdir.join(&cur);
        if let Ok(md) = std::fs::symlink_metadata(&full)
            && !md.is_dir()
        {
            if md.is_symlink() && !crate::repo::is_certainly_symlink(&full) {
                bail!("cannot write below {}: a link or junction is in the way", full.display());
            }
            remove_file_force(&full).with_context(|| format!("could not replace {}", full.display()))?;
        }
    }
    std::fs::create_dir_all(dir).with_context(|| format!("could not create directory {}", dir.display()))
}

fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    // Write to a temporary file next to the target, then rename: never leave a half-written file.
    let tmp = path.with_file_name(format!(
        ".{}.veyra-tmp",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    std::fs::write(&tmp, data).with_context(|| format!("could not write {}", path.display()))?;
    match std::fs::symlink_metadata(path) {
        // The rename replaces a link, but on Windows not one to a directory.
        Ok(md) if md.is_symlink() => {
            if cfg!(windows) {
                let _ = remove_file_force(path);
            }
        }
        // Read-only files (common on Windows) would make the rename fail.
        Ok(_) => drop(make_writable(path)),
        Err(_) => {}
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err).with_context(|| format!("could not replace {}", path.display()))
        }
    }
}

/// Not for links: it changes the file they lead to.
fn make_writable(path: &Path) -> std::io::Result<()> {
    let mut perms = std::fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(path, perms)
}

/// Delete the file or link at `path`, never what a link leads to.
pub(crate) fn remove_file_force(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|md| md.is_symlink()) {
        // Windows deletes links to directories as directories.
        return match std::fs::remove_file(path) {
            Err(_) if cfg!(windows) => std::fs::remove_dir(path),
            result => result,
        };
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            make_writable(path)?;
            std::fs::remove_file(path)
        }
        Err(err) => Err(err),
    }
}

/// Is a directory between `workdir` and `path` (which is in it) a link?
pub(crate) fn has_link_above(workdir: &Path, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|dir| *dir != workdir)
        .any(|dir| std::fs::symlink_metadata(dir).is_ok_and(|md| md.is_symlink()))
}

fn prune_empty_parents(workdir: &Path, path: &Path) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == workdir || !d.starts_with(workdir) {
            break;
        }
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    let mode = perms.mode();
    let new = if executable { mode | 0o111 } else { mode & !0o111 };
    if new != mode {
        perms.set_mode(new);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link).with_context(|| format!("could not create symlink {}", link.display()))
}

#[cfg(windows)]
fn create_symlink(target: &Path, link: &Path) -> Result<()> {
    // Windows follows only `\` in a link, and has different links for files and directories.
    let target = PathBuf::from(target.to_string_lossy().replace('/', "\\"));
    let leads_to_directory = link.parent().is_some_and(|dir| dir.join(&target).is_dir());
    if leads_to_directory {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
    .with_context(|| format!("could not create symlink {}", link.display()))
}

/// How many times a worktree scan is attempted when files keep changing while it reads them.
const SCAN_ATTEMPTS: usize = 10;

/// A worktree scan read a file while another program was rewriting it.
///
/// gix's status `stat`s a tracked file and later hashes exactly the length that `stat` reported.
/// A writer that truncates and rewrites the file in between (as most programs do when they save
/// a file) makes that read end early ("failed to fill whole buffer"); one that deletes or renames
/// it makes the open fail with "not found". Neither means anything is wrong: the scan just has to
/// look again, the way `git status` would on its next run.
#[derive(Debug)]
struct ChangedWhileRead(String);

impl std::fmt::Display for ChangedWhileRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChangedWhileRead {}

/// Turn an error from gix's status iterator into Veyra's: a file that changed under the scan
/// becomes [`ChangedWhileRead`] (so the scan is retried), anything else is reported as before.
fn scan_error(e: gix::Error) -> anyhow::Error {
    let raced = e
        .iter_errors()
        .filter_map(|err| err.downcast_ref::<std::io::Error>())
        .any(|io| matches!(io.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::NotFound));
    if raced { anyhow::Error::new(ChangedWhileRead(e.to_string())) } else { anyhow!("status failed: {e}") }
}

/// Run `scan` until it finishes without racing a writer, at most `attempts` times, pausing a
/// little longer each time (up to 100 ms) so the writer can finish. Other errors are returned
/// at once.
fn retry_while_files_change<T>(attempts: usize, mut scan: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = String::new();
    for attempt in 0..attempts {
        match scan() {
            Err(err) => last = err.downcast::<ChangedWhileRead>()?.0,
            done => return done,
        }
        if attempt + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis((10u64 << attempt).min(100)));
        }
    }
    bail!(
        "status failed: files in the working tree kept changing while Veyra read them ({last})\n  \
         hint: another program is writing to the working tree; run the command again"
    )
}

/// Is there nothing? (On Windows, a file in the place of the folder is "not found", too. And there can't be a file with a
/// name like `a|b`, which a repository from another system may have.)
fn is_missing(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidFilename)
}

/// The text of a settings file (`.veyra/…`), called `name`. It is UTF-8, with or without a byte order mark, or UTF-16 with
/// one, as some Windows programs write it. Anything else is an error, because without its settings a check could pass that
/// shouldn't.
pub fn settings_text(data: &[u8], name: &str) -> Result<String> {
    let utf16 = |data: &[u8], read: fn([u8; 2]) -> u16| {
        let units = data.chunks(2).map(|unit| unit.try_into().map_or(0xd800, read));
        char::decode_utf16(units).collect::<Result<String, _>>().ok()
    };
    let text = match data {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        _ => String::from_utf8(data.to_vec()).ok(),
    };
    text.with_context(|| format!("{name} isn't text in UTF-8, so nothing was done\n  hint: save it as UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_text_or_an_error() {
        let utf16 = |unit: fn(u16) -> [u8; 2]| {
            "\u{feff}a = \"\u{f6}\u{1f980}\"".encode_utf16().flat_map(unit).collect::<Vec<u8>>()
        };
        let text = "a = \"\u{f6}\u{1f980}\"";
        for data in
            [text.as_bytes(), format!("\u{feff}{text}").as_bytes(), &utf16(u16::to_le_bytes), &utf16(u16::to_be_bytes)]
        {
            assert_eq!(settings_text(data, "x").unwrap(), text, "{data:?}");
        }
        assert_eq!(settings_text(b"", "x").unwrap(), "");
        for data in [&b"a = \"\xf6\""[..], b"\xef\xbb\xbf\xff", b"\xff\xfea", b"\xff\xfea\0\0\xd8", b"\xfe\xff\xd8\0"] {
            let err = settings_text(data, "the-file").unwrap_err().to_string();
            assert!(err.contains("the-file") && err.contains("save it as UTF-8"), "{data:?}: {err}");
        }
    }

    /// The error gix's status produces when a file shrinks between its `stat` and its read: it
    /// hashes exactly the length the `stat` reported, and the stream ends early. This is the very
    /// function gix-status uses, fed a stream that is shorter than the length it was promised.
    fn shrunk_while_hashing() -> gix::Error {
        let mut now_shorter: &[u8] = b"1";
        gix::objs::compute_stream_hash(
            gix::hash::Kind::Sha1,
            gix::objs::Kind::Blob,
            &mut now_shorter,
            2,
            &mut gix::progress::Discard,
            &std::sync::atomic::AtomicBool::default(),
        )
        .unwrap_err()
    }

    #[test]
    fn a_file_that_shrinks_while_status_hashes_it_is_a_concurrent_change() {
        let err = scan_error(shrunk_while_hashing());
        assert!(err.downcast_ref::<ChangedWhileRead>().is_some(), "not recognised as a race: {err:#}");
    }

    #[test]
    fn a_file_that_vanishes_while_status_reads_it_is_a_concurrent_change() {
        let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
        let err = scan_error(gix::hash::io::from_std_io(gone));
        assert!(err.downcast_ref::<ChangedWhileRead>().is_some(), "not recognised as a race: {err:#}");
    }

    #[test]
    fn other_status_errors_are_reported_as_before() {
        let denied = std::io::Error::other("disk on fire");
        let err = scan_error(gix::hash::io::from_std_io(denied));
        assert!(err.downcast_ref::<ChangedWhileRead>().is_none());
        assert_eq!(err.to_string(), "status failed: disk on fire");
    }

    #[test]
    fn what_may_have_been_ignored_is_known_from_the_rules_of_that_time() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), Some("main")).unwrap();
        let rules = [
            (".gitignore", "*.log\n!keep.log\nout/\n"),
            ("sub/.gitignore", "/x.tmp\n"),
            ("sub/other.gitignore", "*\n"),
        ];
        let blob = |text: &str| FlatEntry { id: repo.write_blob(text.as_bytes()).unwrap(), kind: EntryKind::Blob };
        let tree: FlatTree = rules.iter().map(|(path, text)| (BString::from(*path), blob(text))).collect();
        // They are different now. One that ignores itself can't be in the snapshot.
        std::fs::write(dir.path().join(".gitignore"), "later\n").unwrap();
        std::fs::create_dir(dir.path().join("cache")).unwrap();
        std::fs::write(dir.path().join("cache/.gitignore"), "*\n").unwrap();
        let files =
            ["a.log", "keep.log", "out/deep/f", "sub/x.tmp", "x.tmp", "sub/deep/x.tmp", "later", "cache/f", "f.rs"];
        let ignored = |time: i64| -> Vec<String> {
            let maybe = repo.maybe_ignored_at(time, &tree, files.iter().map(|f| BString::from(*f)).collect()).unwrap();
            maybe.iter().map(|path| path.to_string()).collect()
        };
        assert_eq!(ignored(i64::MAX), ["a.log", "cache/f", "later", "out/deep/f", "sub/x.tmp"]);
        // The rules elsewhere, or the configuration, were written since. (Here, that is when the repository was made.)
        assert_eq!(ignored(0).len(), files.len());
        assert!(repo.maybe_ignored_at(0, &tree, Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn a_scan_that_raced_a_writer_is_run_again() {
        let mut calls = 0;
        let out = retry_while_files_change(SCAN_ATTEMPTS, || {
            calls += 1;
            if calls < 3 { Err(scan_error(shrunk_while_hashing())) } else { Ok(calls) }
        });
        assert_eq!(out.unwrap(), 3);
    }

    #[test]
    fn a_scan_that_keeps_racing_gives_up_with_a_clear_error() {
        let mut calls = 0;
        let err = retry_while_files_change(SCAN_ATTEMPTS, || -> Result<()> {
            calls += 1;
            Err(scan_error(shrunk_while_hashing()))
        })
        .unwrap_err()
        .to_string();
        assert_eq!(calls, SCAN_ATTEMPTS);
        assert!(
            err.starts_with("status failed: files in the working tree kept changing while Veyra read them"),
            "{err}"
        );
        assert!(err.contains("run the command again"), "{err}");
    }

    #[test]
    fn other_scan_errors_are_not_retried() {
        let mut calls = 0;
        let err = retry_while_files_change(SCAN_ATTEMPTS, || -> Result<()> {
            calls += 1;
            Err(anyhow!("status failed: corrupt index"))
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(err.to_string(), "status failed: corrupt index");
    }

    #[test]
    fn attributes_that_govern_a_path_are_those_above_it() {
        let id = ObjectId::null(gix::hash::Kind::Sha1);
        let files = [".gitattributes", "a/.gitattributes", "a/b/c/.gitattributes", "x/.gitattributes", "a/b/f.txt"];
        let tree: FlatTree = files.iter().map(|p| (BString::from(*p), FlatEntry::new(EntryKind::Blob, id))).collect();
        let governing = |paths: &[&str]| -> Vec<String> {
            let paths: Vec<BString> = paths.iter().map(|p| BString::from(*p)).collect();
            governing_files(".gitattributes", paths.iter(), &tree).into_iter().map(|(p, _)| p.to_string()).collect()
        };
        assert_eq!(governing(&["f.txt"]), [".gitattributes"]);
        assert_eq!(governing(&["a/b/f.txt", "a/b/g.txt"]), [".gitattributes", "a/.gitattributes"]);
        assert_eq!(governing(&["a/b/c/f", "x/y/f"]).len(), 4);
        assert!(governing(&[]).is_empty());
        assert!(is_attributes_file("a/.gitattributes".into()) && is_attributes_file(".gitattributes".into()));
        assert!(!is_attributes_file("a.gitattributes".into()));
    }

    #[test]
    fn rejects_paths_that_escape_or_touch_git_dir() {
        for bad in ["../x", "a/../../x", ".git/config", "a/.GIT/hooks", "a/.git./x", "git~1/config", "/abs", "a//b"] {
            assert!(validate_worktree_path(bad.into()).is_err(), "{bad} should be rejected");
        }
        for good in ["a", "src/main.rs", ".gitignore", "a/.github/workflows/ci.yml", "x.git"] {
            assert!(validate_worktree_path(good.into()).is_ok(), "{good} should be accepted");
        }
    }
}
