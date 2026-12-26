//! cherry-pick, revert, rebase.

use anyhow::{Context, Result, bail};
use veyra_core::pick::{PickKind, PickOptions, PickOutcome, RebaseOutcome};

use super::{journal, plural};
use crate::cli::SequenceArgs;
use crate::{Ctx, Reported, ui};

pub fn pick(ctx: &Ctx, kind: PickKind, args: SequenceArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let name = kind.name();
    let options = PickOptions { no_commit: args.no_commit, record_origin: args.record_origin, mainline: args.mainline };
    if args.abort {
        journal(ctx, &repo, &format!("{name}-abort"), true, || {
            repo.abort_pick()?;
            Ok(((), format!("abort {name}")))
        })?;
        anstream::println!("{name} aborted.");
        return Ok(());
    }
    if args.continue_ || args.skip {
        // A multi-commit sequence (started by Veyra or Git) keeps the rest in .git/sequencer, after the commit that
        // stopped. That is over with this step. If another commit stops, the rest is written again.
        let mut rest = repo.sequencer_todo()?;
        let start = repo.sequence_start();
        if args.skip {
            // It discards what is in the files, so there has to be a commit that stopped. (With `git cherry-pick -n`,
            // only the sequence says so.)
            let stopped = repo.pick_in_progress()?.map(|(stopped, _)| stopped);
            if stopped.or(rest.first().map(|(next, _)| *next)) != Some(kind) {
                bail!("no {name} in progress, so nothing was changed");
            }
            if stopped.is_none() && !repo.at_sequence_stop()? {
                bail!(
                    "there is nothing to skip: the commit that stopped is committed already\n  \
                     hint: `veyra {name} --continue` goes on with the rest"
                );
            }
            journal(ctx, &repo, &format!("{name}-skip"), true, || {
                let head = repo.head_commit_id()?.context("HEAD is unborn")?;
                repo.reset(head, veyra_core::checkout::ResetMode::Hard)?;
                repo.clear_pick_state()?;
                repo.clear_sequencer()?;
                Ok(((), format!("{name} --skip")))
            })?;
            anstream::println!("Skipped the stopped commit.");
        } else if repo.pick_in_progress()?.is_some() {
            let id = journal(ctx, &repo, name, false, || {
                let id = repo.continue_pick(None)?;
                repo.clear_sequencer()?;
                Ok((id, format!("{name} --continue: {}", veyra_core::short(&id))))
            })?;
            let info = repo.commit_info(id)?;
            anstream::println!("[{} {}] {}", repo.head_label()?, veyra_core::short(&id), info.summary());
            super::report_auto_resolutions(&repo);
        } else if rest.is_empty() {
            bail!("no {name} in progress");
        } else {
            // The commit that stopped was committed by hand.
            journal(ctx, &repo, name, false, || {
                repo.clear_sequencer()?;
                Ok(((), format!("{name} --continue")))
            })?;
        }
        if !rest.is_empty() {
            rest.remove(0); // the commit that stopped (now committed or skipped)
        }
        if rest.is_empty() {
            return Ok(());
        }
        let start = start.or(repo.head_commit_id()?).context("HEAD is unborn")?;
        let items: Vec<_> = rest.into_iter().map(|(k, c)| (k, c, veyra_core::short(&c))).collect();
        return run_sequence(ctx, &repo, items, &options, start);
    }
    if args.commits.is_empty() {
        bail!("usage: veyra {name} <commit>... | --continue | --skip | --abort");
    }
    let commits: Vec<_> = args.commits.iter().map(|c| repo.rev_parse_commit(c)).collect::<Result<_>>()?;
    let start = repo.head_commit_id()?.context("cannot replay onto an unborn branch")?;
    let items = args.commits.iter().zip(commits).map(|(spec, c)| (kind, c, spec.clone())).collect();
    run_sequence(ctx, &repo, items, &options, start)
}

/// Apply commits in order. On a conflict, the rest is saved in Git's sequencer format so either
/// `veyra` or `git` can `--continue`, `--skip` or `--abort`.
fn run_sequence(
    ctx: &Ctx,
    repo: &veyra_core::Repo,
    items: Vec<(PickKind, veyra_core::ObjectId, String)>,
    options: &PickOptions,
    start: veyra_core::ObjectId,
) -> Result<()> {
    if items.len() > 1 {
        repo.refuse_to_lose_replaying(items.iter().map(|(_, commit, _)| *commit))?;
    }
    for (i, (kind, commit, spec)) in items.iter().enumerate() {
        let name = kind.name();
        let outcome = journal(ctx, repo, name, true, || {
            let o = repo.pick(*kind, *commit, options)?;
            if matches!(o, PickOutcome::Conflicts(_)) && items.len() > 1 {
                let todo: Vec<_> = items[i..].iter().map(|(k, c, _)| (*k, *c)).collect();
                repo.save_sequencer(start, &todo)?;
            }
            let summary = match &o {
                PickOutcome::Committed(id) => format!("{name} {spec} → {}", veyra_core::short(id)),
                PickOutcome::Empty => format!("{name} {spec}: nothing to do"),
                PickOutcome::Applied => format!("{name} --no-commit {spec}"),
                PickOutcome::Conflicts(p) => format!("{name} {spec}: stopped with {}", plural(p.len(), "conflict")),
            };
            Ok((o, summary))
        })?;
        super::report_auto_resolutions(repo);
        match outcome {
            PickOutcome::Committed(id) => {
                let info = repo.commit_info(id)?;
                anstream::println!("[{} {}] {}", repo.head_label()?, veyra_core::short(&id), info.summary());
            }
            PickOutcome::Empty => anstream::println!("{spec}: the change is already present; nothing to commit"),
            PickOutcome::Applied => anstream::println!("Applied {spec} to the index and working tree (not committed)"),
            PickOutcome::Conflicts(paths) => {
                for p in &paths {
                    anstream::println!("CONFLICT (content): merge conflict in {p}");
                }
                if paths.is_empty() {
                    anstream::println!("Every conflict was resolved structurally and staged for review.");
                }
                let left = items.len() - i - 1;
                let rest =
                    if left > 0 { format!(" ({} still to apply)", plural(left, "commit")) } else { String::new() };
                anstream::println!(
                    "{name} of {spec} stopped{rest}. Fix the conflicts, `veyra add` them, then `veyra {name} --continue` \
                     (or `--skip` / `--abort`)."
                );
                return Err(Reported.into());
            }
        }
    }
    Ok(())
}

pub fn rebase(
    ctx: &Ctx,
    upstream: Option<String>,
    onto: Option<String>,
    interactive: bool,
    continue_: bool,
    skip: bool,
    abort: bool,
) -> Result<()> {
    let repo = ctx.repo()?;
    if abort {
        journal(ctx, &repo, "rebase-abort", true, || {
            repo.rebase_abort()?;
            Ok(((), "abort rebase".to_owned()))
        })?;
        anstream::println!("Rebase aborted; {} is back where it was.", repo.head_label()?);
        return Ok(());
    }
    let outcome = if continue_ || skip {
        journal(ctx, &repo, "rebase", true, || {
            let mut editor = super::repo::rebase_message_editor(&repo);
            let o = repo.rebase_continue(skip, &mut editor)?;
            Ok((o.clone(), describe(&o)))
        })?
    } else {
        let upstream_spec = match upstream {
            Some(u) => u,
            None => {
                let branch = repo
                    .head_state()?
                    .branch_short()
                    .map(str::to_owned)
                    .context("HEAD is detached; name the upstream")?;
                let remote = repo.config_get(&format!("branch.{branch}.remote"));
                let merge = repo.config_get(&format!("branch.{branch}.merge"));
                match (remote, merge) {
                    (Some(r), Some(m)) => format!("refs/remotes/{r}/{}", m.trim_start_matches("refs/heads/")),
                    _ => {
                        bail!("there is no upstream for '{branch}'; say what to rebase onto, e.g. `veyra rebase main`")
                    }
                }
            }
        };
        let upstream_id = repo.rev_parse_commit(&upstream_spec)?;
        let onto_id = onto.as_deref().map(|o| repo.rev_parse_commit(o)).transpose()?;
        // Like git, the pre-rebase hook can veto the rebase before anything changes.
        repo.run_hook("pre-rebase", &[&upstream_spec], None)?;
        let plan = if interactive { Some(edit_todo(&repo, upstream_id)?) } else { None };
        if plan.as_ref().is_some_and(Vec::is_empty) {
            anstream::println!("Nothing to do: the todo list is empty.");
            return Ok(());
        }
        journal(ctx, &repo, "rebase", true, || {
            let mut editor = super::repo::rebase_message_editor(&repo);
            let o = repo.rebase(upstream_id, onto_id, plan.clone(), &mut editor)?;
            Ok((o.clone(), describe(&o)))
        })?
    };
    super::report_auto_resolutions(&repo);
    match outcome {
        RebaseOutcome::UpToDate => anstream::println!("Current branch {} is up to date.", repo.head_label()?),
        RebaseOutcome::Done { head, picked, skipped } => {
            let mut line =
                format!("Successfully rebased {} ({} replayed", repo.head_label()?, plural(picked, "commit"));
            if skipped > 0 {
                line.push_str(&format!(", {skipped} already upstream"));
            }
            line.push_str(&format!(") — now at {}", veyra_core::short(&head)));
            anstream::println!("{line}");
            ui::hint("`veyra undo` puts the branch back exactly as it was");
        }
        RebaseOutcome::Edit { commit, remaining } => {
            let info = repo.commit_info(repo.head_commit_id()?.unwrap_or(commit))?;
            anstream::println!("Stopped at {} {}", veyra_core::short(&commit), info.summary());
            anstream::println!(
                "Amend it now (`veyra commit --amend`), then `veyra rebase --continue` ({} left).",
                plural(remaining, "commit")
            );
        }
        RebaseOutcome::Break { at, remaining } => {
            anstream::println!(
                "Stopped at {} (break). `veyra rebase --continue` resumes ({} left).",
                veyra_core::short(&at),
                plural(remaining, "step")
            );
        }
        RebaseOutcome::ExecFailed { command, error, remaining } => {
            anstream::println!("{error}");
            anstream::println!(
                "The rebase stopped after `{command}`. Fix things (amend if needed), then `veyra rebase --continue` ({} left).",
                plural(remaining, "step")
            );
            return Err(Reported.into());
        }
        RebaseOutcome::Stopped { commit, paths, remaining } => {
            let info = repo.commit_info(commit)?;
            anstream::println!("Could not apply {} {}", veyra_core::short(&commit), info.summary());
            for p in &paths {
                anstream::println!("CONFLICT (content): merge conflict in {p}");
            }
            if paths.is_empty() {
                anstream::println!("Every conflict was resolved structurally and staged for review.");
            }
            anstream::println!(
                "Resolve, `veyra add` the files, then `veyra rebase --continue` ({} left). \
                 `veyra rebase --skip` drops this commit; `veyra rebase --abort` returns to where you started.",
                plural(remaining, "commit")
            );
            return Err(Reported.into());
        }
    }
    Ok(())
}

fn describe(o: &RebaseOutcome) -> String {
    match o {
        RebaseOutcome::UpToDate => "rebase: up to date".into(),
        RebaseOutcome::Done { head, picked, .. } => {
            format!("rebase: {picked} commit(s) replayed, now at {}", veyra_core::short(head))
        }
        RebaseOutcome::Stopped { commit, .. } => format!("rebase: stopped at {}", veyra_core::short(commit)),
        RebaseOutcome::Edit { commit, .. } => format!("rebase: stopped to edit {}", veyra_core::short(commit)),
        RebaseOutcome::Break { at, .. } => format!("rebase: break at {}", veyra_core::short(at)),
        RebaseOutcome::ExecFailed { command, .. } => format!("rebase: exec failed: {command}"),
    }
}

/// The help below a todo list; each `#` is replaced by the configured comment string.
const TODO_HELP: &str = "
# Commands:
# p, pick <commit>   = use commit
# r, reword <commit> = use commit, but edit the commit message
# e, edit <commit>   = use commit, but stop for amending
# s, squash <commit> = use commit, but meld into previous commit
# f, fixup <commit>  = like \"squash\", but keep only the previous commit's message
# d, drop <commit>   = remove commit
# x, exec <command>  = run command (the rest of the line) using shell
# b, break           = stop here (continue rebase later with 'veyra rebase --continue')
#
# Lines can be re-ordered; they are executed from top to bottom.
# Removing every line aborts the rebase. `veyra undo` reverts a finished rebase.
";

/// Write the todo list, let the user edit it in the sequence editor, and parse it.
fn edit_todo(repo: &veyra_core::Repo, upstream: veyra_core::ObjectId) -> Result<Vec<veyra_core::pick::RebaseStep>> {
    let commits = repo.commits_to_replay(upstream)?;
    let mut text = String::new();
    for c in &commits {
        text.push_str(&format!("pick {} {}\n", veyra_core::short(c), repo.commit_info(*c)?.summary()));
    }
    let path = repo.veyra_dir().join("rebase-todo");
    std::fs::create_dir_all(repo.veyra_dir())?;
    // Like git, comments in the todo list start with the comment string (`#` for `auto`).
    let comment = repo.comment_string()?;
    let help = format!("\n# Rebase {} commits onto {}{TODO_HELP}", commits.len(), veyra_core::short(&upstream));
    let help: String = help
        .split_inclusive('\n')
        .map(|line| match line.strip_prefix('#') {
            Some(rest) => format!("{}{rest}", comment.fixed()),
            None => line.to_owned(),
        })
        .collect();
    let edited = crate::editor::edit_text(&crate::editor::sequence_editor(repo), &path, &text, &help)?;
    let _ = std::fs::remove_file(&path);
    veyra_core::pick::parse_todo(repo, &edited)
}
