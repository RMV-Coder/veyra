//! cherry-pick, revert, rebase.

use anyhow::{Context, Result, bail};
use veyra_core::pick::{PickKind, PickOptions, PickOutcome, RebaseOptions, RebaseOutcome};
use veyra_core::{ObjectId, Repo};

use super::{journal, plural};
use crate::cli::{RebaseArgs, SequenceArgs};
use crate::ui::{self, say};
use crate::{Ctx, Reported, Usage};

pub fn pick(ctx: &Ctx, kind: PickKind, args: SequenceArgs) -> Result<()> {
    let name = kind.name();
    if kind == PickKind::Revert && args.record_origin {
        return Err(Usage("-x is only for `veyra cherry-pick`: a revert names its commit always".into()).into());
    }
    let repo = ctx.repo()?;
    let mut options = PickOptions {
        no_commit: args.no_commit,
        record_origin: args.record_origin,
        mainline: args.mainline,
        allow_ff: false,
        no_edit: args.no_edit,
    };
    if args.abort {
        let is_back =
            journal(ctx, &repo, &format!("{name}-abort"), true, || Ok((repo.abort_pick()?, format!("abort {name}"))))?;
        anstream::println!("{name} aborted.");
        if !is_back {
            ui::warn("HEAD has moved since it stopped, so the commits that were made stay, and files and index, too");
        }
        return Ok(());
    }
    if args.quit {
        let was_there = repo.concluded_by_commit().is_some() || repo.sequence_start().is_some();
        journal(ctx, &repo, &format!("{name}-quit"), false, || {
            repo.pick_quit()?;
            Ok(((), format!("{name} --quit")))
        })?;
        if was_there {
            anstream::println!("The {name} is over; files, index and commits stay as they are.");
            super::undo_hint("`veyra undo` goes back to it");
        } else {
            anstream::println!("There was no {name} to quit.");
        }
        return Ok(());
    }
    if args.continue_ || args.skip {
        // A multi-commit sequence (started by Veyra or Git) keeps the rest in .git/sequencer, after the commit that
        // stopped. That is over with this step. If another commit stops, the rest is written again.
        let mut rest = repo.sequencer_todo()?;
        let start = repo.sequence_start();
        let saved = repo.sequencer_options(&format!("{name} {}", if args.skip { "--skip" } else { "--continue" }))?;
        options = PickOptions {
            no_commit: options.no_commit || saved.no_commit,
            record_origin: options.record_origin || saved.record_origin,
            mainline: options.mainline.or(saved.mainline),
            allow_ff: saved.allow_ff,
            no_edit: options.no_edit || saved.no_edit,
        };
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
                repo.note_orig_head()?;
                let head = repo.head_commit_id()?.context("HEAD is unborn")?;
                repo.reset(head, veyra_core::checkout::ResetMode::Hard)?;
                repo.clear_pick_state()?;
                repo.clear_sequencer()?;
                Ok(((), format!("{name} --skip")))
            })?;
            anstream::println!("Skipped the stopped commit.");
        } else if repo.pick_in_progress()?.is_some() {
            let id = journal(ctx, &repo, name, false, || {
                let id = repo.continue_pick(None, false, Default::default())?;
                repo.clear_sequencer()?;
                Ok((id, format!("{name} --continue: {}", veyra_core::short(&id))))
            })?;
            let info = repo.commit_info(id)?;
            anstream::println!("[{} {}] {}", repo.head_label()?, veyra_core::short(&id), info.summary());
            super::report_auto_resolutions(&repo);
        } else if rest.is_empty() {
            bail!("no {name} in progress");
        } else {
            // The commit that stopped was committed by hand, or has to be: that's what `-n` means.
            repo.refuse_conflicts("continue")?;
            if repo.flat_index()? != repo.flat_head()? {
                bail!(
                    "there are staged changes, so the rest can't follow yet\n  \
                     hint: `veyra commit` them first, or leave out what stopped with `veyra {name} --skip`"
                );
            }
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
        return run_sequence(ctx, &repo, items, &options, start, true);
    }
    if args.commits.is_empty() {
        bail!("usage: veyra {name} <commit>... | --continue | --skip | --abort | --quit");
    }
    let is_series = args.commits.len() > 1;
    if is_series && repo.sequence_start().is_some() {
        bail!(
            "a series of commits is still being applied, so another one can't begin\n  \
             hint: go on with `veyra {name} --continue`, or forget the rest of it with `veyra {name} --quit`"
        );
    }
    let commit = |spec: String| -> Result<_> {
        let spec = super::dash(&repo, spec)?;
        Ok((kind, repo.rev_parse_commit(&spec)?, spec))
    };
    let items: Vec<_> = args.commits.into_iter().map(commit).collect::<Result<_>>()?;
    let start = repo.head_commit_id()?.context("cannot replay onto an unborn branch")?;
    run_sequence(ctx, &repo, items, &options, start, is_series)
}

/// Apply commits in order. If one of a series stops, the rest is saved in Git's sequencer format so either
/// `veyra` or `git` can `--continue`, `--skip` or `--abort`.
fn run_sequence(
    ctx: &Ctx,
    repo: &veyra_core::Repo,
    items: Vec<(PickKind, veyra_core::ObjectId, String)>,
    options: &PickOptions,
    start: veyra_core::ObjectId,
    is_series: bool,
) -> Result<()> {
    if items.len() > 1 {
        repo.refuse_to_lose_replaying(items.iter().map(|(_, commit, _)| *commit))?;
    }
    for (i, (kind, commit, spec)) in items.iter().enumerate() {
        let name = kind.name();
        let outcome = journal(ctx, repo, name, true, || {
            let o = repo.pick(*kind, *commit, options)?;
            if matches!(o, PickOutcome::Conflicts(_)) && is_series {
                let todo: Vec<_> = items[i..].iter().map(|(k, c, _)| (*k, *c)).collect();
                repo.save_sequencer(start, &todo, options)?;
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
                let then = match (options.no_commit, is_series) {
                    (true, false) => "`veyra commit` (or go back with `veyra undo`)".to_owned(),
                    (true, true) => {
                        format!("`veyra commit` and `veyra {name} --continue` (or `veyra {name} --skip` / `--abort`)")
                    }
                    _ => format!("`veyra {name} --continue` (or `--skip` / `--abort`)"),
                };
                anstream::println!("{name} of {spec} stopped{rest}. Fix the conflicts, `veyra add` them, then {then}.");
                return Err(Reported.into());
            }
        }
    }
    Ok(())
}

pub fn rebase(ctx: &Ctx, args: RebaseArgs) -> Result<()> {
    let repo = ctx.repo()?;
    if args.abort {
        journal(ctx, &repo, "rebase-abort", true, || {
            repo.rebase_abort()?;
            Ok(((), "abort rebase".to_owned()))
        })?;
        say!("Rebase aborted; {} is back where it was.", repo.head_label()?);
        return Ok(());
    }
    if args.quit {
        // (What Git noted may be more than Veyra can read.)
        let branch = repo.rebase_in_progress().ok().flatten().and_then(|state| state.branch);
        journal(ctx, &repo, "rebase-quit", false, || {
            repo.rebase_quit()?;
            Ok(((), "rebase --quit".to_owned()))
        })?;
        say!("The rebase is over. HEAD, index and files stay as they are.");
        if let Some(branch) = &branch {
            let branch = veyra_core::refs::shorten(branch);
            say!("HEAD is detached now, and '{branch}' is where it was before the rebase.");
        }
        super::undo_hint("`veyra undo` goes back to the rebase");
        return Ok(());
    }
    if args.continue_ || args.skip {
        let outcome = journal(ctx, &repo, "rebase", true, || {
            let mut editor = super::repo::rebase_message_editor(&repo);
            let o = repo.rebase_continue(args.skip, &mut editor)?;
            Ok((o.clone(), describe(&o)))
        })?;
        return report_rebase(&repo, outcome);
    }

    let has_default = args.upstream.is_none();
    let upstream = match args.upstream {
        Some(upstream) => super::dash(&repo, upstream)?,
        None => {
            let head = repo.head_state()?;
            let branch = head.branch_short().context("HEAD is detached; name the upstream")?;
            repo.upstream_of(branch)?.with_context(|| {
                format!("there is no upstream for '{branch}'; say what to rebase onto, e.g. `veyra rebase main`")
            })?
        }
    };
    let upstream_id = repo.rev_parse_commit(&upstream)?;
    let onto = args.onto.map(|onto| repo.rev_parse_commit(&onto)).transpose()?;
    // Commits that the upstream had once are only left out if nobody has said which commits are meant.
    let by_default = || has_default && repo.config_bool("rebase.forkPoint").unwrap_or(true);
    let fork_point = match repo.head_commit_id()? {
        Some(head) if args.fork_point || (!args.no_fork_point && by_default()) => repo.fork_point(&upstream, head)?,
        _ => None,
    };
    let by_setting = || !args.no_autostash && repo.config_bool("rebase.autoStash").unwrap_or(false);
    let mut options = RebaseOptions { onto, fork_point, plan: None, autostash: args.autostash || by_setting() };
    if args.interactive {
        // Like git, the pre-rebase hook can veto the rebase before anything changes.
        repo.run_hook("pre-rebase", &[&upstream], None)?;
        let plan = edit_todo(&repo, &upstream, upstream_id, &options)?;
        if plan.is_empty() {
            say!("Nothing to do: the todo list is empty.");
            return Ok(());
        }
        options.plan = Some(plan);
    }
    start_rebase(ctx, &repo, &upstream, upstream_id, options)
}

/// What the fork point leaves out of a rebase onto `upstream`, because that had it once and has dropped it.
fn left_out(repo: &Repo, upstream: ObjectId, options: &RebaseOptions) -> Result<Vec<ObjectId>> {
    let Some(point) = options.fork_point else { return Ok(Vec::new()) };
    let replayed = repo.commits_to_replay(&[upstream, point])?;
    Ok(repo.commits_to_replay(&[upstream])?.into_iter().filter(|id| !replayed.contains(id)).collect())
}

/// Rebase the current branch onto the commit `upstream`, which is called `name`, and say how it went.
pub(super) fn start_rebase(
    ctx: &Ctx,
    repo: &Repo,
    name: &str,
    upstream: ObjectId,
    options: RebaseOptions,
) -> Result<()> {
    if options.plan.is_none() {
        repo.run_hook("pre-rebase", &[name], None)?;
    }
    // What is left out would otherwise go unnoticed, so this is said with `-q`, too. (A todo list can have taken it in.)
    let is_taken = |id: &ObjectId| options.plan.iter().flatten().any(|step| step.commit == *id);
    let left_out: Vec<_> = left_out(repo, upstream, &options)?.into_iter().filter(|id| !is_taken(id)).collect();
    let outcome = journal(ctx, repo, "rebase", true, || {
        let mut editor = super::repo::rebase_message_editor(repo);
        let o = repo.rebase(upstream, &options, &mut editor)?;
        Ok((o.clone(), describe(&o)))
    })?;
    if !left_out.is_empty() && !matches!(outcome, RebaseOutcome::UpToDate) {
        let mut text = format!("left out, because {} had this once and dropped it:", veyra_core::refs::shorten(name));
        for id in &left_out {
            text.push_str(&format!("\n  {} {}", veyra_core::short(id), repo.commit_info(*id)?.summary()));
        }
        ui::warn(&text);
        if !ui::is_quiet() {
            ui::hint("to keep it, `veyra undo` this, and then `veyra rebase --no-fork-point`");
        }
    }
    report_rebase(repo, outcome)
}

fn report_rebase(repo: &Repo, outcome: RebaseOutcome) -> Result<()> {
    super::report_auto_resolutions(repo);
    match outcome {
        RebaseOutcome::UpToDate => say!("Current branch {} is up to date.", repo.head_label()?),
        RebaseOutcome::Done { head, picked, skipped } => {
            let mut line =
                format!("Successfully rebased {} ({} replayed", repo.head_label()?, plural(picked, "commit"));
            if skipped > 0 {
                line.push_str(&format!(", {skipped} already upstream"));
            }
            line.push_str(&format!(") — now at {}", veyra_core::short(&head)));
            say!("{line}");
            super::undo_hint("`veyra undo` puts the branch back exactly as it was");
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
fn edit_todo(
    repo: &Repo,
    name: &str,
    upstream: ObjectId,
    options: &RebaseOptions,
) -> Result<Vec<veyra_core::pick::RebaseStep>> {
    let upstreams: Vec<ObjectId> = [upstream].into_iter().chain(options.fork_point).collect();
    let commits = repo.commits_to_replay(&upstreams)?;
    let pick =
        |c: &ObjectId| anyhow::Ok(format!("pick {} {}\n", veyra_core::short(c), repo.commit_info(*c)?.summary()));
    let text = commits.iter().map(pick).collect::<Result<String>>()?;
    let mut help = String::new();
    let left_out = left_out(repo, upstream, options)?;
    if !left_out.is_empty() {
        let name = veyra_core::refs::shorten(name);
        help.push_str(&format!(
            "\n# Left out, because {name} had this once and dropped it. To keep it, remove the '#':\n"
        ));
        for c in &left_out {
            help.push_str(&format!("# {}", pick(c)?));
        }
    }
    let path = repo.veyra_dir().join("rebase-todo");
    std::fs::create_dir_all(repo.veyra_dir())?;
    // Like git, comments in the todo list start with the comment string (`#` for `auto`).
    let comment = repo.comment_string()?;
    let onto = veyra_core::short(&options.onto.unwrap_or(upstream));
    help.push_str(&format!("\n# Rebase {} commits onto {onto}{TODO_HELP}", commits.len()));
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
