//! init, clone, status, add, rm, mv, restore, commit.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use serde_json::json;
use veyra_core::commit::CommitRequest;
use veyra_core::index::{RemoveOptions, Staging};
use veyra_core::partial::PartialCommit;
use veyra_core::progress::Stopped;
use veyra_core::worktree::{Pathspec, WorktreeChanges};
use veyra_core::{BString, HeadState, Repo};

use super::{given_paths, journal, maybe_auto_checkpoint, pathspec, pathspec_from_here, plural};
use crate::Ctx;
use crate::cli::{CommitArgs, RestoreArgs, RmArgs};
use crate::ui::{self, say};

pub fn init(
    ctx: &Ctx,
    directory: Option<std::path::PathBuf>,
    initial_branch: Option<String>,
    object_format: Option<String>,
) -> Result<()> {
    let hash = match object_format.as_deref() {
        None | Some("sha1") => None,
        Some("sha256") => Some(veyra_core::gix::hash::Kind::Sha256),
        Some(other) => bail!("unknown object format '{other}' (use sha1 or sha256)"),
    };
    let path = match directory {
        Some(d) if d.is_absolute() => d,
        Some(d) => ctx.cwd.join(d),
        None => ctx.cwd.clone(),
    };
    let existed = path.join(".git").exists();
    let repo =
        if existed { Repo::open(&path)? } else { Repo::init_with_format(&path, initial_branch.as_deref(), hash)? };
    if existed {
        if let Some(format) = object_format.filter(|format| *format != repo.object_hash().to_string()) {
            bail!("this repository exists already, and its object format isn't {format}, so nothing was changed");
        }
        if let Some(branch) = initial_branch {
            ui::warn(&format!("this repository exists already, so --initial-branch={branch} changes nothing"));
        }
    }
    let git_dir = std::fs::canonicalize(repo.git_dir()).unwrap_or_else(|_| repo.git_dir().to_owned());
    // Drop Windows' verbatim prefix (`\\?\`) for display.
    let git_dir = std::path::PathBuf::from(git_dir.to_string_lossy().trim_start_matches(r"\\?\"));
    if existed {
        say!("Reinitialized existing repository in {}", git_dir.display());
    } else {
        say!("Initialized empty Veyra (Git-compatible) repository in {}", git_dir.display());
    }
    Ok(())
}

pub fn clone(
    ctx: &Ctx,
    url: &str,
    directory: Option<std::path::PathBuf>,
    scope: Option<String>,
    sparse: Vec<String>,
    depth: Option<u32>,
    filter: Option<String>,
) -> Result<()> {
    use veyra_core::remote::Depth;
    let name = directory.unwrap_or_else(|| {
        let trimmed = url.trim_end_matches('/').trim_end_matches(".git");
        std::path::PathBuf::from(trimmed.rsplit(['/', '\\', ':']).next().unwrap_or("repository"))
    });
    let path = if name.is_absolute() { name } else { ctx.cwd.join(name) };
    if !ui::is_quiet() {
        anstream::eprintln!("Cloning into '{}'...", path.display());
    }
    let request = match (scope, sparse.is_empty()) {
        (Some(s), _) => Some(veyra_core::sparse::ScopeRequest::Named(s)),
        (None, false) => Some(veyra_core::sparse::ScopeRequest::Dirs(sparse)),
        (None, true) => None,
    };
    let shallow = depth.map(Depth::Last).unwrap_or(Depth::Unchanged);
    let repo = match (filter, request) {
        (Some(f), req) => {
            veyra_core::promisor::validate_filter(&f)?;
            let (repo, dirs) = Repo::clone_partial(url, &path, &f, depth, req)?;
            if repo.is_partial() {
                say!("Partial clone ({f}): missing objects are fetched when needed.");
            } else {
                ui::warn("the server doesn't support filters, so this is a full clone");
            }
            if let Some(d) = dirs {
                say!("Sparse checkout of: {}", d.join(", "));
            }
            repo
        }
        (None, Some(req)) => {
            let (repo, dirs) = Repo::clone_scoped_with(url, &path, req, shallow)?;
            say!("Sparse checkout of: {}", dirs.join(", "));
            repo
        }
        (None, None) => Repo::clone_from_with(url, &path, shallow)?,
    };
    if depth.is_some() {
        say!("Shallow clone: the last {} of history.", plural(depth.unwrap_or(0) as usize, "commit"));
    }
    let label = repo.head_label().unwrap_or_default();
    say!("Cloned {} ({label})", veyra_core::remote::without_login(url));
    Ok(())
}

fn status_letter(c: &veyra_core::PathChange) -> &'static str {
    match c.status_letter() {
        'A' => "new file",
        'D' => "deleted",
        'T' => "typechange",
        _ => "modified",
    }
}

/// The files that are only going to be added (`add -N`).
fn only_intended(repo: &Repo) -> Result<BTreeSet<BString>> {
    Ok(repo.index_marks()?.intents().map(|(path, _)| path.clone()).collect())
}

/// What `status` calls the changes in the files that aren't staged.
fn unstaged_changes<'a>(
    changes: &'a WorktreeChanges,
    intended: &'a BTreeSet<BString>,
) -> impl Iterator<Item = (&'static str, &'a BString)> {
    let modified = changes.modified.iter().map(|p| (if intended.contains(p) { "new file:" } else { "modified:" }, p));
    modified.chain(changes.deleted.iter().map(|p| ("deleted:", p)))
}

pub fn status(ctx: &Ctx, short: bool) -> Result<()> {
    let repo = ctx.repo()?;
    maybe_auto_checkpoint(ctx, &repo);
    let head = repo.head_state()?;
    let status = repo.status()?;
    let merge = repo.merge_head()?;
    let w = &status.worktree;
    let intended = only_intended(&repo)?;

    if ctx.json {
        let staged: Vec<_> = status
            .staged
            .iter()
            .map(|c| json!({"path": c.path.to_string(), "status": c.status_letter().to_string()}))
            .collect();
        let letter = |p| if intended.contains(p) { "A" } else { "M" };
        let mut unstaged: Vec<_> =
            w.modified.iter().map(|p| json!({"path": p.to_string(), "status": letter(p)})).collect();
        unstaged.extend(w.deleted.iter().map(|p| json!({"path": p.to_string(), "status": "D"})));
        ui::json(&json!({
            "branch": head.branch_short(),
            "head": head.commit().map(|c| c.to_string()),
            "detached": matches!(head, HeadState::Detached(_)),
            "merging": merge.map(|m| m.to_string()),
            "staged": staged,
            "unstaged": unstaged,
            "untracked": w.untracked.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            "conflicted": w.conflicted.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            "clean": status.staged.is_empty() && w.is_clean() && w.untracked.is_empty(),
        }));
        return Ok(());
    }

    if short {
        let mut lines: std::collections::BTreeMap<String, (char, char)> = Default::default();
        for c in &status.staged {
            lines.entry(c.path.to_string()).or_insert((' ', ' ')).0 = c.status_letter();
        }
        for p in &w.modified {
            lines.entry(p.to_string()).or_insert((' ', ' ')).1 = if intended.contains(p) { 'A' } else { 'M' };
        }
        for p in &w.deleted {
            lines.entry(p.to_string()).or_insert((' ', ' ')).1 = 'D';
        }
        for p in &w.conflicted {
            lines.insert(p.to_string(), ('U', 'U'));
        }
        for (path, (x, y)) in lines {
            anstream::println!("{}{} {path}", ui::green(&x.to_string()), ui::red(&y.to_string()));
        }
        for p in &w.untracked {
            anstream::println!("{} {p}", ui::red("??"));
        }
        return Ok(());
    }

    match &head {
        HeadState::Branch { target: None, .. } => {
            anstream::println!("On branch {}\n\nNo commits yet\n", head.branch_short().unwrap_or("?"));
        }
        HeadState::Branch { .. } => anstream::println!("On branch {}", head.branch_short().unwrap_or("?")),
        HeadState::Detached(id) => {
            anstream::println!("{}", ui::red(&format!("HEAD detached at {}", veyra_core::short(id))))
        }
    }
    if let Some(m) = merge {
        anstream::println!(
            "You are merging {}.\n  (fix conflicts, `veyra add` them, then `veyra commit`; or `veyra merge --abort`)",
            veyra_core::short(&m)
        );
    } else if let Some(state) = repo.rebase_in_progress()? {
        let current = state.current.map(|c| veyra_core::short(&c.commit)).unwrap_or_default();
        anstream::println!(
            "You are rebasing onto {} (stopped at {current}, {} left).
  (fix conflicts, `veyra add` them, then `veyra rebase --continue`; or `--skip` / `--abort`)",
            veyra_core::short(&state.onto),
            plural(state.todo.len(), "commit")
        );
    } else if let Some((kind, commit)) = repo.pick_in_progress()? {
        let name = if kind == veyra_core::pick::PickKind::CherryPick { "cherry-pick" } else { "revert" };
        anstream::println!(
            "You are in the middle of a {name} of {}.
  ({}`veyra {name} --continue`; or `veyra {name} --abort`)",
            veyra_core::short(&commit),
            if w.conflicted.is_empty() {
                "all conflicts are fixed: "
            } else {
                "fix conflicts, `veyra add` them, then "
            }
        );
    } else if let Some(state) = repo.in_progress() {
        anstream::println!("A git operation is in progress: {state}");
    }
    let mut printed = false;
    if !w.conflicted.is_empty() {
        anstream::println!("\nUnmerged paths:\n  (use \"veyra add <file>...\" to mark resolution)");
        for p in &w.conflicted {
            anstream::println!("\t{}", ui::red(&format!("both modified:   {p}")));
        }
        printed = true;
    }
    if !status.staged.is_empty() {
        anstream::println!("\nChanges to be committed:\n  (use \"veyra unstage <file>...\" to unstage)");
        for c in &status.staged {
            anstream::println!("\t{}", ui::green(&format!("{:<12}{}", format!("{}:", status_letter(c)), c.path)));
        }
        printed = true;
    }
    let conflicted: BTreeSet<_> = w.conflicted.iter().collect();
    let unstaged: Vec<_> = unstaged_changes(w, &intended).filter(|(_, p)| !conflicted.contains(p)).collect();
    if !unstaged.is_empty() {
        anstream::println!(
            "\nChanges not staged for commit:\n  (use \"veyra add <file>...\" to stage, \"veyra discard <file>...\" to discard{})",
            super::recoverable(&repo, unstaged.iter().map(|(_, p)| *p))
        );
        let mut sorted = unstaged;
        sorted.sort_by(|a, b| a.1.cmp(b.1));
        for (what, p) in sorted {
            anstream::println!("\t{}", ui::red(&format!("{what:<12}{p}")));
        }
        printed = true;
    }
    if !w.untracked.is_empty() {
        anstream::println!("\nUntracked files:\n  (use \"veyra add <file>...\" to include in what will be committed)");
        for p in &w.untracked {
            anstream::println!("\t{}", ui::red(&p.to_string()));
        }
        printed = true;
    }
    if !printed {
        anstream::println!("nothing to commit, working tree clean");
    } else if status.staged.is_empty() {
        anstream::println!("\nno changes added to commit (use \"veyra add\" and/or \"veyra commit -a\")");
    }
    Ok(())
}

pub fn add(ctx: &Ctx, paths: Vec<String>, all: bool, update: bool, force: bool, intent_only: bool) -> Result<()> {
    let repo = ctx.repo()?;
    if paths.is_empty() && !all && !update {
        bail!("nothing specified, nothing added\n  hint: maybe you wanted `veyra add .` or `veyra add -A`");
    }
    let outcome = journal(ctx, &repo, "add", false, || {
        // (Without paths, that is everything.)
        let options = Staging { force, tracked_only: update, intent_only };
        let out = repo.stage(&pathspec(ctx, &repo, &paths)?, options)?;
        let n = out.added.len() + out.modified.len() + out.removed.len();
        Ok((out, format!("stage {}", plural(n, "path"))))
    })?;
    for p in &outcome.added {
        anstream::println!("{} {p}", ui::green(if intent_only { "intend to add" } else { "add" }));
    }
    for p in &outcome.modified {
        anstream::println!("{} {p}", ui::green("update"));
    }
    for p in &outcome.removed {
        anstream::println!("{} {p}", ui::red("remove"));
    }
    // Everything else was staged above; like git, report these paths and fail.
    let marked = (!outcome.marked.is_empty()).then(|| {
        format!(
            "these paths are outside the sparse checkout (or marked skip-worktree) and were not staged:\n  {}\n  \
             hint: `veyra sparse add <directory>` checks a directory out; `git update-index --no-skip-worktree <path>` \
             removes the mark of a file",
            outcome.marked.join("\n  ")
        )
    });
    let ignored = (!outcome.ignored.is_empty()).then(|| {
        format!(
            "the following paths are ignored by .gitignore and were not added:\n  {}\n  \
             hint: use `veyra add --force <path>` to add them anyway",
            outcome.ignored.join("\n  ")
        )
    });
    let left_out: Vec<String> = marked.into_iter().chain(ignored).collect();
    if !left_out.is_empty() {
        bail!(left_out.join("\n"));
    }
    Ok(())
}

pub fn rm(ctx: &Ctx, args: RmArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let paths = given_paths(ctx, args.paths, args.pathspec_from_file.as_deref(), args.pathspec_file_nul)?;
    let spec = pathspec_from_here(ctx, &repo, &paths)?;
    let options = RemoveOptions {
        cached: args.cached,
        force: args.force,
        recursive: args.recursive,
        ignore_unmatch: args.ignore_unmatch,
        sparse: args.sparse,
    };
    let mut removal = repo.plan_removal(&spec, &options)?;
    // Removing nothing is no operation that could be undone.
    if !args.dry_run && !removal.paths.is_empty() {
        removal = journal(ctx, &repo, "rm", !args.cached, || {
            let removal = repo.remove(&spec, &options)?;
            let summary = format!("remove {}", plural(removal.paths.len(), "path"));
            Ok((removal, summary))
        })?;
    }
    for p in &removal.paths {
        say!("rm '{p}'");
    }
    // Everything else was removed above; like git, report these and fail.
    if !removal.outside.is_empty() {
        bail!(
            "these paths are outside the sparse checkout (or marked skip-worktree) and were not removed:\n  {}\n  \
             hint: use `veyra rm --sparse <path>` to remove them anyway",
            removal.outside.join("\n  ")
        );
    }
    Ok(())
}

pub fn mv(ctx: &Ctx, source: &str, destination: &str, force: bool) -> Result<()> {
    let repo = ctx.repo()?;
    // `mv link/ new` moves the link, like in Git.
    let named = source.trim_end_matches(std::path::is_separator);
    let from = repo.to_repo_path(&ctx.cwd, if named.is_empty() { source } else { named })?;
    let to = repo.to_repo_path(&ctx.cwd, destination)?;
    journal(ctx, &repo, "mv", true, || {
        repo.rename_path(from.as_ref(), to.as_ref(), force)?;
        Ok(((), format!("move {from} → {to}")))
    })?;
    anstream::println!("renamed {from} → {to}");
    Ok(())
}

pub fn restore(ctx: &Ctx, args: RestoreArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let paths = given_paths(ctx, args.paths, args.pathspec_from_file.as_deref(), args.pathspec_file_nul)?;
    let spec = pathspec(ctx, &repo, &paths)?;
    let source_tree = args.source.as_deref().map(|s| repo.rev_parse_tree(s)).transpose()?;
    let touches_worktree = !args.staged || args.worktree;
    if touches_worktree {
        ctx.confirm_destructive("restore")?;
    }
    let what = if touches_worktree { "restore" } else { "unstage" };
    let changed = journal(ctx, &repo, what, touches_worktree, || {
        let changed = match (args.staged, touches_worktree) {
            (true, true) => repo.restore_index_and_worktree(&spec, source_tree)?,
            (true, false) => repo.restore_staged(&spec, source_tree, false)?,
            (false, _) => repo.restore_worktree(&spec, source_tree)?,
        };
        let summary = format!("{what} {}", plural(changed.len(), "path"));
        Ok((changed, summary))
    })?;
    if ui::is_quiet() {
        return Ok(());
    }
    if changed.is_empty() {
        anstream::println!("nothing to restore");
        // The worktree already matches the index, but the index may hold changes (e.g. after
        // `veyra undo` of a commit, which leaves its changes staged).
        if !args.staged && source_tree.is_none() {
            let staged = repo.staged_changes()?.iter().filter(|c| spec.matches(c.path.as_ref())).count();
            if staged > 0 {
                ui::hint(&format!(
                    "{} staged changes; `veyra restore --staged --worktree {}` discards those too",
                    if staged == 1 { "1 path has".to_owned() } else { format!("{staged} paths have") },
                    paths.iter().map(|p| quoted(p)).collect::<Vec<_>>().join(" ")
                ));
            }
        }
    } else {
        for p in &changed {
            anstream::println!("{} {p}", if touches_worktree { "restored" } else { "unstaged" });
        }
        if touches_worktree {
            super::undo_hint("the previous contents were checkpointed; `veyra undo` brings them back");
        }
    }
    Ok(())
}

/// An argument as it can be typed: shells have their own ideas about what `!`, `(` or `*` mean.
pub(super) fn quoted(path: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "./_-\\:".contains(c);
    if path.chars().all(plain) { path.to_owned() } else { format!("'{path}'") }
}

/// `checkout <commit> -- <paths>`: unlike `restore --source`, it also stages the files, and it leaves files
/// alone that the commit doesn't have.
pub fn checkout_paths(ctx: &Ctx, commit: &str, paths: &[String], force: bool) -> Result<()> {
    let repo = ctx.repo()?;
    let spec = pathspec(ctx, &repo, paths)?;
    let tree = repo.rev_parse_tree(commit)?;
    ctx.confirm_destructive("checkout")?;
    let changed = journal(ctx, &repo, "restore", true, || {
        let changed = repo.checkout_paths(&spec, tree, force)?;
        let summary = format!("restore {} from {commit}", plural(changed.len(), "path"));
        Ok((changed, summary))
    })?;
    if changed.is_empty() {
        say!("nothing to restore");
        return Ok(());
    }
    for p in &changed {
        say!("restored {p}");
    }
    super::undo_hint("the previous contents were checkpointed; `veyra undo` brings them back");
    Ok(())
}

/// Compose the commit message from -m/-F, an editor, or a message that was prepared (by a merge, for example). Also
/// returns the comment string the message was cleaned of: `Some` only when it came from the editor
/// (git's default clean-up is `strip` then, and `whitespace` otherwise).
fn commit_message(repo: &Repo, args: &CommitArgs) -> Result<(String, Option<String>)> {
    if !args.message.is_empty() {
        return Ok((veyra_core::commit::clean_message(&args.message.join("\n\n"), None), None));
    }
    if let Some(file) = &args.file {
        // Like git, `-F -` (or `--file=-`) reads the message from standard input.
        let text = super::read_message_file(file)?;
        return Ok((veyra_core::commit::clean_message(&text, None), None));
    }
    let previous = if args.amend {
        let head = repo.head_commit_id()?.context("nothing to amend")?;
        Some(repo.commit_info(head)?.message)
    } else {
        None
    };
    if args.no_edit {
        // Without an editor git cleans up whitespace only: a merge's conflict list stays.
        let prepared = || -> Result<Option<String>> {
            let Some(message) = repo.prepared_message() else { return Ok(None) };
            let comment = args.without_comments.then(|| repo.comment_string()?.for_message(&message)).transpose()?;
            Ok(Some(veyra_core::commit::clean_message(&message, comment.as_deref())))
        };
        let message = previous.map_or_else(prepared, |message| Ok(Some(message)))?.context(
            "--no-edit requires --amend (or a merge in progress, or what else has prepared a message, such as \
             `merge --squash`)",
        )?;
        return Ok((message, None));
    }
    let template = previous.or_else(|| repo.prepared_message()).unwrap_or_default();
    // `core.commentChar=auto` picks a character the message doesn't start a line with.
    let comment = repo.comment_string()?.for_message(&template)?;
    let edited = edit_message(repo, &template, &comment)?;
    Ok((veyra_core::commit::clean_message(&edited, Some(&comment)), Some(comment)))
}

/// Let the user edit `template` as a commit message; the help below it is commented with
/// `comment`, the comment string the result is then cleaned of.
fn edit_message(repo: &Repo, template: &str, comment: &str) -> Result<String> {
    let path = repo.git_dir().join("COMMIT_EDITMSG");
    crate::editor::edit_text(
        &crate::editor::commit_editor(repo),
        &path,
        template,
        &format!(
            "\n{comment} Please enter the commit message for your changes. Lines starting\n\
             {comment} with '{comment}' will be ignored, and an empty message aborts the commit.\n"
        ),
    )
}

/// Message editor for `rebase` reword/squash steps.
pub(crate) fn rebase_message_editor(repo: &Repo) -> impl FnMut(&str, &str) -> Result<String> + '_ {
    move |template: &str, comment: &str| edit_message(repo, template, comment)
}

/// What `commit` is to take.
enum Selection {
    /// What is staged.
    Staged,
    /// All changes to tracked files (`-a`).
    All,
    /// What is staged, and what changed in these files (`-i`).
    With(Pathspec),
    /// What these files contain, and nothing else that is staged.
    Only(Pathspec),
}

impl Selection {
    fn of(ctx: &Ctx, repo: &Repo, args: &CommitArgs) -> Result<Selection> {
        let has_paths = !args.paths.is_empty();
        if args.all && (has_paths || args.only || args.include) {
            bail!("-a takes every tracked file, so it doesn't go with named files, --only or --include");
        }
        if args.include && !has_paths {
            bail!("--include needs the names of the files to commit together with what is staged");
        }
        // Without files, it is for changing a message, or for an empty commit, whatever is staged.
        if args.only && !has_paths && !args.amend && !args.allow_empty {
            bail!("--only needs the names of the files to commit");
        }
        Ok(match (args.all, args.only || has_paths) {
            (true, _) => Selection::All,
            (false, false) => Selection::Staged,
            (false, true) if args.include => Selection::With(pathspec(ctx, repo, &args.paths)?),
            (false, true) if has_paths => Selection::Only(pathspec(ctx, repo, &args.paths)?),
            (false, true) => Selection::Only(Pathspec::literal([])),
        })
    }

    /// For [`Selection::Only`], get the index ready to commit from.
    fn separately(&self, repo: &Repo) -> Result<Option<PartialCommit>> {
        let Selection::Only(spec) = self else { return Ok(None) };
        if let Some(stopped @ (Stopped::Merge | Stopped::CherryPick)) = repo.concluded_by_commit() {
            let name = stopped.name();
            bail!(
                "cannot commit only some files during a {name}: the next commit concludes it, with all that belongs to it\n  \
                 hint: commit without naming files, or with `--include` to add these to what is staged"
            );
        }
        Ok(Some(repo.partial_commit(spec)?))
    }
}

/// What `--smart` shows to the AI, and what `commit` looks at before it commits: `repo`, or for chosen files, the
/// repository as [`PartialCommit`] sees it.
pub(crate) fn with_what_is_committed<T>(
    ctx: &Ctx,
    repo: &Repo,
    args: &CommitArgs,
    look: impl FnOnce(&Repo) -> Result<T>,
) -> Result<T> {
    let partial = Selection::of(ctx, repo, args)?.separately(repo)?;
    look(partial.as_ref().map_or(repo, |partial| &partial.repo))
}

/// `commit --dry-run`: list what the commit would contain, in the layout of `git status`, and
/// change nothing — no commit, no index update (not even for `-a`), no hooks, no editor, no
/// journal entry. Like Git, exits 1 when there is nothing to commit.
fn commit_dry_run(ctx: &Ctx, args: &CommitArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let head = repo.head_state()?;
    let merging = repo.merge_head()?.is_some();
    if args.amend && (merging || repo.pick_in_progress()?.is_some()) {
        bail!("you are in the middle of a merge, cherry-pick or revert; cannot amend");
    }
    // The commit the new one is compared with: HEAD, or for --amend the parent of the commit it replaces.
    let base_commit = match head.commit() {
        Some(id) if args.amend => repo.commit_info(id)?.parents.first().copied(),
        None if args.amend => bail!("nothing to amend: the current branch has no commits yet"),
        id => id,
    };
    let base = match base_commit {
        Some(id) => repo.flat_from_tree(repo.commit_tree_id(id)?)?,
        None => Default::default(),
    };
    let selection = Selection::of(ctx, &repo, args)?;
    let partial = selection.separately(&repo)?;
    let index = partial.as_ref().map_or(&repo, |partial| &partial.repo);
    let w = index.worktree_changes()?;
    // `-a` and `-i` stage tracked changes and resolve conflicts; here only in memory.
    let candidate = match &selection {
        Selection::All => repo.flat_index_with_tracked_changes(&Pathspec::all())?,
        Selection::With(spec) => repo.flat_index_with_tracked_changes(spec)?,
        Selection::Staged | Selection::Only(_) => index.flat_index()?,
    };
    let is_taken = |path: &BString| match &selection {
        Selection::All => true,
        Selection::With(spec) => spec.matches(path.as_ref()),
        Selection::Staged | Selection::Only(_) => false,
    };
    let conflicted: Vec<_> = w.conflicted.iter().filter(|p| !is_taken(p)).collect();
    let unmerged: BTreeSet<_> = conflicted.iter().copied().collect();
    let staged: Vec<_> =
        veyra_core::flat::diff(&base, &candidate).into_iter().filter(|c| !unmerged.contains(&c.path)).collect();
    let intended = only_intended(index)?;
    let mut unstaged: Vec<_> =
        unstaged_changes(&w, &intended).filter(|(_, p)| !unmerged.contains(p) && !is_taken(p)).collect();
    unstaged.sort_by(|a, b| a.1.cmp(b.1));
    // Git's rule: a staged change, or a merge with every conflict resolved, is something to commit.
    let committable = !staged.is_empty() || (merging && conflicted.is_empty());

    match &head {
        HeadState::Detached(id) => anstream::println!("HEAD detached at {}", veyra_core::short(id)),
        _ => anstream::println!("On branch {}", head.branch_short().unwrap_or("?")),
    }
    if base_commit.is_none() {
        anstream::println!("\nInitial commit\n");
    }
    if merging && conflicted.is_empty() {
        anstream::println!(
            "All conflicts fixed but you are still merging.\n  (use `veyra commit` to conclude the merge)\n"
        );
    } else if merging {
        anstream::println!(
            "You have unmerged paths.\n  (fix conflicts, `veyra add` them, then `veyra commit`; or `veyra merge --abort`)\n"
        );
    }
    if !staged.is_empty() {
        anstream::println!("Changes to be committed:\n  (use \"veyra unstage <file>...\" to unstage)");
        for c in &staged {
            anstream::println!("\t{}", ui::green(&format!("{:<12}{}", format!("{}:", status_letter(c)), c.path)));
        }
        anstream::println!();
    }
    if !conflicted.is_empty() {
        anstream::println!("Unmerged paths:\n  (use \"veyra add <file>...\" to mark resolution)");
        for p in &conflicted {
            anstream::println!("\t{}", ui::red(&format!("both modified:   {p}")));
        }
        anstream::println!();
    }
    if !unstaged.is_empty() {
        anstream::println!(
            "Changes not staged for commit:\n  (use \"veyra add <file>...\" to stage, \"veyra discard <file>...\" to discard{})",
            super::recoverable(&repo, unstaged.iter().map(|(_, p)| *p))
        );
        for (what, p) in &unstaged {
            anstream::println!("\t{}", ui::red(&format!("{what:<12}{p}")));
        }
        anstream::println!();
    }
    if !w.untracked.is_empty() {
        anstream::println!("Untracked files:\n  (use \"veyra add <file>...\" to include in what will be committed)");
        for p in &w.untracked {
            anstream::println!("\t{}", ui::red(&p.to_string()));
        }
        anstream::println!();
    }
    if committable {
        return Ok(());
    }
    if staged.is_empty() {
        anstream::println!(
            "{}",
            if !unstaged.is_empty() || !conflicted.is_empty() {
                "no changes added to commit (use \"veyra add\" and/or \"veyra commit -a\")"
            } else if !w.untracked.is_empty() {
                "nothing added to commit but untracked files present (use \"veyra add\" to track)"
            } else {
                "nothing to commit, working tree clean"
            }
        );
    }
    Err(crate::Reported.into())
}

pub fn commit(ctx: &Ctx, args: CommitArgs) -> Result<()> {
    if args.split {
        return super::ai::split_commit(ctx, args);
    }
    if args.smart && args.dry_run {
        return super::ai::smart_commit(ctx, args);
    }
    if args.dry_run {
        return commit_dry_run(ctx, &args);
    }
    let repo = ctx.repo()?;
    repo.require_identity()?;
    // (If a merge began meanwhile, it is what the commit concludes, as in Git.)
    let picking = repo.merge_head()?.is_none() && repo.pick_in_progress()?.is_some();
    let merging = repo.concluded_by_commit().is_some();
    if merging && args.amend {
        bail!("you are in the middle of a merge, cherry-pick or revert; cannot amend");
    }
    let selection = Selection::of(ctx, &repo, &args)?;
    if matches!(selection, Selection::Staged) {
        repo.refuse_conflicts("commit")?;
    }
    // Hooks and checks look at the index that is committed.
    let partial = selection.separately(&repo)?;
    let index = partial.as_ref().map_or(&repo, |partial| &partial.repo);

    // Trailers: provenance and intent links (declared, never inferred).
    let mut trailers = Vec::new();
    for t in &args.trailer {
        let (k, v) = t
            .split_once(':')
            .or_else(|| t.split_once('='))
            .with_context(|| format!("invalid trailer '{t}': expected 'Key: value'"))?;
        trailers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    if let Some(tool) = &args.assisted_by {
        trailers.push(("Assisted-by".into(), tool.clone()));
    }
    for id in &args.intent {
        let all = super::tools::load_intents(&repo)?;
        let found = veyra_intent::find(&all, id)?;
        trailers.push(("Intent".into(), found.1.id.clone()));
    }

    let log = veyra_ops::OpLog::open(&repo)?;
    let tx = log.begin(if args.amend { "amend" } else { "commit" }, &ctx.argv, false)?;
    let original_index = tx.before.view.index_tree_id()?;
    let original_conflicts = tx.before.view.index_blob.clone();
    let original_marks = repo.index_marks()?;
    // Like git's temporary index for `commit -a`: if anything below fails, the index is put back.
    let restore_index = |repo: &veyra_core::Repo| -> Result<()> {
        if let Some(saved) = &original_conflicts {
            return repo.restore_index_file(&repo.read_blob(veyra_ops::parse_id(saved)?)?);
        }
        let flat = repo.flat_from_tree(original_index)?;
        repo.write_index_with_marks(&flat, &Default::default(), &original_marks, &Default::default())
    };
    let prepared = (|| -> Result<String> {
        match &selection {
            Selection::All => _ = repo.add_tracked(&Pathspec::all())?,
            Selection::With(spec) => {
                repo.add_tracked(spec)?;
                repo.refuse_conflicts("commit")?;
            }
            Selection::Staged | Selection::Only(_) => {}
        }
        if !args.no_verify {
            index.run_hook("pre-commit", &[], None)?;
            super::tools::pre_commit_checks(index, args.allow_secrets)?;
        }
        let (message, comment) = if args.smart {
            (super::ai::propose_commit_message(ctx, index)?, None)
        } else {
            commit_message(&repo, &args)?
        };
        // prepare-commit-msg and commit-msg may rewrite the message file, like in git.
        let msg_file = repo.git_dir().join("COMMIT_EDITMSG");
        std::fs::write(&msg_file, &message)?;
        let msg_path = msg_file.to_string_lossy().into_owned();
        let is_there = |name: &str| repo.git_dir().join(name).exists();
        let source = if !args.message.is_empty() || args.file.is_some() || args.smart {
            "message"
        } else if args.amend {
            "commit"
        } else if is_there("SQUASH_MSG") {
            "squash"
        } else if merging || is_there("MERGE_MSG") {
            "merge"
        } else {
            "template"
        };
        let mut hook_args = vec![msg_path.as_str(), source];
        let head_hex = repo.head_commit_id()?.map(|h| h.to_string());
        if args.amend
            && let Some(h) = &head_hex
        {
            hook_args.push(h.as_str());
        }
        index.run_hook("prepare-commit-msg", &hook_args, None)?;
        if !args.no_verify {
            index.run_hook("commit-msg", &[msg_path.as_str()], None)?;
        }
        // A message from the editor is cleaned of the same comment lines again after the hooks.
        let message = veyra_core::commit::clean_message(&std::fs::read_to_string(&msg_file)?, comment.as_deref());
        if message.trim().is_empty() {
            bail!("aborting commit due to empty commit message");
        }
        Ok(message)
    })();
    let previous_head = repo.head_commit_id()?;
    // Whatever goes wrong, what was staged for this commit isn't afterwards.
    let undo_staging = |err: anyhow::Error| {
        if !matches!(selection, Selection::Staged) && repo.head_commit_id().is_ok_and(|head| head == previous_head) {
            let _ = restore_index(&repo);
        }
        err
    };
    let message = prepared.map_err(undo_staging)?;
    let sign = if args.gpg_sign {
        veyra_core::sign::SignMode::Always
    } else if args.no_gpg_sign {
        veyra_core::sign::SignMode::Never
    } else {
        veyra_core::sign::SignMode::Config
    };
    let request =
        CommitRequest { message, amend: args.amend, allow_empty: args.allow_empty, trailers, author: None, sign };
    let parent_tree = repo.head_tree_id()?;
    let stopped = repo.concluded_by_commit();
    let ends_series = repo.at_sequence_stop()? && repo.sequencer_todo().is_ok_and(|todo| todo.len() == 1);
    let committed = if let Some(partial) = &partial {
        partial.commit(&repo, &request)
    } else if picking {
        // Finishing a stopped cherry-pick/revert keeps the original author, like git.
        let message = veyra_core::commit::add_trailers(&request.message, &request.trailers);
        repo.continue_pick(Some(message), args.allow_empty, sign)
    } else if merging {
        repo.commit_merge(&request)
    } else {
        repo.commit(&request)
    };
    let id = committed.map_err(undo_staging)?;
    let info = repo.commit_info(id)?;
    let changes = veyra_core::flat::diff(&repo.flat_from_tree(parent_tree)?, &repo.flat_from_tree(info.tree)?);
    let summary =
        format!("{} {} {}", if args.amend { "amend" } else { "commit" }, veyra_core::short(&id), info.summary());
    // The last commit of a series was the one that stopped.
    if ends_series && let Err(err) = repo.clear_sequencer() {
        ui::warn(&format!("could not remove what is left of the series: {err:#}"));
    }
    // If this concludes a merge that had put changes aside, they come back.
    if let Err(err) = repo.end_merge_autostash(true) {
        ui::warn(&format!("the changes that --autostash had put aside could not be brought back: {err:#}"));
    }
    super::warn_lost(&tx.commit(&summary)?);
    if let Some(err) = repo.run_post_hook("post-commit", &[]) {
        ui::warn(&err);
    }
    if args.amend
        && let Some(old) = previous_head
        && let Some(err) = repo.run_post_hook_with_input("post-rewrite", &["amend"], format!("{old} {id}\n").as_bytes())
    {
        ui::warn(&err);
    }

    if partial.is_some() {
        super::report_ended(&repo, stopped, "and what else it changed is left as it is");
    }
    if ui::is_quiet() {
        // `-q`: like git, no summary after a successful commit.
        super::report_auto_resolutions(index);
        super::report_autostashes(&repo);
        return Ok(());
    }
    let branch = repo.head_label()?;
    let root = if info.parents.is_empty() { " (root-commit)" } else { "" };
    anstream::println!("[{branch}{root} {}] {}", veyra_core::short(&id), info.summary());
    super::report_auto_resolutions(index);
    let added = changes.iter().filter(|c| c.old.is_none()).count();
    let deleted = changes.iter().filter(|c| c.new.is_none()).count();
    let mut line = format!(" {} changed", plural(changes.len(), "file"));
    if added > 0 {
        line.push_str(&format!(", {added} created"));
    }
    if deleted > 0 {
        line.push_str(&format!(", {deleted} deleted"));
    }
    anstream::println!("{line}");
    super::report_autostashes(&repo);
    Ok(())
}

pub fn clean(ctx: &Ctx, force: bool, dry_run: bool, dirs: bool, paths: Vec<String>) -> Result<()> {
    let repo = ctx.repo()?;
    if !force && !dry_run && repo.config_bool("clean.requireForce").unwrap_or(true) {
        bail!(
            "refusing to clean without -f or -n (clean.requireForce)\n  hint: `veyra clean -n` shows what would go; removed files are checkpointed, so `veyra undo` restores them \
             (except those that veyra.checkpointExclude leaves out)"
        );
    }
    // As in Git, the current directory is meant without paths. With paths, everything untracked that they select goes.
    let (paths, dirs) = if paths.is_empty() { (vec![".".to_owned()], dirs) } else { (paths, true) };
    let spec = pathspec_from_here(ctx, &repo, &paths)?;
    let removed = if dry_run {
        repo.clean(&spec, dirs, true)?
    } else {
        ctx.confirm_destructive("clean")?;
        journal(ctx, &repo, "clean", true, || {
            let removed = repo.clean(&spec, dirs, false)?;
            let n = removed.len();
            Ok((removed, format!("clean {}", plural(n, "untracked file"))))
        })?
    };
    for p in &removed {
        say!("{} {p}", if dry_run { "Would remove" } else { "Removing" });
    }
    if !dry_run && !removed.is_empty() {
        super::undo_hint("the files were checkpointed first; `veyra undo` brings them back");
    }
    Ok(())
}

/// `veyra add -p`: review each hunk and stage the ones you want.
pub fn add_patch(ctx: &Ctx, paths: Vec<String>) -> Result<()> {
    use std::io::{BufRead, Write};
    use veyra_core::patch::FilePatch;

    let repo = ctx.repo()?;
    let spec = pathspec(ctx, &repo, &paths)?;
    let candidates = repo.patch_candidates(&spec)?;
    if candidates.is_empty() {
        anstream::println!("No changes.");
        return Ok(());
    }
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let mut ask = |prompt: &str| -> String {
        anstream::print!("{}", ui::cyan(prompt));
        let _ = std::io::stdout().flush();
        match lines.next() {
            Some(Ok(l)) => l.trim().to_lowercase(),
            _ => "q".into(), // end of input = quit, keeping what was chosen
        }
    };
    const HELP: &str = "y - stage this hunk\nn - do not stage this hunk\nq - quit; do not stage this hunk or any remaining ones\na - stage this hunk and all later hunks in the file\nd - do not stage this hunk or any later hunks in the file\ns - split the current hunk into smaller hunks\n? - print help\n(editing hunks is not supported yet)\n";

    let staged = journal(ctx, &repo, "add", false, || {
        let mut staged = 0usize;
        'files: for candidate in &candidates {
            let path = candidate.path().to_string();
            match candidate {
                FilePatch::Deletion { path: p } => loop {
                    anstream::println!("{}", ui::bold(&format!("deleted file: {path}")));
                    match ask("Stage deletion [y,n,q,?]? ").as_str() {
                        "y" => {
                            repo.stage_deletion(p)?;
                            staged += 1;
                            break;
                        }
                        "n" | "d" => break,
                        "q" => break 'files,
                        _ => anstream::print!("{HELP}"),
                    }
                },
                FilePatch::Whole { path: p } => loop {
                    anstream::println!("{}", ui::bold(&format!("{path}: binary or mode change")));
                    match ask("Stage the whole file [y,n,q,?]? ").as_str() {
                        "y" => {
                            repo.stage_whole(p)?;
                            staged += 1;
                            break;
                        }
                        "n" | "d" => break,
                        "q" => break 'files,
                        _ => anstream::print!("{HELP}"),
                    }
                },
                FilePatch::Text { path: p, index, worktree, hunks } => {
                    let mut queue: Vec<veyra_core::patch::Hunk> = hunks.clone();
                    let mut accepted: std::collections::HashSet<(usize, usize)> = Default::default();
                    let mut quit = false;
                    let mut i = 0;
                    while i < queue.len() {
                        let hunk = queue[i].clone();
                        anstream::println!("{}", ui::bold(&format!("diff --git a/{path} b/{path}")));
                        anstream::print!("{}", ui::colour_diff(&hunk.text));
                        let options = if hunk.can_split() { "y,n,q,a,d,s,?" } else { "y,n,q,a,d,?" };
                        match ask(&format!("({}/{}) Stage this hunk [{options}]? ", i + 1, queue.len())).as_str() {
                            "y" => {
                                accepted.extend(hunk.changes.iter().copied());
                                i += 1;
                            }
                            "n" => i += 1,
                            "a" => {
                                for h in &queue[i..] {
                                    accepted.extend(h.changes.iter().copied());
                                }
                                break;
                            }
                            "d" => break,
                            "s" if hunk.can_split() => {
                                let parts = veyra_core::patch::split(index, worktree, &hunk);
                                anstream::println!("Split into {} hunks.", parts.len());
                                queue.splice(i..=i, parts);
                            }
                            "q" => {
                                quit = true;
                                break;
                            }
                            _ => anstream::print!("{HELP}"),
                        }
                    }
                    if !accepted.is_empty() {
                        let content = veyra_core::patch::apply(index, worktree, &accepted);
                        repo.stage_content(p, content.as_bytes())?;
                        staged += accepted.len();
                    }
                    if quit {
                        break 'files;
                    }
                }
            }
        }
        Ok((staged, format!("stage {} interactively", plural(staged, "change"))))
    })?;
    anstream::println!("Staged {}.", plural(staged, "change"));
    Ok(())
}
