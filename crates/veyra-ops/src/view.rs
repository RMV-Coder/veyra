//! Views: complete descriptions of repository state at one moment.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use veyra_core::conflicts::{IndexConflicts, IndexContent};
use veyra_core::gix::bstr::ByteSlice;
use veyra_core::marks::{IndexMarks, MarkedChanges};
use veyra_core::pick::PickKind;
use veyra_core::progress;
use veyra_core::stash::StashLog;
use veyra_core::worktree::SnapshotOptions;
use veyra_core::{BString, FlatTree, HeadState, ObjectId, Repo};

/// Where HEAD pointed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeadView {
    /// Symbolic ref to a (possibly unborn) branch, e.g. `refs/heads/main`.
    Symbolic(String),
    /// Detached at a commit (hex id).
    Detached(String),
}

/// A complete, restorable description of repository state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub head: HeadView,
    /// Every ref except `refs/veyra/*`, as hex ids.
    pub refs: BTreeMap<String, String>,
    /// The refs that stand for another one, such as `refs/remotes/origin/HEAD`, with its name. Absent from records made
    /// before Veyra 1.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbolic_refs: Option<BTreeMap<String, String>>,
    /// Id of a blob with the stash entries, as [`StashLog::to_bytes`] writes them. Empty if there are none, and absent
    /// from records made before Veyra 1.3.38: these only have the newest one, as `refs/stash`. Earlier versions still
    /// read that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stash_log: Option<String>,
    /// Stage-0 index entries written as a tree.
    pub index_tree: String,
    /// Raw `.git/index` bytes, stored only when the index has conflict stages (which a tree can't hold). They also
    /// change when Git only refreshes the index, so compare views with [`View::same_repository_state`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_blob: Option<String>,
    /// Id of a blob with the marks of index entries: assume-unchanged, skip-worktree and intent to add
    /// (see [`IndexMarks::encode`]). Empty if there are none, and absent from records made before
    /// Veyra 1.3.25, which also have the content from the index for files whose changes such a mark
    /// hides from the status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_flags: Option<String>,
    /// Commit being merged (`MERGE_HEAD`), if a merge was in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_head: Option<String>,
    /// The cherry-pick or revert in progress (`cherry-pick <hex id>`). Empty if there is none, and absent
    /// from records made before Veyra 1.3.28.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick_head: Option<String>,
    /// The prepared commit message (`MERGE_MSG`) of what stopped: a merge, cherry-pick, revert or rebase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_message: Option<String>,
    /// All files that say what is in progress, as a tree (see [`veyra_core::progress`]). Empty if there are none, and
    /// absent from records made before Veyra 1.3.37, which only have the three fields above. Earlier versions still
    /// read those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress: Option<String>,
    /// Snapshot of tracked + untracked, non-ignored files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Files that were too large to snapshot. (For these and for the excluded ones, the snapshot has what was staged,
    /// if anything.)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// Changed files that the snapshot lacks because of `veyra.checkpointExclude`. Absent from records made before
    /// Veyra 1.3.35, like the next one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
    /// Id of a blob with the files and directories (with a slash) that were there, but that the snapshot lacks because
    /// they are ignored, or repositories of their own. Each ends with a NUL. Empty if there are none, and absent from
    /// records made before Veyra 1.3.37.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<String>,
    /// Files that the operation overwrote or deleted without saving them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost: Vec<String>,
}

impl View {
    /// Do two views describe the same refs, HEAD, index and merge state (ignoring the worktree)?
    /// What Git only remembers for speed doesn't count: every `git status` may write that to the index.
    /// Neither do the marks of index entries, unless files are in conflict: a change of just those is no
    /// operation of its own.
    pub fn same_repository_state(&self, other: &View, repo: &Repo) -> bool {
        self.same_except_marks(other, repo) && (self.index_blob == other.index_blob || self.same_marks(other))
    }

    /// [`Self::same_repository_state`] with any marks.
    pub(crate) fn same_except_marks(&self, other: &View, repo: &Repo) -> bool {
        self.head == other.head
            && self.refs == other.refs
            && self.same_symbolic_refs(other)
            && self.same_stashes(other)
            && self.index_tree == other.index_tree
            && self.merge_head == other.merge_head
            && (self.pick_head == other.pick_head || self.pick_head.is_none() || other.pick_head.is_none())
            && self.same_progress(other, repo)
            && self.same_conflicts(other, repo)
    }

    /// Do the same refs stand for others, as far as was recorded?
    pub(crate) fn same_symbolic_refs(&self, other: &View) -> bool {
        self.symbolic_refs == other.symbolic_refs || self.symbolic_refs.is_none() || other.symbolic_refs.is_none()
    }

    /// Are the stash entries the same, as far as was recorded?
    pub(crate) fn same_stashes(&self, other: &View) -> bool {
        self.stash_log == other.stash_log || self.stash_log.is_none() || other.stash_log.is_none()
    }

    /// The stash entries, if they were recorded.
    pub fn stashes(&self, repo: &Repo) -> Result<Option<StashLog>> {
        match self.stash_log.as_deref() {
            None => Ok(None),
            Some("") => Ok(Some(StashLog::default())),
            Some(hex) => Ok(Some(StashLog::parse(&repo.read_blob(parse_id(hex)?)?))),
        }
    }

    /// Is the same in progress, as far as was recorded? Mere notes, such as the prepared message, don't count.
    pub(crate) fn same_progress(&self, other: &View, repo: &Repo) -> bool {
        let essential = |view: &View| Ok::<_, anyhow::Error>(view.progress(repo)?.map(|p| progress::essential(&p)));
        self.in_progress == other.in_progress
            || match (essential(self), essential(other)) {
                (Ok(Some(a)), Ok(Some(b))) => a == b,
                (Ok(_), Ok(_)) => true,
                _ => false,
            }
    }

    /// Is the message that is prepared for the next commit the same, as far as was recorded?
    pub(crate) fn same_messages(&self, other: &View, repo: &Repo) -> bool {
        let messages = |view: &View| view.progress(repo).ok().flatten().map(|files| progress::messages(&files));
        self.in_progress == other.in_progress
            || match (messages(self), messages(other)) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }

    /// The files that say what is in progress, if they were recorded.
    pub fn progress(&self, repo: &Repo) -> Result<Option<FlatTree>> {
        match self.in_progress.as_deref() {
            None => Ok(None),
            Some("") => Ok(Some(FlatTree::new())),
            Some(hex) => Ok(Some(repo.flat_from_tree(parse_id(hex)?)?)),
        }
    }

    /// Do the entries of the index have the same marks, as far as was recorded?
    pub(crate) fn same_marks(&self, other: &View) -> bool {
        self.index_flags == other.index_flags || self.index_flags.is_none() || other.index_flags.is_none()
    }

    /// Are the same files in conflict? If in doubt, such as when a saved index can't be read, they are not.
    fn same_conflicts(&self, other: &View, repo: &Repo) -> bool {
        let (Some(a), Some(b)) = (&self.index_blob, &other.index_blob) else {
            return self.index_blob == other.index_blob;
        };
        let read = |hex: &str| repo.read_blob(parse_id(hex)?);
        a == b || (|| repo.same_saved_conflicts(&read(a)?, &read(b)?))().unwrap_or(false)
    }

    /// Is the same merge, cherry-pick or revert in progress, with the same message, as far as was recorded?
    pub(crate) fn same_stopped_state(&self, other: &View) -> bool {
        let recorded = self.pick_head.is_some() && other.pick_head.is_some();
        self.merge_head == other.merge_head
            && (!recorded || (self.pick_head == other.pick_head && self.merge_message == other.merge_message))
    }

    /// The cherry-pick or revert in progress.
    pub(crate) fn pick(&self) -> Result<Option<(PickKind, ObjectId)>> {
        let Some((name, hex)) = self.pick_head.as_deref().and_then(|p| p.split_once(' ')) else { return Ok(None) };
        let kind = [PickKind::CherryPick, PickKind::Revert].into_iter().find(|k| k.name() == name);
        Ok(Some((kind.with_context(|| format!("unknown operation '{name}' in the operation log"))?, parse_id(hex)?)))
    }

    /// The entries of the index and the files in conflict.
    pub(crate) fn index_content(&self, repo: &Repo) -> Result<IndexContent> {
        let conflicts = match &self.index_blob {
            Some(hex) => repo.conflicts_in_saved_index(&repo.read_blob(parse_id(hex)?)?)?,
            None => IndexConflicts::default(),
        };
        Ok(IndexContent { entries: repo.flat_from_tree(self.index_tree_id()?)?, conflicts })
    }

    /// What is different in the index of `later`, see [`IndexContent::changes_to`].
    pub fn index_changes(&self, later: &View, repo: &Repo) -> Result<BTreeMap<BString, char>> {
        if self.index_tree == later.index_tree && self.index_blob == later.index_blob {
            return Ok(BTreeMap::new());
        }
        Ok(self.index_content(repo)?.changes_to(&later.index_content(repo)?))
    }

    /// The commit HEAD resolves to in this view.
    pub fn head_commit(&self) -> Option<ObjectId> {
        match &self.head {
            HeadView::Detached(hex) => parse_id(hex).ok(),
            HeadView::Symbolic(name) => self.refs.get(name).and_then(|hex| parse_id(hex).ok()),
        }
    }

    /// The marks of index entries, if they were recorded.
    pub fn index_marks(&self, repo: &Repo) -> Result<Option<IndexMarks>> {
        match self.index_flags.as_deref() {
            None => Ok(None),
            Some("") => Ok(Some(IndexMarks::default())),
            Some(hex) => Ok(Some(IndexMarks::decode(&repo.read_blob(parse_id(hex)?)?)?)),
        }
    }

    /// The files whose content at that time isn't in the snapshot.
    pub(crate) fn not_in_snapshot(&self) -> BTreeSet<BString> {
        self.skipped.iter().chain(&self.excluded).chain(&self.lost).map(|p| p.as_str().into()).collect()
    }

    /// The files and directories that the snapshot lacks because they are ignored, if that is known.
    pub(crate) fn ignored_names(&self, repo: &Repo) -> Result<Option<Vec<BString>>> {
        match self.ignored.as_deref() {
            None => Ok(None),
            Some("") => Ok(Some(Vec::new())),
            Some(hex) => Ok(Some(decode_names(&repo.read_blob(parse_id(hex)?)?))),
        }
    }

    /// Forget the snapshot of the worktree.
    pub(crate) fn without_worktree(mut self) -> View {
        self.worktree = None;
        self.ignored = None;
        self.skipped.clear();
        self.excluded.clear();
        self.lost.clear();
        self
    }

    pub fn worktree_id(&self) -> Option<ObjectId> {
        self.worktree.as_deref().and_then(|h| parse_id(h).ok())
    }

    pub fn index_tree_id(&self) -> Result<ObjectId> {
        parse_id(&self.index_tree)
    }

    /// A short description of where HEAD is.
    pub fn head_label(&self) -> String {
        match &self.head {
            HeadView::Symbolic(name) => veyra_core::refs::shorten(name).to_owned(),
            HeadView::Detached(hex) => format!("detached at {}", &hex[..hex.len().min(7)]),
        }
    }
}

pub fn parse_id(hex: &str) -> Result<ObjectId> {
    ObjectId::from_hex(hex.as_bytes()).with_context(|| format!("invalid object id '{hex}' in the operation log"))
}

/// What capturing a view produced, beyond the view itself.
pub struct Captured {
    pub view: View,
    /// The worktree as a flat tree, when a snapshot was taken.
    pub worktree_flat: Option<Arc<FlatTree>>,
    /// The files that differ from what it says: those that are too large or excluded.
    pub unsaved: BTreeSet<BString>,
    /// The files in it whose changes the status doesn't show.
    pub marked: MarkedChanges,
    /// Paths that differ between the index and the worktree.
    pub worktree_changes: usize,
}

fn encode_names(names: &[BString]) -> Vec<u8> {
    names.iter().flat_map(|name| name.iter().copied().chain([0])).collect()
}

fn decode_names(bytes: &[u8]) -> Vec<BString> {
    bytes.split(|b| *b == 0).filter(|name| !name.is_empty()).map(BString::from).collect()
}

/// Capture the repository's current state. With `snapshot`, the worktree is snapshotted too.
pub fn capture(repo: &Repo, snapshot: Option<&SnapshotOptions>) -> Result<Captured> {
    let head = match repo.head_state()? {
        HeadState::Branch { name, .. } => HeadView::Symbolic(name.to_str_lossy().into_owned()),
        HeadState::Detached(id) => HeadView::Detached(id.to_string()),
    };
    let refs = repo.read_refs()?;
    // (No command is to fail because the list can't be read.)
    let stash_log = match repo.stash_log().ok() {
        Some(log) if log.is_empty() => Some(String::new()),
        Some(log) => Some(repo.write_blob(&log.to_bytes())?.to_string()),
        None => None,
    };
    let index = repo.load_index()?;
    let has_conflicts = index.entries().iter().any(|e| e.stage_raw() != 0);
    let index_tree = repo.write_flat(&veyra_core::flat::flat_from_index_state(&index))?.to_string();
    let index_blob =
        if has_conflicts { Some(repo.write_blob(&repo.index_to_save(&index)?)?.to_string()) } else { None };
    let marks = repo.marks_of(&index)?;
    let index_flags = if marks.is_empty() { String::new() } else { repo.write_blob(&marks.encode())?.to_string() };
    let merge_head = repo.merge_head()?.map(|id| id.to_string());
    let pick_head =
        repo.pick_in_progress().ok().map(|p| p.map(|(kind, id)| format!("{} {id}", kind.name())).unwrap_or_default());
    let merge_message = repo.merge_message();
    let progress = repo.progress()?;
    let in_progress = if progress.is_empty() { String::new() } else { repo.write_flat(&progress)?.to_string() };

    let names = |paths: &[BString]| paths.iter().map(|p| p.to_str_lossy().into_owned()).collect();
    let (worktree, ignored, worktree_flat, skipped, excluded, changes, marked) = match snapshot {
        Some(opts) if repo.git().workdir().is_some() => {
            let snap = repo.snapshot(opts)?;
            let ignored = encode_names(&snap.ignored);
            (
                Some(snap.tree.to_string()),
                Some(if ignored.is_empty() { String::new() } else { repo.write_blob(&ignored)?.to_string() }),
                Some(Arc::new(snap.flat)),
                snap.skipped,
                snap.excluded,
                snap.changed_vs_index,
                snap.marked,
            )
        }
        _ => (None, None, None, Vec::new(), Vec::new(), 0, MarkedChanges::new()),
    };
    Ok(Captured {
        view: View {
            head,
            refs: refs.plain.into_iter().map(|(name, id)| (name, id.to_string())).collect(),
            symbolic_refs: Some(refs.symbolic),
            stash_log,
            index_tree,
            index_blob,
            index_flags: Some(index_flags),
            merge_head,
            pick_head,
            merge_message,
            in_progress: Some(in_progress),
            worktree,
            skipped: names(&skipped),
            excluded: names(&excluded),
            ignored,
            lost: Vec::new(),
        },
        worktree_flat,
        unsaved: skipped.into_iter().chain(excluded).collect(),
        marked,
        worktree_changes: changes,
    })
}
