//! Merging: fast-forward, clean three-way merges, and conflicted merges left for resolution.

use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};

use crate::Repo;
use crate::commit::CommitRequest;
use crate::flat::{FlatEntry, FlatTree};
use crate::log::{LogQuery, Revisions};
pub use crate::merge_names::MergeHead;
use crate::pick::remove_if_exists;
use crate::semantic::StructuralPass;
use crate::worktree::AttributeSource;

/// The merge strategy (`-s`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Strategy {
    /// The normal three-way merge (Git's `ort` / `recursive`).
    #[default]
    ThreeWay,
    /// Record the merge but keep our tree exactly (`-s ours`).
    Ours,
    /// Merge their tree into a subdirectory of ours (`-s subtree`, `-X subtree=<dir>`); the
    /// directory is found automatically when `None`.
    Subtree(Option<String>),
}

/// Which side wins conflicting hunks (`-X ours` / `-X theirs`); non-conflicting changes from
/// both sides are still merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Favor {
    Ours,
    Theirs,
}

/// If the other side has all commits of this one, is the branch just moved on to it?
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FastForward {
    /// Yes (`--ff`).
    #[default]
    Allow,
    /// No, there is always a merge commit (`--no-ff`).
    Never,
    /// Yes, and there is no other merge than that (`--ff-only`).
    Only,
}

/// How to merge.
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// `None` is what `merge.ff` says.
    pub ff: Option<FastForward>,
    /// Of the merge commit. `None` names what is merged.
    pub message: Option<String>,
    pub strategy: Strategy,
    pub favor: Option<Favor>,
    /// Only change index and files, and prepare a message, for a commit that isn't a merge.
    pub squash: bool,
    /// Put uncommitted changes aside, and bring them back afterwards. `None` is what `merge.autoStash` says.
    pub autostash: Option<bool>,
}

/// What a merge did.
#[derive(Debug, Clone)]
pub enum MergeOutcome {
    AlreadyUpToDate,
    FastForward {
        from: Option<ObjectId>,
        to: ObjectId,
    },
    Merged {
        commit: ObjectId,
    },
    /// With `squash`: everything is staged, for the next commit.
    Squashed,
    /// The merge stopped with conflicts written to the worktree and index.
    Conflicts {
        paths: Vec<BString>,
    },
}

/// A merge that is no fast-forward.
struct Merging<'a> {
    ours: ObjectId,
    heads: Vec<&'a MergeHead>,
    /// Of the merge commit, or for the one after `--squash`.
    message: String,
    squash: bool,
    no_ff: bool,
}

/// Paths of files describing an in-progress merge.
fn merge_files(repo: &Repo) -> [std::path::PathBuf; 3] {
    let dir = repo.git_dir();
    [dir.join("MERGE_HEAD"), dir.join("MERGE_MSG"), dir.join("MERGE_MODE")]
}

/// The commented list of conflicted paths that ends `MERGE_MSG`, like Git's, with `comment`
/// (the configured comment string) in front of each line.
pub(crate) fn conflict_list(comment: &str, paths: &[BString]) -> String {
    let mut list = format!("\n{comment} Conflicts:\n");
    for p in paths {
        list.push_str(&format!("{comment}\t{p}\n"));
    }
    list
}

impl Repo {
    /// The commit being merged in, if a merge is in progress. (The first one, if there are several.)
    pub fn merge_head(&self) -> Result<Option<ObjectId>> {
        Ok(self.merged_heads()?.first().copied())
    }

    /// The commits being merged in, if a merge is in progress. An octopus merge has several.
    fn merged_heads(&self) -> Result<Vec<ObjectId>> {
        let path = self.git_dir().join("MERGE_HEAD");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let id = |line: &str| {
            ObjectId::from_hex(line.trim().as_bytes()).with_context(|| format!("corrupt {}", path.display()))
        };
        text.trim_end().split('\n').map(id).collect()
    }

    /// The prepared merge message, if a merge is in progress.
    pub fn merge_message(&self) -> Option<String> {
        std::fs::read_to_string(self.git_dir().join("MERGE_MSG")).ok()
    }

    /// What was prepared for the next commit, by a merge, `--squash`, `cherry-pick -n`, or what else stopped or didn't commit.
    pub fn prepared_message(&self) -> Option<String> {
        let read = |name: &str| std::fs::read_to_string(self.git_dir().join(name)).ok();
        match (read("SQUASH_MSG"), read("MERGE_MSG")) {
            (None, None) => None,
            (squashed, merged) => Some(squashed.unwrap_or_default() + &merged.unwrap_or_default()),
        }
    }

    /// Forget an in-progress merge's bookkeeping files (not the worktree). What it had put aside is another matter:
    /// see [`crate::autostash`].
    pub fn clear_merge_state(&self) -> Result<()> {
        self.clear_merge_rr()?;
        for f in merge_files(self) {
            remove_if_exists(&f)?;
        }
        remove_if_exists(&self.git_dir().join("AUTO_MERGE"))
    }

    /// Forget a merge, cherry-pick or revert that stopped, if there is one, and any message that waits for the next
    /// commit (not the worktree). A rebase goes on, and so does the rest of a sequence of commits.
    pub fn clear_stopped_state(&self) -> Result<()> {
        self.clear_merge_state()?;
        remove_if_exists(&self.git_dir().join("SQUASH_MSG"))?;
        self.clear_pick_state()
    }

    /// Merge the tip `theirs` of the branch `label` into the current branch.
    pub fn merge(&self, theirs: ObjectId, label: &str, ff: FastForward) -> Result<MergeOutcome> {
        let opts = MergeOptions { ff: Some(ff), ..Default::default() };
        self.merge_with(&[MergeHead::branch(theirs, label)], &opts)
    }

    /// Give up a merge that stopped. The files that it changed, or that are in conflict, are as in HEAD again. Changes to
    /// others stay, as in Git.
    pub fn merge_abort(&self) -> Result<()> {
        if self.merge_head()?.is_none() {
            bail!("there is no merge to abort");
        }
        self.note_orig_head()?;
        let head = self.flat_head()?;
        let index_file = self.load_index()?;
        let index = crate::flat::flat_from_index_state(&index_file);
        let mut merged: BTreeSet<BString> =
            crate::flat::diff(&head, &index).into_iter().map(|change| change.path).collect();
        merged.extend(crate::conflicts::IndexConflicts::of(&index_file).paths().cloned());
        let of_merge = |tree: &FlatTree| -> FlatTree {
            tree.iter().filter(|(path, _)| merged.contains(*path)).map(|(path, entry)| (path.clone(), *entry)).collect()
        };

        let mut state = self.worktree_state()?;
        state.marked.retain(|path, _| merged.contains(path));
        let mut current = of_merge(&state.flat);
        self.keep_marked_changes(&state.marked, &index, &head, &mut current, true)?;
        let target = of_merge(&head);
        self.discard_changes(&current, &target)?;
        let stats = self.apply_worktree(&current, &target, &head)?;
        let marks = self.marks_of(&index_file)?.carried_in_move(&index, &head);
        self.write_index_with_marks(&head, &stats, &marks, &Default::default())?;
        self.clear_stopped_state()?;
        self.end_merge_autostash(true)
    }

    /// Forget a merge that stopped. Index and files stay as they are, and what had been put aside goes into the stash list.
    pub fn merge_quit(&self) -> Result<()> {
        self.clear_merge_state()?;
        self.end_merge_autostash(false)
    }

    /// What `merge.ff` says. As in Git, a value that it can't have doesn't count.
    pub fn configured_fast_forward(&self) -> FastForward {
        match (self.config_get("merge.ff").as_deref(), self.config_bool("merge.ff")) {
            (Some("only"), _) => FastForward::Only,
            (_, Some(false)) => FastForward::Never,
            _ => FastForward::Allow,
        }
    }

    /// Merge one or more heads into the current branch. If more than one of them has something new, that is an octopus merge.
    pub fn merge_with(&self, heads: &[MergeHead], opts: &MergeOptions) -> Result<MergeOutcome> {
        if self.merge_head()?.is_some() {
            bail!(
                "a merge is already in progress\n  hint: resolve conflicts and `veyra commit`, or `veyra merge --abort`"
            );
        }
        self.refuse_conflicts("merge")?;
        // The next commit can only conclude one of them.
        if let Some(stopped) = self.concluded_by_commit() {
            return Err(stopped.refusal("merge"));
        }
        let ff = opts.ff.unwrap_or_else(|| self.configured_fast_forward());
        if opts.squash && ff == FastForward::Never {
            bail!(
                "--squash makes no merge commit, but --no-ff or the setting merge.ff asks for one\n  \
                 hint: with `--squash --ff`, the setting doesn't count"
            );
        }
        self.note_orig_head()?;
        let ours = self.head_commit_id()?;
        let left = self.heads_left(heads, ours)?;
        if left.is_empty() {
            // If an earlier merge has left something aside, this is where Git brings it back.
            self.end_merge_autostash(false)?;
            return Ok(MergeOutcome::AlreadyUpToDate);
        }
        let first = &heads[left[0]];
        let Some(ours) = ours else {
            if opts.squash || ff == FastForward::Never || left.len() > 1 {
                bail!(
                    "the current branch has no commits yet, so it can only become what another branch is\n  \
                     hint: merge one branch, without --squash and --no-ff"
                );
            }
            self.checkout_tree(self.commit_tree_id(first.id)?, false)?;
            self.update_head_target(first.id, None, &format!("merge {}: Fast-forward", first.label))?;
            return Ok(MergeOutcome::FastForward { from: None, to: first.id });
        };
        // Their files aren't to become ours, so these strategies always make a commit.
        let is_own_way = matches!(opts.strategy, Strategy::Ours | Strategy::Subtree(None));
        let no_ff = ff == FastForward::Never || (ff == FastForward::Allow && first.keeps_tag);
        let is_fast = left.len() == 1 && !is_own_way && (!no_ff || opts.squash) && self.is_ancestor(ours, first.id)?;
        if ff == FastForward::Only && !is_fast {
            match left[..] {
                [_] if is_own_way => bail!("with this strategy, a merge can't be a fast-forward"),
                [_] => bail!(
                    "not possible to fast-forward: the branches have diverged\n  \
                     hint: `veyra merge --ff {}` creates a merge commit",
                    first.label
                ),
                _ => bail!("an octopus merge can't be a fast-forward"),
            }
        }
        let put_aside = opts.autostash.unwrap_or_else(|| self.config_bool("merge.autoStash").unwrap_or(false))
            && self.begin_merge_autostash()?;
        let outcome = if is_fast {
            self.merge_fast_forward(ours, first, opts.squash)
        } else {
            self.merge_diverged(ours, heads, &left, opts, no_ff)
        };
        match &outcome {
            // The next commit brings them back.
            Ok(MergeOutcome::Conflicts { .. }) => {}
            Ok(MergeOutcome::Squashed) if !is_fast => {}
            Ok(_) => self.end_merge_autostash(true)?,
            Err(_) if put_aside => self.end_merge_autostash(true)?,
            Err(_) => {}
        }
        outcome
    }

    /// Which of `heads` have something to merge into `ours`: not those that are in it already, or in another one.
    fn heads_left(&self, heads: &[MergeHead], ours: Option<ObjectId>) -> Result<Vec<usize>> {
        let mut left: Vec<usize> = Vec::new();
        for (i, head) in heads.iter().enumerate() {
            let is_here = ours.map_or(Ok(false), |ours| self.is_ancestor(head.id, ours))?;
            if !is_here && !left.iter().any(|other| heads[*other].id == head.id) {
                left.push(i);
            }
        }
        let mut out = Vec::new();
        for &i in &left {
            let mut others = left.iter().filter(|other| **other != i);
            let is_in_another = others.try_fold(false, |found, other| {
                Ok::<_, anyhow::Error>(found || self.is_ancestor(heads[i].id, heads[*other].id)?)
            })?;
            if !is_in_another {
                out.push(i);
            }
        }
        Ok(out)
    }

    /// Move on to `head`, which has all of `ours`. With `squash`, only index and files do.
    fn merge_fast_forward(&self, ours: ObjectId, head: &MergeHead, squash: bool) -> Result<MergeOutcome> {
        let tree = self.commit_tree_id(head.id)?;
        if squash {
            let message = self.squash_message(ours, &[head])?;
            self.checkout_tree(tree, false)?;
            self.prepare_squash(&message, "")?;
            return Ok(MergeOutcome::Squashed);
        }
        self.checkout_tree(tree, false)?;
        self.update_head_target(head.id, Some(ours), &format!("merge {}: Fast-forward", head.label))?;
        // (A message that `--squash` prepared stays, because what it is about is still staged.)
        remove_if_exists(&self.git_dir().join("MERGE_MSG"))?;
        Ok(MergeOutcome::FastForward { from: Some(ours), to: head.id })
    }

    /// Merge those of `heads` that are `left`.
    fn merge_diverged(
        &self,
        ours: ObjectId,
        heads: &[MergeHead],
        left: &[usize],
        opts: &MergeOptions,
        no_ff: bool,
    ) -> Result<MergeOutcome> {
        if (opts.squash || self.git_dir().join("SQUASH_MSG").exists()) && self.flat_index()? != self.flat_head()? {
            bail!(
                "your index has staged changes, which would get mixed up with those of the merge\n  \
                 hint: commit or unstage them first"
            );
        }
        let merged: Vec<&MergeHead> = left.iter().map(|i| &heads[*i]).collect();
        let message = match (&opts.message, opts.squash) {
            (_, true) => self.squash_message(ours, &merged)?,
            (Some(message), false) => message.clone(),
            (None, false) => self.merge_message_for(heads, left)?,
        };
        let no_ff = no_ff || opts.strategy == Strategy::Ours;
        let merging = Merging { ours, heads: merged, message, squash: opts.squash, no_ff };
        let ours_tree = self.commit_tree_id(ours)?;

        // `-s ours`: record the merge, keep our tree exactly.
        if opts.strategy == Strategy::Ours {
            return self.conclude_merge(&merging, ours_tree, &[]);
        }
        let [head] = merging.heads[..] else { return self.merge_octopus(&merging, ours_tree) };
        let theirs = head.id;

        let head_label = self.head_label()?;
        let labels = gix::merge::blob::builtin_driver::text::Labels {
            ancestor: Some("merge base".into()),
            current: Some(head_label.as_bytes().as_bstr()),
            other: Some(head.label.as_bytes().as_bstr()),
        };
        let tree_options = self.git.tree_merge_options()?.with_file_favor(opts.favor.map(|f| match f {
            Favor::Ours => gix::merge::tree::FileFavor::Ours,
            Favor::Theirs => gix::merge::tree::FileFavor::Theirs,
        }));
        let base = self.git.merge_base(ours, theirs).ok().flatten().map(|b| b.detach());
        let base_tree = match base {
            Some(b) => self.commit_tree_id(b)?,
            None => self.empty_tree_id(),
        };
        let theirs_tree = self.commit_tree_id(theirs)?;

        if let Strategy::Subtree(prefix) = &opts.strategy {
            // Merge their whole tree into a subdirectory of ours.
            let prefix = match prefix {
                Some(p) => p.trim_matches('/').to_owned(),
                None => self.find_subtree_prefix(ours_tree, theirs_tree)?,
            };
            let (base_shifted, theirs_shifted) =
                (self.shift_tree(base_tree, &prefix)?, self.shift_tree(theirs_tree, &prefix)?);
            self.ensure_merge_blobs(base_shifted, ours_tree, theirs_shifted)?;
            let mut outcome = self
                .git
                .merge_trees(base_shifted, ours_tree, theirs_shifted, labels, tree_options)
                .map_err(|e| anyhow!("merge failed: {e}"))?;
            return self.finish_merge(&mut outcome, [base_shifted, ours_tree, theirs_shifted], &merging);
        }

        // Partial clones: fetch the blobs the merge will read, in one round trip.
        if self.is_partial() {
            self.ensure_merge_blobs(base_tree, ours_tree, theirs_tree)?;
        }
        let options: gix::merge::commit::Options = tree_options.into();
        let mut outcome =
            self.git.merge_commits(ours, theirs, labels, options).map_err(|e| anyhow!("merge failed: {e}"))?;
        self.finish_merge(&mut outcome.tree_merge, [base_tree, ours_tree, theirs_tree], &merging)
    }

    /// Everything merged cleanly, into `tree`.
    fn conclude_merge(&self, merging: &Merging, tree: ObjectId, trailers: &[(String, String)]) -> Result<MergeOutcome> {
        if tree != self.commit_tree_id(merging.ours)? {
            self.checkout_tree(tree, false)?;
        }
        let message = crate::commit::add_trailers(&merging.message, trailers);
        if merging.squash {
            self.prepare_squash(&message, "")?;
            return Ok(MergeOutcome::Squashed);
        }
        let mut parents: Vec<ObjectId> = merging.heads.iter().map(|head| head.id).collect();
        // As in Git, one of several branches that has all of ours stands for ours, too.
        let is_among_them = parents.len() > 1
            && !merging.no_ff
            && parents.iter().try_fold(false, |found, head| {
                Ok::<_, anyhow::Error>(found || self.is_ancestor(merging.ours, *head)?)
            })?;
        if !is_among_them {
            parents.insert(0, merging.ours);
        }
        let sign = crate::sign::SignMode::Config;
        let commit = self.write_merge_commit(merging.ours, tree, &parents, &message, sign)?;
        remove_if_exists(&self.git_dir().join("MERGE_MSG"))?;
        Ok(MergeOutcome::Merged { commit })
    }

    /// Leave a message for the commit that is to come after `merge --squash`, and the list of what is in `conflict`.
    fn prepare_squash(&self, message: &str, conflicts: &str) -> Result<()> {
        std::fs::write(self.git_dir().join("SQUASH_MSG"), message)?;
        let merge_msg = self.git_dir().join("MERGE_MSG");
        match conflicts {
            "" => remove_if_exists(&merge_msg),
            list => Ok(std::fs::write(&merge_msg, list)?),
        }
    }

    /// What Git prepares for the commit after `merge --squash`: all commits of `heads` that aren't in `ours`, as in `git log`.
    fn squash_message(&self, ours: ObjectId, heads: &[&MergeHead]) -> Result<String> {
        let tips = heads.iter().map(|head| head.id).collect();
        let revisions = Revisions { tips, hidden: vec![ours], ..Default::default() };
        let mut out = String::from("Squashed commit of the following:\n");
        for entry in self.log_query(&LogQuery { revisions, ..Default::default() })? {
            let commit = self.commit_info(entry.id)?;
            out += &format!("\ncommit {}\n", commit.id);
            if commit.parents.len() > 1 {
                let parents: Result<Vec<String>> = commit.parents.iter().map(|id| self.short_id(*id, None)).collect();
                out += &format!("Merge: {}\n", parents?.join(" "));
            }
            let date = crate::time::format_git(commit.author_time, commit.author_offset);
            out += &format!("Author: {} <{}>\nDate:   {date}\n", commit.author_name, commit.author_email);
            let blank = |line: &&str| line.trim().is_empty();
            let lines: Vec<&str> = commit.message.trim_end().split('\n').skip_while(blank).collect();
            if !lines.is_empty() {
                out.push('\n');
                lines.iter().for_each(|line| out += &format!("    {line}\n"));
            }
        }
        Ok(out)
    }

    /// Commit a clean merge, or resolve what can be resolved and leave the rest for the user.
    fn finish_merge(
        &self,
        tree_merge: &mut gix::merge::tree::Outcome<'_>,
        [base_tree, ours_tree, theirs_tree]: [ObjectId; 3],
        merging: &Merging,
    ) -> Result<MergeOutcome> {
        let how = gix::merge::tree::TreatAsUnresolved::git();
        let unresolved = tree_merge.has_unresolved_conflicts(how);
        let merged_tree = tree_merge.tree.write()?.detach();
        if !unresolved {
            return self.conclude_merge(merging, merged_tree, &[]);
        }
        // Conflicts in supported languages may still merge cleanly symbol by symbol.
        let resolved = match self.structural_pass(tree_merge, base_tree, ours_tree, theirs_tree, merged_tree)? {
            StructuralPass::Clean(tree, trailers) => return self.conclude_merge(merging, tree, &trailers),
            StructuralPass::Partial(resolved) => resolved,
        };
        // Read before anything is written: an invalid setting stops the merge here.
        let comment = self.comment_string()?;
        let paths = self.write_conflicted_result(tree_merge, &self.flat_head()?, merged_tree, &resolved)?;
        let list = conflict_list(comment.fixed(), &paths);
        if merging.squash {
            self.prepare_squash(&merging.message, &list)?;
            return Ok(MergeOutcome::Conflicts { paths });
        }
        let [merge_head, merge_msg, merge_mode] = merge_files(self);
        std::fs::write(&merge_head, merging.heads.iter().map(|head| format!("{}\n", head.id)).collect::<String>())?;
        std::fs::write(&merge_msg, format!("{}{list}", merging.message))?;
        std::fs::write(&merge_mode, if merging.no_ff { "no-ff" } else { "" })?;
        Ok(MergeOutcome::Conflicts { paths })
    }

    /// An octopus merge: several heads in one commit. Like Git, it refuses to stop for
    /// conflicts — merge a conflicting head on its own first. Nothing is written until every
    /// head merged cleanly.
    fn merge_octopus(&self, merging: &Merging, ours_tree: ObjectId) -> Result<MergeOutcome> {
        let head_label = self.head_label()?;
        let mut current = ours_tree;
        for MergeHead { id, label, .. } in &merging.heads {
            let base = self
                .git
                .merge_base(merging.ours, *id)
                .ok()
                .flatten()
                .with_context(|| format!("'{label}' has no common history with {head_label}"))?
                .detach();
            let (base_tree, theirs_tree) = (self.commit_tree_id(base)?, self.commit_tree_id(*id)?);
            self.ensure_merge_blobs(base_tree, current, theirs_tree)?;
            let names = gix::merge::blob::builtin_driver::text::Labels {
                ancestor: Some("merge base".into()),
                current: Some(head_label.as_bytes().as_bstr()),
                other: Some(label.as_bytes().as_bstr()),
            };
            let mut outcome = self
                .git
                .merge_trees(base_tree, current, theirs_tree, names, self.git.tree_merge_options()?)
                .map_err(|e| anyhow!("merge failed: {e}"))?;
            if outcome.has_unresolved_conflicts(gix::merge::tree::TreatAsUnresolved::git()) {
                bail!(
                    "merging '{label}' conflicts, and octopus merges don't stop for conflicts; nothing was changed\n  \
                     hint: merge '{label}' on its own first, then the others"
                );
            }
            current = outcome.tree.write()?.detach();
        }
        self.conclude_merge(merging, current, &[])
    }

    /// `tree` with every entry moved under `prefix/`.
    fn shift_tree(&self, tree: ObjectId, prefix: &str) -> Result<ObjectId> {
        if prefix.is_empty() {
            return Ok(tree);
        }
        let flat = self.flat_from_tree(tree)?;
        let shifted: crate::FlatTree =
            flat.into_iter().map(|(p, e)| (BString::from(format!("{prefix}/{p}")), e)).collect();
        self.write_flat(&shifted)
    }

    /// For `-s subtree` without a prefix: the directory of ours whose contents look most like
    /// the root of theirs. That can be our root, too.
    fn find_subtree_prefix(&self, ours: ObjectId, theirs: ObjectId) -> Result<String> {
        let theirs_flat = self.flat_from_tree(theirs)?;
        let theirs_files: std::collections::BTreeSet<&BString> = theirs_flat.keys().collect();
        let ours_flat = self.flat_from_tree(ours)?;
        let mut dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for p in ours_flat.keys() {
            let p = p.to_str_lossy();
            let mut acc = String::new();
            for part in p.split('/').collect::<Vec<_>>().iter().rev().skip(1).rev() {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(part);
                dirs.insert(acc.clone());
            }
        }
        let mut best: Option<(usize, String)> = None;
        for dir in dirs {
            let matching =
                theirs_files.iter().filter(|f| ours_flat.contains_key(&BString::from(format!("{dir}/{f}")))).count();
            if matching > 0 && best.as_ref().is_none_or(|(n, _)| matching > *n) {
                best = Some((matching, dir));
            }
        }
        let at_root = theirs_files.iter().filter(|f| ours_flat.contains_key(**f)).count();
        if at_root > best.as_ref().map_or(0, |(n, _)| *n) {
            best = Some((at_root, String::new()));
        }
        match best {
            Some((n, dir)) if n * 2 >= theirs_files.len().max(1) => Ok(dir),
            _ => bail!("couldn't tell which directory to merge into\n  hint: name it with -X subtree=<directory>"),
        }
    }

    /// Write a conflicted merge result like Git does: the merged tree (with conflict markers) goes
    /// to the worktree, and conflict stages 1–3 go to the index, so `git status`, editors and
    /// mergetools understand the state. Files in `resolved` (merged structurally) are written
    /// and staged as resolved instead. Returns the paths that are still conflicted.
    ///
    /// `ours` is what was merged into: HEAD, or the index.
    pub(crate) fn write_conflicted_result(
        &self,
        outcome: &gix::merge::tree::Outcome<'_>,
        ours: &FlatTree,
        merged_tree: ObjectId,
        resolved: &[(BString, FlatEntry)],
    ) -> Result<Vec<BString>> {
        let how = gix::merge::tree::TreatAsUnresolved::git();
        // This writes in two steps, and the second must not fail.
        let mut writes = crate::flat::diff(&self.flat_index()?, &self.flat_from_tree(merged_tree)?);
        writes.retain(|c| !resolved.iter().any(|(p, _)| *p == c.path));
        let writes = writes.into_iter().map(|c| (c.path, c.new));
        let writes: Vec<_> = writes.chain(resolved.iter().map(|(p, e)| (p.clone(), Some(*e)))).collect();
        self.before_overwriting(&writes, self.sparse()?.as_ref(), crate::saving::Loss::Refuse)?;
        self.checkout_from(ours, merged_tree, false)?;
        let mut index = self.load_index()?;
        let mut base_checksum = index.checksum();
        outcome.index_changed_after_applying_conflicts(
            &mut index,
            how,
            gix::merge::tree::apply_index_entries::RemovalMode::Prune,
        );
        if !resolved.is_empty() {
            let changes: Vec<(BString, Option<FlatEntry>)> =
                resolved.iter().map(|(p, e)| (p.clone(), Some(*e))).collect();
            let stats = self.write_worktree(&changes, AttributeSource::Target(&self.flat_from_tree(merged_tree)?))?;
            index.remove_entries(|_, path, _| resolved.iter().any(|(p, _)| p.as_bstr() == path));
            for (path, entry) in resolved {
                let stat = stats.get(path).copied().unwrap_or_default();
                index.dangerously_push_entry(
                    stat,
                    entry.id,
                    gix::index::entry::Flags::UPTODATE,
                    entry.index_mode(),
                    path.as_ref(),
                );
            }
            index.sort_entries();
        }
        let mut paths: Vec<BString> = outcome
            .conflicts
            .iter()
            .filter(|c| c.is_unresolved(how))
            .map(|c| c.ours.location().to_owned())
            .filter(|p| !resolved.iter().any(|(r, _)| r == p))
            .collect();
        paths.sort();
        paths.dedup();
        // Replay resolutions recorded earlier (rerere); remember the new conflicts.
        let staged = self.rerere_replay(&mut index, &paths)?;
        paths.retain(|p| !staged.contains(p));
        let base = std::mem::take(&mut base_checksum);
        self.write_index_checked(&mut index, base)?;
        Ok(paths)
    }

    /// Commit a merge, and move the branch from `ours` there. (`ours` isn't always the first parent.)
    fn write_merge_commit(
        &self,
        ours: ObjectId,
        tree: ObjectId,
        parents: &[ObjectId],
        message: &str,
        sign: crate::sign::SignMode,
    ) -> Result<ObjectId> {
        self.require_identity()?;
        let committer: gix::actor::Signature =
            self.git.committer().ok_or_else(|| anyhow!("no committer"))??.to_owned()?;
        let author: gix::actor::Signature = self.git.author().ok_or_else(|| anyhow!("no author"))??.to_owned()?;
        let commit = gix::objs::Commit {
            message: message.into(),
            tree,
            author,
            committer,
            encoding: None,
            parents: parents.iter().copied().collect(),
            extra_headers: Default::default(),
        };
        let id = self.write_commit_object(commit, self.should_sign(sign))?;
        self.update_head_target(id, Some(ours), &format!("merge: {}", message.lines().next().unwrap_or_default()))?;
        Ok(id)
    }

    /// Commit the resolution of an in-progress merge.
    pub fn commit_merge(&self, request: &CommitRequest) -> Result<ObjectId> {
        let theirs = self.merged_heads()?;
        if theirs.is_empty() {
            bail!("no merge in progress");
        }
        let ours = self.head_commit_id()?.ok_or_else(|| anyhow!("HEAD is unborn"))?;
        let index = self.load_index()?;
        if index.entries().iter().any(|e| e.stage_raw() != 0) {
            bail!(
                "cannot commit: there are unresolved conflicts\n  hint: edit the files, `veyra add` them, then `veyra commit`"
            );
        }
        let tree = self.write_flat(&crate::flat::flat_from_index_state(&index))?;
        let message = crate::commit::add_trailers(&request.message, &request.trailers);
        let parents: Vec<ObjectId> = std::iter::once(ours).chain(theirs).collect();
        let id = self.write_merge_commit(ours, tree, &parents, &message, request.sign)?;
        self.rerere_record()?;
        self.clear_stopped_state()?;
        Ok(id)
    }
}

/// One node of the branch tree (`veyra branch graph`).
#[derive(Debug, Clone)]
pub struct BranchNode {
    pub name: String,
    pub tip: ObjectId,
    /// The branch it was forked from, by commit ancestry (`None` for the root).
    pub parent: Option<String>,
    /// Commits ahead of / behind the parent.
    pub ahead: usize,
    pub behind: usize,
}

impl Repo {
    /// Conflicting paths a merge of `theirs` into `ours` would produce, computed entirely in
    /// memory: nothing is written to the object database or the worktree.
    pub fn merge_preview(&self, ours: ObjectId, theirs: ObjectId) -> Result<Vec<BString>> {
        let scratch = gix::open(self.git_dir())?.with_object_memory();
        let labels = gix::merge::blob::builtin_driver::text::Labels { ancestor: None, current: None, other: None };
        let options: gix::merge::commit::Options = scratch.tree_merge_options()?.into();
        let outcome =
            scratch.merge_commits(ours, theirs, labels, options).map_err(|e| anyhow!("merge preview failed: {e}"))?;
        let how = gix::merge::tree::TreatAsUnresolved::git();
        let mut paths: Vec<BString> = outcome
            .tree_merge
            .conflicts
            .iter()
            .filter(|c| c.is_unresolved(how))
            .map(|c| c.ours.location().to_owned())
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Local branches arranged by ancestry: a branch's parent is the branch it shares the most
    /// recent history with beyond what both share with the root (the default branch).
    pub fn branch_tree(&self) -> Result<Vec<BranchNode>> {
        let branches = self.branches(false)?;
        let root = self.default_branch()?.or_else(|| branches.first().map(|b| b.name.clone()));
        let Some(root) = root else { return Ok(Vec::new()) };
        let tips: Vec<(String, ObjectId)> = branches.iter().map(|b| (b.name.clone(), b.target)).collect();
        let root_tip = tips.iter().find(|(n, _)| *n == root).map(|(_, t)| *t);
        let merge_base = |a: ObjectId, b: ObjectId| self.git.merge_base(a, b).ok().flatten().map(|m| m.detach());
        let time = |id: ObjectId| self.commit_info(id).map(|c| c.committer_time).unwrap_or(0);

        let mut out = Vec::new();
        for (name, tip) in &tips {
            if *name == root {
                out.push(BranchNode { name: name.clone(), tip: *tip, parent: None, ahead: 0, behind: 0 });
                continue;
            }
            let fork_root = root_tip.and_then(|r| merge_base(*tip, r));
            let mut parent: Option<(String, ObjectId, i64)> = None;
            for (other, other_tip) in &tips {
                if other == name || *other == root {
                    continue;
                }
                let Some(fork) = merge_base(*tip, *other_tip) else { continue };
                // B fully contained in X means B is behind X, not branched from it.
                if fork == *tip {
                    continue;
                }
                // Only a parent if B shares strictly more history with X than with the root.
                let deeper = match fork_root {
                    Some(fr) => fr != fork && self.is_ancestor(fr, fork).unwrap_or(false),
                    None => true,
                };
                if deeper && parent.as_ref().is_none_or(|(_, _, t)| time(fork) > *t) {
                    parent = Some((other.clone(), *other_tip, time(fork)));
                }
            }
            let (parent_name, parent_tip) = match parent {
                Some((n, t, _)) => (n, t),
                None => (root.clone(), root_tip.unwrap_or(*tip)),
            };
            let (ahead, behind) = self.ahead_behind(*tip, parent_tip)?;
            out.push(BranchNode { name: name.clone(), tip: *tip, parent: Some(parent_name), ahead, behind });
        }
        Ok(out)
    }
}
