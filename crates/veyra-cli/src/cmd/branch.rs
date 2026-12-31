//! branch, switch, checkout, merge, reset, tag.

use anyhow::{Context, Result, bail};
use serde_json::json;
use veyra_core::checkout::{OnStopped, ResetMode, SwitchTarget};
use veyra_core::magic::is_magic;
use veyra_core::merge::{MergeHead, MergeOptions, MergeOutcome};
use veyra_core::progress::Stopped;
use veyra_core::refs::{branch_full_name, tag_full_name};
use veyra_core::worktree::{Pathspec, has_wildcards};
use veyra_core::{ObjectId, Repo};

use super::{journal, pathspec, plural};
use crate::cli::{BranchArgs, BranchCommand, TagArgs, TagCommand};
use crate::ui::{self, say};
use crate::{Ctx, Usage};

pub fn branch(ctx: &Ctx, args: BranchArgs) -> Result<()> {
    let repo = ctx.repo()?;
    if let Some(cmd) = args.command {
        return match cmd {
            BranchCommand::List { all } => list(ctx, &repo, all, true),
            BranchCommand::Create { name, start } => create(ctx, &repo, &name, start.as_deref()),
            BranchCommand::Delete { names, force } => delete(ctx, &repo, &names, force),
            BranchCommand::Rename { old, new } => rename(ctx, &repo, &old, &new),
            BranchCommand::Stale { days } => stale(ctx, &repo, days),
            BranchCommand::Cleanup { dry_run } => cleanup(ctx, &repo, dry_run),
            BranchCommand::Graph => graph(ctx, &repo),
            BranchCommand::Explain { name } => explain(ctx, &repo, name.as_deref()),
            BranchCommand::Compare { branch, base } => compare(ctx, &repo, &branch, base.as_deref()),
        };
    }
    if args.show_current {
        // An unborn branch has a symbolic HEAD but no entry in the branch list.
        let head = repo.head_state()?;
        let branch = match &head {
            veyra_core::HeadState::Branch { name, .. } => {
                Some(name.strip_prefix(b"refs/heads/").context("HEAD does not point to a branch")?)
            }
            veyra_core::HeadState::Detached(_) => None,
        };
        if ctx.json {
            ui::json(&json!({"branch": branch.map(String::from_utf8_lossy)}));
        } else if let Some(name) = branch {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            out.write_all(name)?;
            out.write_all(b"\n")?;
        }
        return Ok(());
    }
    if args.delete || args.force_delete {
        if args.names.is_empty() {
            bail!("branch name required");
        }
        return delete(ctx, &repo, &args.names, args.force_delete);
    }
    if args.rename {
        return match &args.names[..] {
            [old, new] => rename(ctx, &repo, old, new),
            [new] => {
                let old = repo
                    .head_state()?
                    .branch_short()
                    .map(str::to_owned)
                    .context("HEAD is detached; name the branch to rename")?;
                rename(ctx, &repo, &old, new)
            }
            _ => Err(Usage("usage: veyra branch -m [<old>] <new>".into()).into()),
        };
    }
    match &args.names[..] {
        [] => list(ctx, &repo, args.all, args.verbose),
        [name] => create(ctx, &repo, name, None),
        [name, start] => create(ctx, &repo, name, Some(start)),
        [_, _, extra, ..] => Err(unexpected(extra, "usage: veyra branch <new> [<start>]")),
    }
}

fn list(ctx: &Ctx, repo: &Repo, all: bool, verbose: bool) -> Result<()> {
    let branches = repo.branches(all)?;
    if ctx.json {
        let items: Vec<_> = branches
            .iter()
            .map(|b| json!({"name": b.name, "ref": b.full_name, "target": b.target.to_string(), "current": b.is_head, "remote": b.is_remote}))
            .collect();
        ui::json(&json!(items));
        return Ok(());
    }
    if let veyra_core::HeadState::Detached(id) = repo.head_state()? {
        anstream::println!("* {}", ui::green(&format!("(HEAD detached at {})", veyra_core::short(&id))));
    }
    let width = branches.iter().map(|b| b.name.len() + if b.is_remote { 8 } else { 0 }).max().unwrap_or(0);
    for b in branches {
        let name = if b.is_remote { format!("remotes/{}", b.name) } else { b.name.clone() };
        let marker = if b.is_head { "* " } else { "  " };
        let painted = if b.is_head {
            ui::green(&name)
        } else if b.is_remote {
            ui::red(&name)
        } else {
            name.clone()
        };
        if verbose {
            let summary = repo.commit_info(b.target).map(|c| c.summary().to_owned()).unwrap_or_default();
            let pad = " ".repeat(width.saturating_sub(name.len()));
            anstream::println!("{marker}{painted}{pad} {} {summary}", ui::yellow(&veyra_core::short(&b.target)));
        } else {
            anstream::println!("{marker}{painted}");
        }
    }
    Ok(())
}

fn create(ctx: &Ctx, repo: &Repo, name: &str, start: Option<&str>) -> Result<()> {
    let full = branch_full_name(name)?;
    let target = match start {
        Some(s) => repo.rev_parse_commit(s)?,
        None => repo.head_commit_id()?.context("cannot create a branch: the current branch has no commits yet")?,
    };
    if repo.ref_target(&full)?.is_some() {
        bail!("a branch named '{name}' already exists");
    }
    journal(ctx, repo, "branch", false, || {
        repo.set_ref(&full, target, Some(None), &format!("branch: Created from {}", start.unwrap_or("HEAD")))?;
        Ok(((), format!("create branch {name} at {}", veyra_core::short(&target))))
    })?;
    say!("Created branch {} at {}", ui::green(name), veyra_core::short(&target));
    Ok(())
}

/// An argument too many.
fn unexpected(arg: &str, usage: &str) -> anyhow::Error {
    Usage(format!("unexpected argument '{arg}', so nothing was changed\n  hint: {usage}")).into()
}

/// Delete each of these, in one step. Those that can't be deleted are named, and stay.
fn delete(ctx: &Ctx, repo: &Repo, names: &[String], force: bool) -> Result<()> {
    if force {
        ctx.confirm_destructive("branch -D")?;
    }
    delete_refs(ctx, repo, "branch", names, |name| {
        let full = branch_full_name(name)?;
        let target = repo.ref_target(&full)?.with_context(|| format!("branch '{name}' not found"))?;
        if repo.head_state()?.branch_short() == Some(name) {
            bail!("cannot delete branch '{name}': it is checked out");
        }
        if let Some(used) = repo.branches_in_use()?.into_iter().find(|used| used.branch == name) {
            bail!("cannot delete branch '{name}': it is {} in {}", used.how, used.path.display());
        }
        let head = repo.head_commit_id()?;
        if !force && !head.is_some_and(|h| repo.is_ancestor(target, h).unwrap_or(false)) {
            bail!(
                "the branch '{name}' is not fully merged into HEAD\n  hint: `veyra branch -D {name}` deletes it anyway (`veyra undo` restores it)"
            );
        }
        Ok((full, target))
    })
}

/// Remove the settings of deleted branches. (Other refs have none.)
fn forget_branches<'a>(repo: &Repo, deleted: impl Iterator<Item = &'a str>) {
    for branch in deleted.filter_map(|full| full.strip_prefix("refs/heads/")) {
        if let Err(err) = repo.forget_branch(branch) {
            ui::warn(&format!("the settings of the deleted branch '{branch}' are still there: {err:#}"));
        }
    }
}

/// Delete the branches or tags that `check` finds. If it refuses some, they are named, the others are deleted, and it is a
/// failure.
fn delete_refs(
    ctx: &Ctx,
    repo: &Repo,
    kind: &str,
    names: &[String],
    check: impl Fn(&str) -> Result<(String, ObjectId)>,
) -> Result<()> {
    let mut found: Vec<(&str, String, ObjectId)> = Vec::new();
    let mut errors = Vec::new();
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            continue;
        }
        match check(name) {
            Ok((full, target)) => found.push((name, full, target)),
            Err(err) => errors.push(err),
        }
    }
    if found.is_empty()
        && errors.len() == 1
        && let Some(err) = errors.pop()
    {
        return Err(err);
    }
    if !found.is_empty() {
        journal(ctx, repo, kind, false, || {
            let summary = match &found[..] {
                [(name, full, target)] => {
                    repo.delete_ref(full, Some(*target))?;
                    format!("delete {kind} {name} (was {})", veyra_core::short(target))
                }
                _ => {
                    let edits: Vec<_> = found.iter().map(|(_, full, _)| (full.clone(), None)).collect();
                    repo.set_refs(&edits, &format!("{kind} -d"))?;
                    let names: Vec<_> = found.iter().map(|(name, ..)| *name).collect();
                    format!("delete {} {}", if kind == "tag" { "tags" } else { "branches" }, names.join(", "))
                }
            };
            forget_branches(repo, found.iter().map(|(_, full, _)| full.as_str()));
            Ok(((), summary))
        })?;
    }
    for (name, _, target) in &found {
        match kind {
            "tag" => say!("Deleted tag '{name}' (was {})", veyra_core::short(target)),
            _ => say!("Deleted {kind} {name} (was {}).", veyra_core::short(target)),
        }
    }
    if !found.is_empty() {
        super::undo_hint(if found.len() == 1 { "`veyra undo` restores it" } else { "`veyra undo` restores them" });
    }
    if errors.is_empty() {
        return Ok(());
    }
    for err in errors {
        anstream::eprintln!("{} {err:#}", ui::red("error:"));
    }
    Err(crate::Reported.into())
}

fn rename(ctx: &Ctx, repo: &Repo, old: &str, new: &str) -> Result<()> {
    let (old_full, new_full) = (branch_full_name(old)?, branch_full_name(new)?);
    journal(ctx, repo, "branch", false, || {
        repo.rename_branch(&old_full, &new_full)?;
        Ok(((), format!("rename branch {old} → {new}")))
    })?;
    say!("Renamed branch {old} → {}", ui::green(new));
    Ok(())
}

fn stale(ctx: &Ctx, repo: &Repo, days: i64) -> Result<()> {
    let now = veyra_core::time::now_seconds();
    let base_name = repo.default_branch()?;
    let base = match &base_name {
        Some(b) => repo.ref_target(&format!("refs/heads/{b}"))?,
        None => repo.head_commit_id()?,
    };
    let mut rows = Vec::new();
    for b in repo.branches(false)? {
        if Some(&b.name) == base_name.as_ref() {
            continue;
        }
        let info = repo.commit_info(b.target)?;
        let age_days = (now - info.committer_time) / 86_400;
        if age_days < days {
            continue;
        }
        let merged = base.is_some_and(|base| repo.is_ancestor(b.target, base).unwrap_or(false));
        rows.push((b.name, age_days, merged));
    }
    if ctx.json {
        ui::json(&json!(
            rows.iter()
                .map(|(n, a, m)| json!({"branch": n, "days_since_last_commit": a, "merged": m}))
                .collect::<Vec<_>>()
        ));
        return Ok(());
    }
    if rows.is_empty() {
        anstream::println!("No branches without commits for {days}+ days.");
        return Ok(());
    }
    let base_label = base_name.unwrap_or_else(|| "HEAD".into());
    anstream::println!("{}", ui::bold(&format!("STALE BRANCHES (no commits for {days}+ days)")));
    for (name, age, merged) in rows {
        anstream::println!(
            "\n{name}\n  Last commit:     {age} days ago\n  Merged into {base_label}: {}\n  Safe to delete:  {}",
            if merged { "yes" } else { "no" },
            if merged {
                ui::green("likely — `veyra branch -d` will accept it")
            } else {
                ui::yellow("needs review (unmerged work)")
            }
        );
    }
    Ok(())
}

fn resolve_switch_target(repo: &Repo, name: &str) -> Result<SwitchTarget> {
    let full = format!("refs/heads/{name}");
    if repo.ref_target(&full)?.is_some() {
        return Ok(SwitchTarget::Branch(full));
    }
    // `veyra switch feature` with only `origin/feature`: create a tracking branch like git (DWIM).
    let remotes: Vec<_> = repo
        .branches(true)?
        .into_iter()
        .filter(|b| b.is_remote && b.name.split_once('/').map(|x| x.1) == Some(name))
        .collect();
    if let [remote] = remotes.as_slice() {
        repo.set_ref(&full, remote.target, Some(None), &format!("branch: Created from {}", remote.name))?;
        let (remote_name, _) = remote.name.split_once('/').expect("checked");
        let config = repo.config_path(veyra_core::config::Scope::Local)?;
        veyra_core::config::set_in_file(&config, &format!("branch.{name}.remote"), remote_name)?;
        veyra_core::config::set_in_file(&config, &format!("branch.{name}.merge"), &full)?;
        say!("branch '{name}' set up to track '{}'", remote.name);
        return Ok(SwitchTarget::Branch(full));
    }
    bail!(
        "invalid reference: {name}\n  hint: `veyra switch -c {name}` creates it, `veyra switch --detach <commit>` checks out a commit"
    );
}

pub fn switch(ctx: &Ctx, branch: Option<String>, create: Option<String>, detach: bool, force: bool) -> Result<()> {
    go_to(ctx, branch, create, detach, force, OnStopped::Refuse)
}

/// `switch` and `checkout`. They only differ in what becomes of a merge or the like that is in progress.
fn go_to(
    ctx: &Ctx,
    branch: Option<String>,
    create: Option<String>,
    detach: bool,
    force: bool,
    stopped: OnStopped,
) -> Result<()> {
    let repo = ctx.repo()?;
    if force {
        ctx.confirm_destructive("switch --force")?;
    }
    let branch = branch.map(|name| super::dash(&repo, name)).transpose()?;
    let concluding = repo.concluded_by_commit();
    if let Some(new) = create {
        let full = branch_full_name(&new)?;
        if repo.ref_target(&full)?.is_some() {
            bail!("a branch named '{new}' already exists");
        }
        let start = match &branch {
            Some(s) => Some(repo.rev_parse_commit(s)?),
            None => repo.head_commit_id()?,
        };
        let previous = repo.head_commit_id()?;
        // On a new branch at the same commit, a merge goes on. During a rebase, only `checkout` makes one.
        let stopped = match stopped {
            OnStopped::Refuse if repo.stopped().is_some_and(Stopped::is_rebase) => stopped,
            _ if start == previous => OnStopped::GoOn,
            _ => stopped,
        };
        refuse_first(&repo, force, stopped)?;
        journal(ctx, &repo, "switch", true, || {
            if let Some(start) = start {
                repo.set_ref(
                    &full,
                    start,
                    Some(None),
                    &format!("branch: Created from {}", branch.as_deref().unwrap_or("HEAD")),
                )?;
            }
            if let Err(err) = repo.switch_with(SwitchTarget::Branch(full.clone()), force, stopped) {
                if start.is_some() && !repo.has_written_files() {
                    repo.delete_ref(&full, start)?; // Nothing is changed by a command that refuses.
                }
                return Err(err);
            }
            Ok(((), format!("create and switch to {new}")))
        })?;
        say!("Switched to a new branch '{}'", ui::green(&new));
        super::report_ended(&repo, concluding.filter(|_| !force), "but its changes are still staged");
        post_checkout(&repo, previous);
        return Ok(());
    }
    let name = branch.context("which branch? usage: veyra switch <branch> | -c <new> | --detach <commit>")?;
    let head = repo.head_state()?;
    if !detach && head.commit().is_some() && head.branch_short() == Some(name.as_str()) {
        say!("Already on '{name}'");
        return Ok(());
    }
    refuse_first(&repo, force, stopped)?;
    let target =
        if detach { SwitchTarget::Detach(repo.rev_parse_commit(&name)?) } else { resolve_switch_target(&repo, &name)? };
    let previous = repo.head_commit_id()?;
    journal(ctx, &repo, "switch", true, || {
        repo.switch_with(target.clone(), force, stopped)?;
        Ok(((), format!("switch to {name}")))
    })?;
    // (`--force` is meant to do that.)
    super::report_ended(&repo, concluding.filter(|_| !force), "but its changes are still staged");
    post_checkout(&repo, previous);
    if detach {
        say!("HEAD is now at {} (detached)", name);
    } else {
        say!("Switched to branch '{}'", ui::green(&name));
    }
    Ok(())
}

/// Refuse because of what is in progress before a branch is made. (The switch itself refuses, too.)
fn refuse_first(repo: &Repo, force: bool, stopped: OnStopped) -> Result<()> {
    match stopped {
        OnStopped::Refuse if !force => repo.refuse_while_stopped("switch branch"),
        OnStopped::End if !force => repo.refuse_conflicts("move to another commit"),
        _ => Ok(()),
    }
}

/// Run the `post-checkout` hook like git: `<previous HEAD> <new HEAD> 1` (1 = branch checkout).
fn post_checkout(repo: &Repo, previous: Option<veyra_core::ObjectId>) {
    let null = veyra_core::ObjectId::null(repo.object_hash()).to_string();
    let old = previous.map(|p| p.to_string()).unwrap_or_else(|| null.clone());
    let new = repo.head_commit_id().ok().flatten().map(|n| n.to_string()).unwrap_or(null);
    if let Some(err) = repo.run_post_hook("post-checkout", &[&old, &new, "1"]) {
        ui::warn(&err);
    }
}

/// Fail if `:/text`, which is a commit with that text in its message, also names tracked files as `:/path`.
fn refuse_commit_or_path(ctx: &Ctx, repo: &Repo, arg: &str) -> Result<()> {
    if arg.starts_with(":/")
        && let Ok(spec) = pathspec(ctx, repo, &[arg.to_owned()])
        && repo.flat_index()?.keys().any(|p| spec.matches(p.as_ref()))
    {
        bail!("'{arg}' is both a commit and a path\n  hint: put `--` before the paths, or name the commit by its id");
    }
    Ok(())
}

/// `checkout <commit> <paths>` or `checkout <paths>`, without `--`: `first` and `more` as a commit, if there
/// is one, and paths.
fn split_commit_and_paths(
    ctx: &Ctx,
    first: Option<String>,
    more: Vec<String>,
    new_branch: bool,
    after_dashes: &[String],
) -> Result<(Option<String>, Vec<String>)> {
    if new_branch || !after_dashes.is_empty() {
        bail!("unexpected argument '{}'\n  hint: paths go after `--`", more[0]);
    }
    let repo = ctx.repo()?;
    let first = super::dash(&repo, first.unwrap_or_default())?;
    if repo.rev_parse_tree(&first).is_ok() {
        refuse_commit_or_path(ctx, &repo, &first)?;
        if ctx.cwd.join(&first).symlink_metadata().is_ok() {
            bail!("'{first}' is both a commit and a file\n  hint: put `--` before the paths");
        }
        return Ok((Some(first), more));
    }
    let paths = [vec![first], more].concat();
    let index = repo.flat_index()?;
    let spec = super::pathspec(ctx, &repo, &paths)?;
    if let Some(arg) = spec.args.iter().find(|arg| !index.keys().any(|p| arg.matches(p.as_ref()))) {
        let what = if arg.text == paths[0] { "neither a commit nor a tracked file" } else { "not a tracked file" };
        bail!("'{}' is {what}, so nothing was changed", arg.text);
    }
    Ok((None, paths))
}

pub fn checkout(
    ctx: &Ctx,
    mut target: Option<String>,
    more: Vec<String>,
    new_branch: Option<String>,
    force: bool,
    mut paths: Vec<String>,
) -> Result<()> {
    if !more.is_empty() {
        (target, paths) = split_commit_and_paths(ctx, target, more, new_branch.is_some(), &paths)?;
    }
    if !paths.is_empty() {
        return match target {
            Some(commit) => super::repo::checkout_paths(ctx, &super::dash(&ctx.repo()?, commit)?, &paths, force),
            None => super::repo::restore(ctx, crate::cli::RestoreArgs { paths, ..Default::default() }),
        };
    }
    if let Some(new) = new_branch {
        return go_to(ctx, target, Some(new), false, force, OnStopped::End);
    }
    let repo = ctx.repo()?;
    let target = super::dash(&repo, target.context("usage: veyra checkout <branch> | -b <new> | -- <paths>")?)?;
    // A name no branch can have (`src/[id]/page.tsx`) is an error here; it can still be a path.
    if repo.ref_target(&format!("refs/heads/{target}")).is_ok_and(|t| t.is_some()) {
        return go_to(ctx, Some(target), None, false, force, OnStopped::End);
    }
    if repo.rev_parse_commit(&target).is_ok() {
        return go_to(ctx, Some(target), None, true, force, OnStopped::End);
    }
    // Not a branch or commit: maybe a path, like `git checkout file.txt`. (Or a wrong one: `restore` says why.)
    let index = repo.flat_index()?;
    let is_tracked = |spec: Pathspec| index.keys().any(|p| spec.matches(p.as_ref()));
    if is_magic(&target) || pathspec(ctx, &repo, std::slice::from_ref(&target)).map_or(true, is_tracked) {
        return super::repo::restore(ctx, crate::cli::RestoreArgs { paths: vec![target], ..Default::default() });
    }
    go_to(ctx, Some(target), None, false, force, OnStopped::End)
}

/// What `-s` and `-X` mean.
pub fn merge_strategy(
    strategy: Option<&str>,
    strategy_options: &[String],
) -> Result<(veyra_core::merge::Strategy, Option<veyra_core::merge::Favor>)> {
    use veyra_core::merge::{Favor, Strategy};
    let mut strategy = match strategy {
        None | Some("ort" | "recursive") => Strategy::ThreeWay,
        Some("ours") => Strategy::Ours,
        Some("subtree") => Strategy::Subtree(None),
        Some(other) => bail!("unknown merge strategy '{other}' (use ort, ours or subtree)"),
    };
    let is_ours = strategy == Strategy::Ours;
    let mut favor = None;
    for o in strategy_options {
        match o.as_str() {
            "ours" => favor = Some(Favor::Ours),
            "theirs" => favor = Some(Favor::Theirs),
            s if s.starts_with("subtree=") => strategy = Strategy::Subtree(Some(s["subtree=".len()..].to_owned())),
            "subtree" => strategy = Strategy::Subtree(None),
            other => bail!("unknown strategy option '{other}' (use ours, theirs or subtree=<dir>)"),
        }
    }
    if is_ours && !strategy_options.is_empty() {
        bail!("-s ours keeps our tree entirely; -X doesn't apply");
    }
    Ok((strategy, favor))
}

/// `merge --quit`: files and index stay as they are, and the next commit is one like any other.
pub fn merge_quit(ctx: &Ctx) -> Result<()> {
    let repo = ctx.repo()?;
    let was_merging = repo.merge_head()?.is_some();
    journal(ctx, &repo, "merge-quit", false, || {
        repo.merge_quit()?;
        Ok(((), "merge --quit".to_owned()))
    })?;
    if was_merging {
        say!("The merge is over; files and index stay as they are, and the next commit has one parent.");
        super::undo_hint("`veyra undo` goes back to the merge");
    } else {
        say!("There was no merge to quit.");
    }
    Ok(())
}

pub fn merge(
    ctx: &Ctx,
    mut revisions: Vec<String>,
    options: veyra_core::merge::MergeOptions,
    abort: bool,
    continue_: bool,
    assist: bool,
) -> Result<()> {
    let repo = ctx.repo()?;
    if abort {
        let log = veyra_ops::OpLog::open(&repo)?;
        let (op, kept) = log.abort_merge(&ctx.argv)?;
        super::warn_lost(&op);
        super::warn_kept(&kept);
        super::report_autostashes(&repo);
        say!("Merge aborted; the repository is back to its state before the merge.");
        return Ok(());
    }
    if continue_ {
        if repo.concluded_by_commit().is_none() {
            bail!("there is no merge in progress");
        }
        return super::repo::commit(
            ctx,
            crate::cli::CommitArgs {
                message: options.message.into_iter().collect(),
                no_edit: true,
                without_comments: true,
                ..Default::default()
            },
        );
    }
    if revisions.is_empty() {
        bail!("usage: veyra merge <branch>... | --abort | --continue | --quit");
    }
    if options.squash && options.message.is_some() {
        ui::warn("--squash doesn't commit, so the message isn't used");
        ui::hint("give it to `veyra commit`");
    }
    if let [name] = &mut revisions[..] {
        *name = super::dash(&repo, std::mem::take(name))?;
    }
    let heads = repo.heads_to_merge(&revisions)?;
    merge_heads(ctx, &repo, "merge", &revisions.join(", "), &heads, &options, assist)
}

/// Merge `heads`, which the command line calls `rev`, and say what that did. The `command` is `merge` or `pull`.
pub(super) fn merge_heads(
    ctx: &Ctx,
    repo: &Repo,
    command: &str,
    rev: &str,
    heads: &[MergeHead],
    options: &MergeOptions,
    assist: bool,
) -> Result<()> {
    let outcome = journal(ctx, repo, command, true, || {
        let outcome = repo.merge_with(heads, options)?;
        let what = match &outcome {
            MergeOutcome::AlreadyUpToDate => "already up to date".to_owned(),
            MergeOutcome::FastForward { to, .. } => format!("fast-forward to {}", veyra_core::short(to)),
            MergeOutcome::Merged { commit } => veyra_core::short(commit),
            MergeOutcome::Squashed => "squashed".to_owned(),
            MergeOutcome::Conflicts { paths } => format!("stopped with {}", plural(paths.len(), "conflict")),
        };
        Ok((outcome, format!("{command} {rev}: {what}")))
    })?;
    super::report_auto_resolutions(repo);
    // As in Git, the hook is told if this was `--squash`.
    let run_hook = || {
        if let Some(err) = repo.run_post_hook("post-merge", &[if options.squash { "1" } else { "0" }]) {
            ui::warn(&err);
        }
    };
    match outcome {
        MergeOutcome::AlreadyUpToDate => {
            say!("Already up to date.{}", if options.squash { " (nothing to squash)" } else { "" });
            return Ok(());
        }
        MergeOutcome::Squashed => {
            say!(
                "Squashed {rev}: the changes are staged, and HEAD stays where it is.\n\
                 `veyra commit` makes one commit of them, with a message that lists what was merged."
            );
        }
        MergeOutcome::FastForward { from, to } => say!(
            "Updating {}..{}\nFast-forward",
            from.map(|f| veyra_core::short(&f)).unwrap_or_else(|| "(unborn)".into()),
            veyra_core::short(&to)
        ),
        MergeOutcome::Merged { commit } => say!("Merge made: {}", veyra_core::short(&commit)),
        MergeOutcome::Conflicts { paths } if paths.is_empty() => {
            let back = if options.squash { "veyra undo" } else { "veyra merge --abort" };
            anstream::println!(
                "Every conflict was resolved structurally and staged for review (veyra.structuralMerge=stage).\n\
                 Check `veyra diff --staged`, then `veyra commit` (or `{back}`)."
            );
            return Ok(());
        }
        MergeOutcome::Conflicts { paths } => {
            for p in &paths {
                anstream::println!("CONFLICT (content): merge conflict in {p}");
            }
            if assist {
                super::ai::resolve(ctx, &[], false)?;
                if veyra_core::Repo::discover(&ctx.cwd)?.load_index()?.entries().iter().all(|e| e.stage_raw() == 0) {
                    anstream::println!(
                        "All conflicts are resolved; review, then `veyra commit` to conclude the merge."
                    );
                    return Ok(());
                }
            }
            // (Without a merge to conclude, there is none to abort.)
            let back = if options.squash { "`veyra undo`" } else { "`veyra merge --abort` (or `veyra undo`)" };
            anstream::println!(
                "Automatic merge failed; fix conflicts, `veyra add` them, then `veyra commit`.\n{back} returns to the state before the merge."
            );
            if options.squash {
                run_hook();
            }
            return Err(crate::Reported.into());
        }
    }
    run_hook();
    Ok(())
}

/// The arguments of `reset`: the commit, if one is given, and the paths. Without `--`, the first argument is a commit if
/// there is one of that name, and otherwise has to be a path.
fn reset_arguments(
    ctx: &Ctx,
    repo: &Repo,
    first: Option<String>,
    more: Vec<String>,
    after_dashes: Vec<String>,
) -> Result<(Option<String>, Vec<String>)> {
    if !after_dashes.is_empty() {
        if let Some(arg) = more.first() {
            bail!("unexpected argument '{arg}'\n  hint: paths go after `--`");
        }
        return Ok((first, after_dashes));
    }
    let Some(first) = first else { return Ok((None, Vec::new())) };
    // For paths, a tree is enough.
    let is_commit = match more.is_empty() {
        true => repo.rev_parse_commit(&first).is_ok(),
        false => repo.rev_parse_tree(&first).is_ok(),
    };
    if is_commit {
        if !more.is_empty() && ctx.cwd.join(&first).symlink_metadata().is_ok() {
            bail!("'{first}' is both a commit and a file\n  hint: put `--` before the paths");
        }
        return Ok((Some(first), more));
    }
    let paths = [vec![first], more].concat();
    let (spec, first) = (pathspec(ctx, repo, &paths)?, &paths[0]);
    if !is_magic(first) && !has_wildcards(first) {
        let (path, index) = (&spec.args[0], repo.load_index()?);
        let is_there =
            ctx.cwd.join(first).symlink_metadata().is_ok_and(|md| md.is_dir() || !path.is_written_as_directory());
        if !is_there
            && !index.entries().iter().any(|e| path.matches(e.path(&index)))
            && !repo.flat_head()?.keys().any(|p| path.matches(p.as_ref()))
        {
            bail!("'{first}' is neither a commit nor a path, so nothing was changed");
        }
    }
    Ok((None, paths))
}

/// `reset [<commit>] -- <paths>`: make what is staged for these paths match the commit, or HEAD.
fn reset_paths(ctx: &Ctx, repo: &Repo, commit: Option<String>, paths: &[String]) -> Result<()> {
    let spec = pathspec(ctx, repo, paths)?;
    let tree = commit.as_deref().map(|c| repo.rev_parse_tree(c)).transpose()?;
    let other = match (commit, tree) {
        (Some(commit), Some(tree)) if repo.head_tree_id()? != tree => Some(commit),
        _ => None,
    };
    let changed = journal(ctx, repo, if other.is_some() { "reset" } else { "unstage" }, false, || {
        let changed = repo.restore_staged(&spec, tree, true)?;
        let n = plural(changed.len(), "path");
        Ok((changed, if let Some(commit) = &other { format!("reset {n} to {commit}") } else { format!("unstage {n}") }))
    })?;
    for p in changed {
        match &other {
            Some(commit) => say!("Staged {p} as in {commit}"),
            None => say!("Unstaged {p}"),
        }
    }
    Ok(())
}

pub fn reset(
    ctx: &Ctx,
    soft: bool,
    hard: bool,
    target: Option<String>,
    more: Vec<String>,
    paths: Vec<String>,
) -> Result<()> {
    let repo = ctx.repo()?;
    if let Some(target) = target.as_deref().filter(|t| {
        // (After `--`, there is no doubt.)
        paths.is_empty() && !soft && !hard && repo.rev_parse_commit(t).is_ok()
    }) {
        refuse_commit_or_path(ctx, &repo, target)?;
    }
    let (target, paths) = reset_arguments(ctx, &repo, target, more, paths)?;
    if !paths.is_empty() {
        if soft || hard {
            bail!(
                "--{} is for the whole repository, not for paths, so nothing was changed\n  \
                 hint: `veyra restore --source=<commit> --staged --worktree <paths>` restores files",
                if soft { "soft" } else { "hard" }
            );
        }
        return reset_paths(ctx, &repo, target, &paths);
    }
    let mode = if soft {
        ResetMode::Soft
    } else if hard {
        ResetMode::Hard
    } else {
        ResetMode::Mixed
    };
    if mode == ResetMode::Hard {
        ctx.confirm_destructive("reset --hard")?;
    }
    // (Without commits, `reset` still takes back what is staged.)
    let commit = match target {
        None if repo.head_commit_id()?.is_none() => None,
        target => Some(repo.rev_parse_commit(target.as_deref().unwrap_or("HEAD"))?),
    };
    let to = commit.map_or_else(|| "no commits".to_owned(), |commit| veyra_core::short(&commit));
    // (With the other modes, nothing of it is left in the index.)
    let concluding = repo.concluded_by_commit().filter(|_| mode == ResetMode::Soft);
    journal(ctx, &repo, "reset", mode == ResetMode::Hard, || {
        repo.note_orig_head()?;
        repo.reset(commit, mode)?;
        Ok(((), format!("reset --{} to {to}", format!("{mode:?}").to_lowercase())))
    })?;
    match commit {
        Some(commit) => say!("HEAD is now at {to} {}", repo.commit_info(commit)?.summary()),
        None if mode == ResetMode::Soft => {}
        None => say!("Nothing is staged anymore; there are no commits yet."),
    }
    super::report_ended(&repo, concluding, "but its changes are still staged");
    if mode == ResetMode::Hard {
        super::undo_hint("local changes were checkpointed first; `veyra undo` brings them back");
    }
    Ok(())
}

pub fn tag(ctx: &Ctx, args: TagArgs) -> Result<()> {
    let repo = ctx.repo()?;
    // `-m` (repeatable, one paragraph each) or `-F <file>` (`-F -` reads standard input) gives
    // the message, cleaned like git's default `--cleanup=strip` for tags (comment lines start
    // with `core.commentChar` / `core.commentString`, `#` by default and for `auto`); either
    // makes an annotated tag.
    let tag_message = |parts: Vec<crate::cli::MessagePart>| -> Result<Option<String>> {
        if parts.is_empty() {
            return Ok(None);
        }
        super::message_from_parts(parts, Some(repo.comment_string()?.fixed()))
    };
    let delete = |names: &[String]| {
        delete_refs(ctx, &repo, "tag", names, |name| {
            let full = tag_full_name(name)?;
            let target = repo.ref_target(&full)?.with_context(|| format!("tag '{name}' not found"))?;
            Ok((full, target))
        })
    };
    let (name, target, given) = match args.command {
        Some(TagCommand::List) => (None, None, None),
        Some(TagCommand::Create { name, target, message }) => {
            let parts = crate::cli::message_parts(&["tag", "create"], message, Vec::new());
            (Some(name), target, tag_message(parts)?)
        }
        Some(TagCommand::Delete { names }) => return delete(&names),
        // (As in Git, naming none is no mistake: `tag -d $(…)`.)
        None if args.delete => return delete(&args.names),
        None => {
            if let Some(extra) = args.names.get(2) {
                return Err(unexpected(extra, "usage: veyra tag <new> [<commit>], or veyra tag -d <name>..."));
            }
            let mut names = args.names.into_iter();
            let parts = crate::cli::message_parts(&["tag"], args.message, args.file.into_iter().collect());
            (names.next(), names.next(), tag_message(parts)?)
        }
    };
    let Some(name) = name else {
        let tags = repo.tags()?;
        if ctx.json {
            ui::json(&json!(
                tags.iter().map(|(n, id)| json!({"name": n, "target": id.to_string()})).collect::<Vec<_>>()
            ));
        } else {
            for (n, _) in tags {
                anstream::println!("{n}");
            }
        }
        return Ok(());
    };
    let full = tag_full_name(&name)?;
    let target_id = repo.rev_parse_commit(target.as_deref().unwrap_or("HEAD"))?;
    let exists = repo.ref_target(&full)?;
    let sign = args.sign || repo.config_bool("tag.gpgSign").unwrap_or(false);
    // Without -m / -F, `-a` (or signing; a signed tag is always annotated) uses the tag's name.
    let message = given.or_else(|| (args.annotate || sign).then(|| format!("{name}\n")));
    if exists.is_some() && !args.force {
        bail!("tag '{name}' already exists (use --force to move it)");
    }
    journal(ctx, &repo, "tag", false, || {
        match &message {
            Some(msg) => {
                repo.require_identity()?;
                repo.create_tag(&name, target_id, msg, sign, exists.is_some())?;
            }
            None => repo.set_ref(&full, target_id, if exists.is_some() { None } else { Some(None) }, "tag")?,
        }
        Ok(((), format!("tag {name} at {}", veyra_core::short(&target_id))))
    })?;
    anstream::println!("Tagged {} as {}", veyra_core::short(&target_id), ui::green(&name));
    Ok(())
}

fn cleanup(ctx: &Ctx, repo: &Repo, dry_run: bool) -> Result<()> {
    let base_name = repo.default_branch()?.context("no default branch (main/master) to compare against")?;
    let base = repo.ref_target(&format!("refs/heads/{base_name}"))?.context("default branch vanished")?;
    let mut merged: Vec<_> = repo
        .branches(false)?
        .into_iter()
        .filter(|b| !b.is_head && b.name != base_name && repo.is_ancestor(b.target, base).unwrap_or(false))
        .collect();
    let in_use = repo.branches_in_use()?;
    merged.retain(|b| {
        let used = in_use.iter().find(|used| used.branch == b.name);
        if let Some(used) = used {
            anstream::println!("Kept {}: it is {} in {}", b.name, used.how, used.path.display());
        }
        used.is_none()
    });
    if merged.is_empty() {
        anstream::println!("No branches to delete that are merged into {base_name} and not in use.");
        return Ok(());
    }
    if dry_run {
        for b in &merged {
            anstream::println!("Would delete {} ({})", b.name, veyra_core::short(&b.target));
        }
        return Ok(());
    }
    let edits: Vec<(String, Option<veyra_core::ObjectId>)> =
        merged.iter().map(|b| (b.full_name.clone(), None)).collect();
    journal(ctx, repo, "branch", false, || {
        repo.set_refs(&edits, &format!("branch cleanup: merged into {base_name}"))?;
        forget_branches(repo, edits.iter().map(|(full, _)| full.as_str()));
        Ok(((), format!("cleanup: delete {} merged into {base_name}", plural(merged.len(), "branch"))))
    })?;
    for b in &merged {
        anstream::println!("Deleted {} (was {})", b.name, veyra_core::short(&b.target));
    }
    ui::hint("`veyra undo` restores them all");
    Ok(())
}

fn compare(ctx: &Ctx, repo: &Repo, branch: &str, base: Option<&str>) -> Result<()> {
    let a = repo.rev_parse_commit(branch)?;
    let base_label = match base {
        Some(b) => b.to_owned(),
        None => repo.head_label()?,
    };
    let b = repo.rev_parse_commit(base.unwrap_or("HEAD"))?;
    let (ahead, behind) = repo.ahead_behind(a, b)?;
    let merge_base = repo.git().merge_base(a, b).ok().flatten().map(|m| m.detach());
    let changed = match merge_base {
        Some(mb) => veyra_core::flat::diff(&repo.flat_from_commit(mb)?, &repo.flat_from_commit(a)?),
        None => Vec::new(),
    };
    if ctx.json {
        ui::json(&json!({
            "branch": branch, "base": base_label, "ahead": ahead, "behind": behind,
            "merge_base": merge_base.map(|m| m.to_string()),
            "changed_files": changed.iter().map(|c| c.path.to_string()).collect::<Vec<_>>(),
        }));
        return Ok(());
    }
    anstream::println!("{}", ui::bold(&format!("{branch} vs {base_label}")));
    anstream::println!("  Commits ahead:   {ahead}");
    anstream::println!("  Commits behind:  {behind}");
    match merge_base {
        Some(mb) => anstream::println!("  Merge base:      {}", veyra_core::short(&mb)),
        None => anstream::println!("  Merge base:      none (unrelated histories)"),
    }
    anstream::println!("  Changed files:   {} (since the merge base)", changed.len());
    for c in changed.iter().take(20) {
        anstream::println!("    {} {}", c.status_letter(), c.path);
    }
    if changed.len() > 20 {
        anstream::println!("    … and {} more", changed.len() - 20);
    }
    let advice = match (ahead, behind) {
        (0, 0) => "identical".to_owned(),
        (0, _) => format!("{branch} is behind; `veyra switch {branch} && veyra merge {base_label}` fast-forwards it"),
        (_, 0) => format!("fast-forwardable: `veyra merge {branch}` on {base_label}"),
        _ => format!("diverged: `veyra rebase {base_label}` on {branch}, or merge"),
    };
    anstream::println!("  Suggested:       {advice}");
    Ok(())
}

fn graph(ctx: &Ctx, repo: &Repo) -> Result<()> {
    let nodes = repo.branch_tree()?;
    if ctx.json {
        ui::json(&json!(nodes.iter().map(|n| json!({
            "branch": n.name, "parent": n.parent, "ahead": n.ahead, "behind": n.behind, "tip": n.tip.to_string(),
        })).collect::<Vec<_>>()));
        return Ok(());
    }
    let current = repo.head_state()?.branch_short().map(str::to_owned);
    fn render(nodes: &[veyra_core::merge::BranchNode], parent: &str, prefix: &str, current: Option<&str>) {
        let children: Vec<_> = nodes.iter().filter(|n| n.parent.as_deref() == Some(parent)).collect();
        for (i, child) in children.iter().enumerate() {
            let last = i + 1 == children.len();
            let mut stats = Vec::new();
            if child.ahead > 0 {
                stats.push(ui::green(&format!("+{}", child.ahead)));
            }
            if child.behind > 0 {
                stats.push(ui::red(&format!("-{}", child.behind)));
            }
            let name = if current == Some(child.name.as_str()) {
                ui::green(&format!("* {}", child.name))
            } else {
                child.name.clone()
            };
            let stats = if stats.is_empty() { String::new() } else { format!("  ({})", stats.join(" ")) };
            anstream::println!("{prefix}{}{name}{stats}", if last { "└── " } else { "├── " });
            let deeper = format!("{prefix}{}", if last { "    " } else { "│   " });
            render(nodes, &child.name, &deeper, current);
        }
    }
    for root in nodes.iter().filter(|n| n.parent.is_none()) {
        let name = if current.as_deref() == Some(root.name.as_str()) {
            ui::green(&format!("* {}", root.name))
        } else {
            root.name.clone()
        };
        anstream::println!("{name}");
        render(&nodes, &root.name, "", current.as_deref());
    }
    anstream::println!("\n{}", ui::dim("(+N commits ahead of / -N behind the branch it was forked from)"));
    Ok(())
}

fn explain(ctx: &Ctx, repo: &Repo, name: Option<&str>) -> Result<()> {
    let name = match name {
        Some(n) => n.to_owned(),
        None => repo.head_state()?.branch_short().map(str::to_owned).context("HEAD is detached; name a branch")?,
    };
    let tree = repo.branch_tree()?;
    let node = tree.iter().find(|n| n.name == name).with_context(|| format!("branch '{name}' not found"))?;
    let base = node.parent.clone().unwrap_or_else(|| name.clone());
    let base_tip = repo.ref_target(&format!("refs/heads/{base}"))?.context("base branch vanished")?;
    let merge_base = repo.git().merge_base(node.tip, base_tip).ok().flatten().map(|m| m.detach());
    let changed = match merge_base {
        Some(mb) => veyra_core::flat::diff(&repo.flat_from_commit(mb)?, &repo.flat_from_commit(node.tip)?),
        None => Vec::new(),
    };
    let mut areas: std::collections::BTreeMap<String, usize> = Default::default();
    for c in &changed {
        let path = c.path.to_string();
        let area = path.split('/').next().filter(|_| path.contains('/')).unwrap_or("(root)").to_owned();
        *areas.entry(area).or_default() += 1;
    }
    let conflicts =
        if node.behind > 0 && node.ahead > 0 { repo.merge_preview(base_tip, node.tip)? } else { Vec::new() };
    let suggestion = match (node.ahead, node.behind, conflicts.is_empty()) {
        (_, _, _) if node.parent.is_none() => "this is the root branch".to_owned(),
        (0, 0, _) => format!("identical to {base}; safe to delete"),
        (0, _, _) => format!("fully merged into {base} ({} behind); `veyra branch -d {name}`", node.behind),
        (_, 0, _) => format!("fast-forwardable: `veyra switch {base} && veyra merge {name}`"),
        (_, _, true) => format!("rebase onto {base} (`veyra rebase {base}`): it merges cleanly"),
        (_, _, false) => format!("rebase onto {base} and resolve {} conflict(s) first", conflicts.len()),
    };
    if ctx.json {
        ui::json(&json!({
            "branch": name, "base": base, "ahead": node.ahead, "behind": node.behind,
            "changed_files": changed.len(), "areas": areas,
            "conflicts": conflicts.iter().map(|c| c.to_string()).collect::<Vec<_>>(), "suggestion": suggestion,
        }));
        return Ok(());
    }
    anstream::println!("{} {name}\n", ui::bold("Branch:"));
    anstream::println!("Base:\n  {base}{}\n", if node.parent.is_none() { " (root)" } else { "" });
    anstream::println!("Commits ahead:\n  {}\n", node.ahead);
    anstream::println!("Commits behind:\n  {}\n", node.behind);
    anstream::println!("Changed files:\n  {}\n", changed.len());
    if !areas.is_empty() {
        anstream::println!("Areas touched:");
        for (area, n) in &areas {
            anstream::println!("  {area} ({n})");
        }
        anstream::println!();
    }
    anstream::println!("Potential conflicts with {base}:");
    if conflicts.is_empty() {
        anstream::println!(
            "  none{}\n",
            if node.behind == 0 || node.ahead == 0 { " (no divergence)" } else { " (checked with an in-memory merge)" }
        );
    } else {
        for c in &conflicts {
            anstream::println!("  {}", ui::red(&c.to_string()));
        }
        anstream::println!();
    }
    anstream::println!("Suggested action:\n  {suggestion}");
    Ok(())
}
