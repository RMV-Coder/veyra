//! Linked worktrees in the operation log: adding, removing and pruning them can be undone.
//!
//! A linked worktree has a HEAD, an index and files of its own, and a journal for them. The commands that add or remove
//! it are recorded where they ran, though, with all of that: after `worktree remove`, its own journal is gone.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use veyra_core::worktree::SnapshotOptions;
use veyra_core::worktrees::{LinkedPlace, NewWorktreeHead};
use veyra_core::{BString, ByteSlice, Repo, refs};

use crate::apply::attributes_then;
use crate::log::{OpLog, Operation};
use crate::view::{self, HeadView, View, parse_id};

/// A linked worktree at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedWorktree {
    pub path: String,
    /// Its name in `.git/worktrees`.
    pub id: String,
    /// The tree with all that was in `.git/worktrees/<id>`.
    pub notes: String,
    /// The commit that was checked out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// What was in its directory, if that was there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<LinkedDirectory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedDirectory {
    /// What the file `.git` said.
    pub git_file: String,
    /// The state there, but without the refs, which all worktrees share. The snapshot has the ignored files, too, and
    /// `lost` has what couldn't be saved (directories with a slash).
    pub view: View,
}

/// What a command did to a linked worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedChange {
    /// Absent if it was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<LinkedWorktree>,
    /// Absent if it was removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<LinkedWorktree>,
}

impl LinkedWorktree {
    /// Save the worktree at `place`. The second value says whether anything there isn't committed (or ignored).
    fn save(repo: &Repo, place: &LinkedPlace, options: &SnapshotOptions) -> Result<(LinkedWorktree, bool)> {
        let path = place.path.to_str().with_context(|| format!("{} isn't valid Unicode", place.path.display()))?;
        let (mut directory, mut is_dirty) = (None, false);
        let git_file = place.path.join(".git");
        let commit = if git_file.is_file() {
            let linked = Repo::open(&place.path)?;
            let captured = view::capture(&linked, Some(options))?;
            let mut files = captured.worktree_flat.map(|f| (*f).clone()).unwrap_or_default();
            let more = linked.files_not_in(&files, &captured.unsaved, options)?;
            files.retain(|file, _| {
                let file = veyra_core::gix::path::from_bstr(file.as_bstr());
                file.is_ok_and(|file| place.path.join(file).symlink_metadata().is_ok())
            });
            files.retain(|file, _| more.lost.binary_search(file).is_err());
            files.extend(linked.entries_on_disk(more.files.iter(), true)?);
            let mut view = captured.view;
            let commit = view.head_commit();
            let committed = commit.map(|id| linked.commit_tree_id(id)).transpose()?.map(|id| id.to_string());
            is_dirty = captured.worktree_changes > 0
                || !captured.unsaved.is_empty()
                || committed.is_none_or(|tree| tree != view.index_tree);
            view.worktree = Some(linked.write_flat(&files)?.to_string());
            view.refs.clear();
            view.ignored = None;
            view.skipped.clear();
            view.excluded.clear();
            view.lost = more.lost.iter().map(|p| p.to_string()).collect();
            directory = Some(LinkedDirectory { git_file: std::fs::read_to_string(&git_file)?, view });
            commit
        } else {
            match head_in(&std::fs::read(place.git_dir.join("HEAD"))?) {
                Some(HeadView::Symbolic(name)) => repo.ref_target(&name)?,
                Some(HeadView::Detached(hex)) => Some(parse_id(&hex)?),
                None => None,
            }
        };
        let notes = repo.write_flat(&repo.save_worktree_notes(&place.git_dir)?)?.to_string();
        let commit = commit.map(|id| id.to_string());
        Ok((LinkedWorktree { path: path.to_owned(), id: place.id.clone(), notes, commit, directory }, is_dirty))
    }

    fn head(&self, repo: &Repo) -> Result<Option<HeadView>> {
        if let Some(directory) = &self.directory {
            return Ok(Some(directory.view.head.clone()));
        }
        let notes = repo.flat_from_tree(parse_id(&self.notes)?)?;
        let Some(head) = notes.get(&BString::from("HEAD")) else { return Ok(None) };
        Ok(head_in(&repo.read_blob(head.id)?))
    }

    /// Is the worktree still, or again, as it was at the moment `then`? Notes such as its reflog don't count.
    fn is_like(&self, then: &LinkedWorktree, repo: &Repo) -> bool {
        self.path == then.path
            && self.commit == then.commit
            && match (&self.directory, &then.directory) {
                (Some(now), Some(then)) => {
                    now.view.lost.is_empty()
                        && now.view.worktree == then.view.worktree
                        && now.view.same_repository_state(&then.view, repo)
                }
                (None, None) => true,
                _ => false,
            }
    }

    /// Make it again. There must be nothing in its place, see [`Steps::plan`].
    fn restore(&self, repo: &Repo) -> Result<()> {
        let notes = repo.flat_from_tree(parse_id(&self.notes)?)?;
        let path = Path::new(&self.path);
        let Some(LinkedDirectory { git_file, view }) = &self.directory else {
            return repo.worktree_add_again(path, &self.id, &notes, None);
        };
        let files = match view.worktree_id() {
            Some(tree) => repo.flat_from_tree(tree)?,
            None => Default::default(),
        };
        let attributes = attributes_then(repo, &files, &repo.flat_from_tree(view.index_tree_id()?)?, &files)?;
        repo.worktree_add_again(path, &self.id, &notes, Some((git_file, &files, &attributes)))
    }
}

/// What the file `HEAD` says.
fn head_in(content: &[u8]) -> Option<HeadView> {
    let text = content.to_str().ok()?.trim();
    match text.strip_prefix("ref:") {
        Some(name) => Some(HeadView::Symbolic(name.trim().to_owned())),
        None => parse_id(text).ok().map(|id| HeadView::Detached(id.to_string())),
    }
}

/// What `undo` or `redo` has to do to linked worktrees.
#[derive(Default)]
pub(crate) struct Steps<'o> {
    remove: Vec<&'o LinkedWorktree>,
    add: Vec<&'o LinkedWorktree>,
}

impl<'o> Steps<'o> {
    /// Find out how to get from the first to the second of each of the `changes`. `ref_then` is what a branch will
    /// point to. Fails if something is in the way: not even `--force` overwrites that.
    pub(crate) fn plan(
        repo: &Repo,
        options: &SnapshotOptions,
        changes: impl Iterator<Item = (Option<&'o LinkedWorktree>, Option<&'o LinkedWorktree>)>,
        ref_then: impl Fn(&str) -> Option<String>,
        force: bool,
    ) -> Result<Steps<'o>> {
        let mut steps = Steps::default();
        for (from, to) in changes {
            if let Some(from) = from {
                let git_dir = repo.worktree_notes_dir(&from.id);
                if git_dir.exists() {
                    let there = repo.worktree_list()?.into_iter().find(|w| w.id.as_deref() == Some(from.id.as_str()));
                    let path = there.as_ref().map_or_else(|| PathBuf::from(&from.path), |w| w.path.clone());
                    let place = LinkedPlace { path, id: from.id.clone(), git_dir };
                    let (now, _) = LinkedWorktree::save(repo, &place, options)?;
                    if there.is_some_and(|w| w.locked) || !now.is_like(from, repo) {
                        bail!(
                            "the worktree {} isn't as it was then, so nothing was changed\n  hint: `veyra worktree remove \
                             {}` removes it (with --force, also what isn't committed there), and can be undone",
                            from.path,
                            from.path
                        );
                    }
                    steps.remove.push(from);
                }
            }
            if let Some(to) = to {
                let refuse = |why: String| -> Result<()> {
                    bail!("can't bring back the worktree {}: {why}\n  nothing was changed", to.path)
                };
                let path = Path::new(&to.path);
                let is_free = match std::fs::read_dir(path) {
                    Ok(mut entries) => entries.next().is_none(),
                    Err(_) => path.symlink_metadata().is_err(),
                };
                if to.directory.is_some() && !is_free {
                    refuse("there is something at that place, and it isn't empty".into())?;
                }
                if repo.worktree_notes_dir(&to.id).exists() {
                    refuse(format!("there is another worktree with the name '{}'", to.id))?;
                }
                if let Some(HeadView::Symbolic(name)) = to.head(repo)? {
                    let short = refs::shorten(&name);
                    if let Some(other) = repo.worktree_list()?.into_iter().find(|w| w.branch.as_deref() == Some(short))
                    {
                        refuse(format!("its branch {short} is checked out at {}", other.path.display()))?;
                    }
                    let now = ref_then(&name);
                    if now.is_none() && to.commit.is_some() {
                        refuse(format!("its branch is {short} (now deleted)"))?;
                    }
                    if now != to.commit && !force {
                        let now = now.map_or_else(|| "deleted".to_owned(), |hex| hex[..7].to_owned());
                        refuse(format!(
                            "its branch {short} has moved (now {now}), so its files would look changed. --force ignores that"
                        ))?;
                    }
                }
                steps.add.push(to);
            }
        }
        Ok(steps)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remove.is_empty() && self.add.is_empty()
    }

    /// The paths of the worktrees that are removed and of those that are added.
    pub(crate) fn describe(&self) -> Vec<String> {
        let removed = self.remove.iter().map(|w| format!("{} removed", w.path));
        removed.chain(self.add.iter().map(|w| format!("{} is back", w.path))).collect()
    }

    /// What was in the worktrees that are added again, but wasn't saved.
    pub(crate) fn not_restored(&self) -> Vec<String> {
        let lost = |w: &&LinkedWorktree| -> Vec<String> {
            let lost = w.directory.iter().flat_map(|d| &d.view.lost);
            lost.map(|file| Path::new(&w.path).join(file).display().to_string()).collect()
        };
        self.add.iter().flat_map(lost).collect()
    }

    pub(crate) fn perform(&self, repo: &Repo) -> Result<()> {
        for worktree in &self.remove {
            if worktree.directory.is_some() {
                repo.worktree_remove(Path::new(&worktree.path), true)?;
            } else {
                let git_dir = repo.worktree_notes_dir(&worktree.id);
                repo.worktree_prune(&[LinkedPlace { path: PathBuf::new(), id: worktree.id.clone(), git_dir }])?;
            }
        }
        for (i, worktree) in self.add.iter().enumerate() {
            if let Err(err) = worktree.restore(repo) {
                // All or nothing.
                for done in &self.add[..i] {
                    let _ = std::fs::remove_dir_all(repo.worktree_notes_dir(&done.id));
                    if done.directory.is_some() {
                        let _ = std::fs::remove_dir_all(&done.path);
                    }
                }
                return Err(err.context(format!("could not bring back the worktree {}", worktree.path)));
            }
        }
        Ok(())
    }
}

impl OpLog<'_> {
    /// Add a linked worktree. Returns where it is.
    pub fn add_worktree(&self, dest: &Path, head: NewWorktreeHead, summary: &str, command: &str) -> Result<PathBuf> {
        let mut tx = self.begin("worktree", command, false)?;
        let path = self.repo.worktree_add(dest, head)?;
        // (It is there now. If it can't be recorded, `undo` only knows about the branch.)
        let saved = self
            .repo
            .linked_worktree(&path)
            .and_then(|place| LinkedWorktree::save(self.repo, &place, &self.settings.snapshot));
        if let Ok((after, _)) = saved {
            tx.set_linked(vec![LinkedChange { before: None, after: Some(after) }]);
        }
        tx.commit(summary)?;
        Ok(path)
    }

    /// Remove the linked worktree `target`. Before anything is deleted, `warn` is told what `undo` won't be able to
    /// restore: files and directories, or everything if there is a reason.
    pub fn remove_worktree(
        &self,
        target: &Path,
        force: bool,
        command: &str,
        warn: impl Fn(&[BString], Option<anyhow::Error>),
    ) -> Result<Operation> {
        let mut tx = self.begin("worktree", command, false)?;
        let mut damage = None;
        match self.repo.linked_worktree(target) {
            // (Then the removal fails.)
            Ok(place) if place.git_dir.join("locked").exists() => {}
            Ok(place) => match LinkedWorktree::save(self.repo, &place, &self.settings.snapshot) {
                Ok((before, is_dirty)) => {
                    let lost: Vec<BString> =
                        before.directory.iter().flat_map(|d| &d.view.lost).map(|p| p.as_str().into()).collect();
                    // (Without --force, a worktree with changes isn't removed.)
                    if !lost.is_empty() && (force || !is_dirty) {
                        warn(&lost, None);
                    }
                    tx.set_linked(vec![LinkedChange { before: Some(before), after: None }]);
                }
                Err(err) if force => warn(&[], Some(err)),
                Err(err) => {
                    return Err(err.context(
                        "the worktree can't be saved, so `veyra undo` couldn't bring it back; --force removes it anyway",
                    ));
                }
            },
            Err(err) => damage = Some(err),
        }
        self.repo.worktree_remove(target, force)?;
        if damage.is_some() {
            warn(&[], damage);
        }
        tx.commit(&format!("remove worktree {}", target.display()))
    }

    /// Forget the linked worktrees whose directories are gone. Returns their names.
    pub fn prune_worktrees(&self, command: &str) -> Result<Vec<String>> {
        let places = self.repo.prunable_worktrees()?;
        if places.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.begin("worktree", command, false)?;
        let mut changes = Vec::new();
        for place in &places {
            // One that is damaged can't come back, but that is no reason to keep it.
            if let Ok((before, _)) = LinkedWorktree::save(self.repo, place, &self.settings.snapshot) {
                changes.push(LinkedChange { before: Some(before), after: None });
            }
        }
        tx.set_linked(changes);
        self.repo.worktree_prune(&places)?;
        let names: Vec<String> = places.into_iter().map(|p| p.id).collect();
        tx.commit(&format!("prune worktrees: {}", names.join(", ")))?;
        Ok(names)
    }
}
