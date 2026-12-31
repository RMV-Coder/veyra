//! The journal itself: storage, locking, transactions and garbage-collection protection.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use veyra_core::gix;
use veyra_core::gix::objs::tree::EntryKind;
use veyra_core::refs::BranchSettings;
use veyra_core::stash::STASH_REF;
use veyra_core::worktree::SnapshotOptions;
use veyra_core::{ObjectId, Repo};

use crate::complete::complete;
use crate::linked::LinkedChange;
use crate::view::{self, Captured, View, parse_id};

/// The ref that keeps the main worktree's journal objects alive through `git gc`
/// (linked worktrees use `refs/veyra/keep-<id>`; see `Repo::keep_ref`).
pub const KEEP_REF: &str = "refs/veyra/keep";

/// One journaled operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    /// Seconds since the Unix epoch.
    pub time: i64,
    /// The command line that caused it.
    pub command: String,
    /// commit, switch, branch, tag, reset, merge, add, checkpoint, undo, redo, external, …
    pub kind: String,
    pub summary: String,
    pub before: View,
    pub after: View,
    /// For undo/redo: the operation that was undone or redone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Paths that differed between index and worktree when `before` was captured.
    #[serde(default)]
    pub worktree_changes: usize,
    /// What it did to linked worktrees. Absent from records made before Veyra 1.3.37.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked: Vec<LinkedChange>,
    /// What the configuration said about the branches it deleted. Absent from records made before Veyra 1.5.1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branch_settings: Vec<BranchSettings>,
}

/// Parse the journal's JSON-lines text. A torn final line (a crash mid-append) is ignored rather
/// than poisoning the log; any other bad line is an error.
pub fn parse_log(text: &str) -> Result<Vec<Operation>> {
    let total = text.lines().count();
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Operation>(line) {
            Ok(op) => out.push(op),
            Err(_) if i + 1 == total && !text.ends_with('\n') => {}
            Err(err) => bail!("operation log is corrupt at line {}: {err}", i + 1),
        }
    }
    Ok(out)
}

impl Operation {
    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(8)]
    }

    /// An operation that changed nothing restorable (checkpoints, no-op commands).
    pub fn is_noop(&self, repo: &Repo) -> bool {
        self.linked.is_empty()
            && self.before.worktree == self.after.worktree
            && self.before.same_marks(&self.after)
            && self.before.same_except_marks(&self.after, repo)
            && self.before.same_messages(&self.after, repo)
    }

    /// Can `veyra undo` target this operation?
    pub fn is_undoable(&self, repo: &Repo) -> bool {
        !matches!(self.kind.as_str(), "undo" | "redo" | "checkpoint" | "init" | "push") && !self.is_noop(repo)
    }
}

/// Settings that shape snapshots and retention, read from `veyra.*` git config.
#[derive(Debug, Clone)]
pub struct Settings {
    pub snapshot: SnapshotOptions,
    /// Take checkpoints on read-only commands too (`veyra.autoCheckpoint`).
    pub auto_checkpoint: bool,
}

impl Settings {
    pub fn from_repo(repo: &Repo) -> Settings {
        let mut snapshot = SnapshotOptions::default();
        if let Some(size) = repo.config_int("veyra.checkpointMaxFileSize")
            && size > 0
        {
            snapshot.max_file_size = size as u64;
        }
        snapshot.exclude = repo.config_strings("veyra.checkpointExclude");
        Settings { snapshot, auto_checkpoint: repo.config_bool("veyra.autoCheckpoint").unwrap_or(false) }
    }
}

/// Access to a repository's operation log.
pub struct OpLog<'r> {
    pub(crate) repo: &'r Repo,
    pub(crate) dir: PathBuf,
    pub settings: Settings,
}

/// Exclusive lock on the journal; released on drop.
pub(crate) struct Lock {
    path: PathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl<'r> OpLog<'r> {
    pub fn open(repo: &'r Repo) -> Result<Self> {
        let dir = repo.veyra_dir();
        Ok(OpLog { repo, dir, settings: Settings::from_repo(repo) })
    }

    pub fn repo(&self) -> &'r Repo {
        self.repo
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("oplog.jsonl")
    }

    /// All operations, oldest first.
    pub fn operations(&self) -> Result<Vec<Operation>> {
        let path = self.log_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
        };
        parse_log(&text)
    }

    /// Find an operation by id or unique id prefix.
    pub fn find(&self, query: &str) -> Result<Operation> {
        let ops = self.operations()?;
        let matches: Vec<&Operation> = ops.iter().filter(|op| op.id.starts_with(query)).collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => bail!("no operation or checkpoint with id '{query}'\n  hint: see `veyra op log`"),
            _ => bail!("'{query}' is ambiguous; use more characters"),
        }
    }

    pub(crate) fn lock(&self) -> Result<Lock> {
        std::fs::create_dir_all(&self.dir).with_context(|| format!("could not create {}", self.dir.display()))?;
        let path = self.dir.join("lock");
        // Wait up to ~30 s: Veyra commands queue behind each other rather than failing.
        const ATTEMPTS: u32 = 300;
        for attempt in 0..ATTEMPTS {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", std::process::id());
                    return Ok(Lock { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    // A lock older than 10 minutes is left over from a crash.
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age.as_secs() > 600);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    if attempt + 1 == ATTEMPTS {
                        bail!(
                            "another Veyra command is running (lock file {} exists)\n  hint: if no Veyra process is running, delete that file",
                            path.display()
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                // Windows: the previous holder is still deleting the file ("delete pending").
                Err(err)
                    if cfg!(windows)
                        && err.kind() == std::io::ErrorKind::PermissionDenied
                        && attempt + 1 < ATTEMPTS =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(err) => return Err(err).with_context(|| format!("could not create {}", path.display())),
            }
        }
        unreachable!()
    }

    /// Start journaling a mutating command. Captures the `before` view (with a worktree
    /// snapshot — the automatic checkpoint) and records changes made by plain `git` since
    /// the last operation as an `external` operation.
    pub fn begin(&self, kind: &str, command: &str, touches_worktree: bool) -> Result<Transaction<'_, 'r>> {
        let lock = self.lock()?;
        let before = view::capture(self.repo, Some(&self.settings.snapshot))?;
        self.record_external_changes(&before)?;
        if let Some(files) = &before.worktree_flat {
            self.repo.start_saving(files.clone(), before.unsaved.clone(), self.settings.snapshot.clone());
        }
        Ok(Transaction {
            log: self,
            _saving: Saving(self.repo),
            _lock: lock,
            kind: kind.to_owned(),
            command: command.to_owned(),
            before,
            touches_worktree,
            target: None,
            linked: Vec::new(),
        })
    }

    /// If refs/HEAD/index changed since the last journaled operation, record that as an
    /// `external` operation so undo stays correct after plain `git` commands.
    fn record_external_changes(&self, current: &Captured) -> Result<()> {
        let Some(last) = self.operations()?.pop() else {
            return Ok(());
        };
        if last.after.same_repository_state(&current.view, self.repo) {
            return Ok(());
        }
        // Worktree effects of external commands can't be told apart from the user's own
        // edits, so the external op carries no worktree snapshots (see apply.rs).
        let before = last.after.clone().without_worktree();
        let after = current.view.clone().without_worktree();
        let summary = describe_external(self.repo, &before, &after);
        let op = Operation {
            id: new_op_id(),
            time: veyra_core::time::now_seconds(),
            command: "(outside Veyra, e.g. plain git)".into(),
            kind: "external".into(),
            summary,
            before,
            after,
            target: None,
            worktree_changes: 0,
            linked: Vec::new(),
            branch_settings: Vec::new(),
        };
        self.append(&op)
    }

    pub(crate) fn append(&self, op: &Operation) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut line = serde_json::to_string(op)?;
        line.push('\n');
        self.drop_torn_tail()?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .context("could not open the operation log")?;
        file.write_all(line.as_bytes())?;
        file.sync_data().ok();
        self.protect(op)?;
        Ok(())
    }

    /// A crash in the middle of an append leaves a partial last line. It's ignored when reading,
    /// but appending after it would turn it into a corrupt line in the middle of the log, so cut
    /// it off first (under the journal lock).
    fn drop_torn_tail(&self) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let path = self.log_path();
        let mut file = match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).context("could not open the operation log"),
        };
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(());
        }
        let mut last = [0u8; 1];
        file.seek(SeekFrom::Start(len - 1))?;
        file.read_exact(&mut last)?;
        if last[0] == b'\n' {
            return Ok(());
        }
        let mut data = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut data)?;
        let keep = data.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
        file.set_len(keep as u64)?;
        file.sync_data().ok();
        Ok(())
    }

    /// Record a worktree-only checkpoint. Returns `None` if nothing changed since the last snapshot.
    pub fn checkpoint(&self, message: Option<&str>, command: &str, force_new: bool) -> Result<Option<Operation>> {
        let tx = self.begin("checkpoint", command, false)?;
        let last_tree = self
            .operations()?
            .iter()
            .rev()
            .find_map(|op| op.after.worktree.clone().or_else(|| op.before.worktree.clone()));
        if !force_new && last_tree.is_some() && last_tree == tx.before.view.worktree {
            return Ok(None);
        }
        let summary = message.map(str::to_owned).unwrap_or_else(|| "checkpoint".into());
        Ok(Some(tx.commit_unchanged(&summary)?))
    }

    /// Take a checkpoint if automatic checkpoints are enabled and something changed.
    pub fn auto_checkpoint(&self, command: &str) -> Result<Option<Operation>> {
        if !self.settings.auto_checkpoint || self.repo.git().workdir().is_none() {
            return Ok(None);
        }
        self.checkpoint(Some("auto"), command, false)
    }

    /// Keep everything an operation references reachable, so `git gc` can't prune it.
    /// `refs/veyra/keep` points to a commit whose tree holds every snapshot and index tree,
    /// and whose parents are the commits operations orphaned.
    fn protect(&self, op: &Operation) -> Result<()> {
        let repo = self.repo;
        let previous = repo.ref_target(&repo.keep_ref())?;
        let (base_tree, mut parents) = match previous {
            Some(keep) => {
                let info = repo.commit_info(keep)?;
                (info.tree, info.parents)
            }
            None => (repo.empty_tree_id(), Vec::new()),
        };
        let mut known: BTreeSet<ObjectId> = parents.iter().copied().collect();
        let mut editor = repo.git().edit_tree(base_tree)?;
        let kept = Kept::by(repo, op)?;
        parents.extend(kept.new_commits(repo, &mut known));
        for (path, kind, id) in kept.objects {
            editor.upsert(path, kind, id)?;
        }
        let tree = editor.write()?.detach();
        write_keep_commit(repo, tree, &parents, previous)
    }

    /// Drop operations older than `older_than` seconds (always keeping the newest `keep_min`),
    /// then rebuild `refs/veyra/keep`. Returns the number of operations removed.
    pub fn prune(&self, older_than: i64, keep_min: usize) -> Result<usize> {
        let _lock = self.lock()?;
        let ops = self.operations()?;
        let cutoff = veyra_core::time::now_seconds() - older_than;
        let protected_from = ops.len().saturating_sub(keep_min);
        let (kept, removed): (Vec<_>, Vec<_>) =
            ops.into_iter().enumerate().partition(|(i, op)| *i >= protected_from || op.time >= cutoff);
        if removed.is_empty() {
            return Ok(0);
        }
        let kept: Vec<Operation> = kept.into_iter().map(|(_, op)| op).collect();

        // Rewrite the log atomically.
        let tmp = self.dir.join("oplog.jsonl.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            for op in &kept {
                writeln!(f, "{}", serde_json::to_string(op)?)?;
            }
            f.sync_data().ok();
        }
        std::fs::rename(&tmp, self.log_path())?;

        // Rebuild the keep commit from scratch.
        let repo = self.repo;
        let previous = repo.ref_target(&repo.keep_ref())?;
        let mut parents = Vec::new();
        let mut known = BTreeSet::new();
        let mut editor = repo.git().edit_tree(repo.empty_tree_id())?;
        for op in &kept {
            let kept = Kept::by(repo, op)?;
            parents.extend(kept.new_commits(repo, &mut known));
            for (path, kind, id) in kept.objects {
                editor.upsert(path, kind, id)?;
            }
        }
        let tree = editor.write()?.detach();
        write_keep_commit(repo, tree, &parents, previous)?;
        Ok(removed.len())
    }
}

/// What an operation needs for being undone and redone.
#[derive(Default)]
struct Kept {
    /// Where these go in the tree of the keep commit.
    objects: Vec<(String, EntryKind, ObjectId)>,
    /// Its parents.
    commits: Vec<ObjectId>,
    /// More parents: the stash entries, unless the list names one that is gone. (It doesn't keep them for long itself,
    /// because any of them can be dropped.)
    stashes: Vec<ObjectId>,
}

impl Kept {
    fn by(repo: &Repo, op: &Operation) -> Result<Kept> {
        let prefix = format!("ops/{}/{}", &op.id[..2], op.id);
        let mut kept = Kept::default();
        kept.add(repo, &format!("{prefix}/before"), &op.before)?;
        kept.add(repo, &format!("{prefix}/after"), &op.after)?;
        for (i, change) in op.linked.iter().enumerate() {
            for (when, worktree) in [("before", &change.before), ("after", &change.after)] {
                let Some(worktree) = worktree else { continue };
                let name = format!("{prefix}/linked-{i}-{when}");
                kept.objects.push((format!("{name}-notes"), EntryKind::Tree, parse_id(&worktree.notes)?));
                kept.commits.extend(worktree.commit.as_deref().map(parse_id).transpose()?);
                if let Some(directory) = &worktree.directory {
                    kept.add(repo, &name, &directory.view)?;
                }
            }
        }
        // (Those that a branch points to are kept by it. If it moves away, they are orphaned.)
        let on_branches: BTreeSet<ObjectId> = op.after.refs.values().filter_map(|hex| parse_id(hex).ok()).collect();
        kept.commits.retain(|commit| !on_branches.contains(commit));
        kept.commits.extend(orphaned_commits(repo, &op.before, &op.after));
        Ok(kept)
    }

    /// The parents that aren't `known` yet.
    fn new_commits(&self, repo: &Repo, known: &mut BTreeSet<ObjectId>) -> Vec<ObjectId> {
        let mut out: Vec<ObjectId> = self.commits.iter().copied().filter(|commit| known.insert(*commit)).collect();
        let stashes = self.stashes.iter().copied().filter(|commit| known.insert(*commit));
        out.extend(stashes.filter(|commit| repo.git().find_commit(*commit).is_ok()));
        out
    }

    fn add(&mut self, repo: &Repo, prefix: &str, view: &View) -> Result<()> {
        for (name, kind, hex) in [
            ("worktree", EntryKind::Tree, view.worktree.clone()),
            ("index", EntryKind::Tree, Some(view.index_tree.clone())),
            ("index-raw", EntryKind::Blob, view.index_blob.clone()),
            ("index-flags", EntryKind::Blob, flags_blob(view)),
            ("ignored", EntryKind::Blob, view.ignored.clone().filter(|hex| !hex.is_empty())),
            ("in-progress", EntryKind::Tree, view.in_progress.clone().filter(|hex| !hex.is_empty())),
            ("stash-log", EntryKind::Blob, view.stash_log.clone().filter(|hex| !hex.is_empty())),
        ] {
            if let Some(hex) = hex {
                self.objects.push((format!("{prefix}-{name}"), kind, parse_id(&hex)?));
            }
        }
        if let Some(progress) = view.progress(repo)?.filter(|p| !p.is_empty()) {
            let named = repo.named_in_progress(&progress)?;
            self.commits.extend(named.commits);
            let trees = named.trees.into_iter().enumerate();
            self.objects.extend(trees.map(|(i, id)| (format!("{prefix}-merged-{i}"), EntryKind::Tree, id)));
        }
        if let Some(stashes) = view.stashes(repo)? {
            self.stashes.extend(stashes.entries().into_iter().map(|entry| entry.commit));
        }
        Ok(())
    }
}

fn flags_blob(view: &View) -> Option<String> {
    view.index_flags.clone().filter(|hex| !hex.is_empty())
}

fn write_keep_commit(repo: &Repo, tree: ObjectId, parents: &[ObjectId], previous: Option<ObjectId>) -> Result<()> {
    let now = veyra_core::time::now_seconds();
    let signature = gix::actor::Signature {
        name: "Veyra".into(),
        email: "veyra@localhost".into(),
        time: gix::date::Time { seconds: now, offset: 0 },
    };
    let commit = gix::objs::Commit {
        message: "veyra: keep\n\nKeeps Veyra's operation log and checkpoints safe from `git gc`.\nManaged by Veyra; see docs/DESIGN.md §4.5. Hide with `git log --exclude='refs/veyra/*' --all`.\n".into(),
        tree,
        author: signature.clone(),
        committer: signature,
        encoding: None,
        parents: parents.iter().copied().collect(),
        extra_headers: Default::default(),
    };
    let id = repo.git().write_object(&commit)?.detach();
    repo.set_ref(&repo.keep_ref(), id, Some(previous), "veyra: keep")?;
    Ok(())
}

/// Commits that moved away from a ref (or lost their ref) without remaining reachable from the new value.
fn orphaned_commits(repo: &Repo, before: &View, after: &View) -> Vec<ObjectId> {
    let mut out = Vec::new();
    let mut consider = |old: Option<&String>, new: Option<&String>| {
        let Some(old) = old.and_then(|h| parse_id(h).ok()) else { return };
        let Ok(old) = repo.peel_to_commit(old) else { return };
        let new = new.and_then(|h| parse_id(h).ok()).and_then(|n| repo.peel_to_commit(n).ok());
        match new {
            Some(n) if n == old => {}
            Some(n) if repo.is_ancestor(old, n).unwrap_or(false) => {}
            _ => out.push(old),
        }
    };
    for (name, old) in &before.refs {
        consider(Some(old), after.refs.get(name));
    }
    if let (Some(old), new) = (before.head_commit(), after.head_commit()) {
        let old = old.to_string();
        let new = new.map(|n| n.to_string());
        consider(Some(&old), new.as_ref());
    }
    out
}

fn describe_external(repo: &Repo, before: &View, after: &View) -> String {
    let mut parts = Vec::new();
    if before.head != after.head {
        parts.push(format!("HEAD {} → {}", before.head_label(), after.head_label()));
    }
    let changed: Vec<&String> = before
        .refs
        .keys()
        .chain(after.refs.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|k| before.refs.get(*k) != after.refs.get(*k))
        .collect();
    if !changed.is_empty() {
        let names: Vec<&str> = changed.iter().take(3).map(|k| veyra_core::refs::shorten(k)).collect();
        let more = if changed.len() > 3 { format!(" +{}", changed.len() - 3) } else { String::new() };
        parts.push(format!("refs changed: {}{more}", names.join(", ")));
    }
    if changed.is_empty() && !before.same_symbolic_refs(after) {
        parts.push("symbolic refs changed".into());
    }
    if !before.same_stashes(after) && before.refs.get(STASH_REF) == after.refs.get(STASH_REF) {
        parts.push("stash entries changed".into());
    }
    if before.index_tree != after.index_tree {
        parts.push("index changed".into());
    }
    if !before.same_progress(after, repo) {
        parts.push("what is in progress changed".into());
    }
    if parts.is_empty() {
        "repository changed outside Veyra".into()
    } else {
        format!("outside Veyra: {}", parts.join("; "))
    }
}

/// A random-enough, 16-hex-digit operation id.
pub fn new_op_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    format!("{:016x}", hasher.finish())
}

/// Until this is dropped, the repository saves files that get overwritten and that the checkpoint lacks.
struct Saving<'r>(&'r Repo);

impl Drop for Saving<'_> {
    fn drop(&mut self) {
        self.0.finish_saving();
    }
}

/// An operation in progress. Dropping it without [`Transaction::commit`] records nothing.
pub struct Transaction<'l, 'r> {
    log: &'l OpLog<'r>,
    _saving: Saving<'r>,
    _lock: Lock,
    kind: String,
    command: String,
    pub before: Captured,
    touches_worktree: bool,
    target: Option<String>,
    linked: Vec<LinkedChange>,
}

impl Transaction<'_, '_> {
    /// Mark this transaction as undoing/redoing `op_id`.
    pub fn set_target(&mut self, op_id: &str) {
        self.target = Some(op_id.to_owned());
    }

    /// What the command does to linked worktrees.
    pub(crate) fn set_linked(&mut self, changes: Vec<LinkedChange>) {
        self.linked = changes;
    }

    pub(crate) fn repo(&self) -> &Repo {
        self.log.repo
    }

    /// Did the command write to the worktree so far?
    pub fn has_written_files(&self) -> bool {
        self.log.repo.has_written_files()
    }

    /// Declare that the command changed worktree files after all.
    pub fn touched_worktree(&mut self) {
        self.touches_worktree = true;
    }

    /// Capture the `after` view and append the operation.
    /// Record an operation that changed nothing (a checkpoint): `after` is `before`, so changes
    /// another program makes while it runs are recorded separately, not absorbed into it.
    pub fn commit_unchanged(self, summary: &str) -> Result<Operation> {
        let after = self.before.view.clone();
        self.record(summary, after)
    }

    pub fn commit(mut self, summary: &str) -> Result<Operation> {
        let repo = self.log.repo;
        let overwritten = repo.finish_saving();
        let after = if self.touches_worktree || !overwritten.paths.is_empty() {
            let options = &self.log.settings.snapshot;
            let mut after = view::capture(repo, Some(options))?;
            complete(repo, options, &overwritten, &mut self.before, &mut after)?;
            after.view
        } else {
            let mut v = view::capture(repo, None)?.view;
            v.worktree = self.before.view.worktree.clone();
            v.skipped = self.before.view.skipped.clone();
            v.excluded = self.before.view.excluded.clone();
            v.ignored = self.before.view.ignored.clone();
            v
        };
        self.record(summary, after)
    }

    fn record(self, summary: &str, after: View) -> Result<Operation> {
        let op = Operation {
            id: new_op_id(),
            time: veyra_core::time::now_seconds(),
            command: self.command.clone(),
            kind: self.kind.clone(),
            summary: summary.to_owned(),
            before: self.before.view.clone(),
            after,
            target: self.target.clone(),
            worktree_changes: self.before.worktree_changes,
            linked: self.linked.clone(),
            branch_settings: self.log.repo.take_branch_settings(),
        };
        self.log
            .append(&op)
            .map_err(|e| anyhow!("the command succeeded, but recording it in the operation log failed: {e}"))?;
        Ok(op)
    }
}
