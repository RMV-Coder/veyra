//! stash / shelve / unshelve.

use std::collections::BTreeSet;

use anyhow::Result;
use serde_json::json;
use veyra_core::diff::NewSide;
use veyra_core::stash::{StashApply, StashOptions};

use super::{journal, plural};
use crate::cli::{StashArgs, StashCommand};
use crate::ui::{self, say};
use crate::{Ctx, Reported};

pub fn stash(ctx: &Ctx, args: StashArgs) -> Result<()> {
    match args.command {
        Some(command) => run(ctx, command),
        None => push(ctx, args.message, args.include_untracked, args.keep_index, args.paths),
    }
}

/// Put changes away: all, or those in `paths`.
pub fn push(
    ctx: &Ctx,
    message: Option<String>,
    include_untracked: bool,
    keep_index: bool,
    paths: Vec<String>,
) -> Result<()> {
    let repo = ctx.repo()?;
    let paths = if paths.is_empty() { None } else { Some(super::pathspec(ctx, &repo, &paths)?) };
    let options = StashOptions { message: message.as_deref(), include_untracked, keep_index, paths };
    let concluding = repo.concluded_by_commit();
    let goes_on = options.paths.is_some() && concluding.is_some();
    let staged = if goes_on { repo.staged_changes()? } else { Vec::new() };
    let saved = journal(ctx, &repo, "stash", true, || {
        let saved = repo.stash_push(&options)?;
        let summary = match saved {
            Some(id) => format!("stash {}", veyra_core::short(&id)),
            None => "stash: nothing to save".into(),
        };
        Ok((saved, summary))
    })?;
    let Some(id) = saved else {
        say!("No local changes to save");
        return Ok(());
    };
    // (The changes that a merge had put aside may be on top of it.)
    let entries = repo.stash_list()?;
    let message = entries.into_iter().find(|e| e.commit == id).map(|e| e.message).unwrap_or_default();
    say!("Saved working directory and index state {message}");
    super::report_ended(&repo, concluding, "and its changes are in the stash");
    // The next commit would count the other branch as merged, without what was put away here.
    if let Some(stopped) = concluding.filter(|_| !staged.is_empty()) {
        let left: BTreeSet<_> = repo.staged_changes()?.into_iter().map(|change| change.path).collect();
        let gone: Vec<_> = staged.into_iter().map(|change| change.path).filter(|path| !left.contains(path)).collect();
        if !gone.is_empty() {
            let name = stopped.name();
            let files = veyra_core::saving::list(&gone);
            ui::warn(&format!("the {name} goes on without what was staged in these files:{files}"));
            ui::hint(&format!(
                "to have it in the {name}, `veyra stash pop --index` before you commit, or `veyra undo`"
            ));
        }
    }
    Ok(())
}

pub fn run(ctx: &Ctx, command: StashCommand) -> Result<()> {
    if let StashCommand::Push { message, include_untracked, keep_index, quiet: _, paths } = command {
        return push(ctx, message, include_untracked, keep_index, paths);
    }
    let repo = ctx.repo()?;
    match command {
        StashCommand::Push { .. } => unreachable!("done above"),
        StashCommand::List => {
            let list = repo.stash_list()?;
            if ctx.json {
                ui::json(&json!(
                    list.iter()
                        .map(|e| json!({"index": e.index, "commit": e.commit.to_string(), "message": e.message, "time": e.time}))
                        .collect::<Vec<_>>()
                ));
            } else {
                for e in list {
                    anstream::println!("{}: {}", ui::yellow(&format!("stash@{{{}}}", e.index)), e.message);
                }
            }
        }
        StashCommand::Show { entry, patch } => {
            let e = repo.stash_entry(entry.as_deref())?;
            let w = repo.commit_info(e.commit)?;
            let base = repo.flat_from_commit(w.parents[0])?;
            let changes = veyra_core::flat::diff(&base, &repo.flat_from_tree(w.tree)?);
            let diffs = repo.diff_changes(&changes, NewSide::Objects, 3)?;
            for d in &diffs {
                if patch {
                    anstream::print!("{}", ui::colour_diff(&veyra_core::diff::render(d, None)));
                } else {
                    anstream::println!(
                        " {} | {} {}",
                        d.path,
                        ui::green(&format!("+{}", d.added)),
                        ui::red(&format!("-{}", d.removed))
                    );
                }
            }
            if !patch {
                anstream::println!(" {} changed", plural(diffs.len(), "file"));
            }
        }
        StashCommand::Apply { entry, index, quiet: _ } => apply(ctx, &repo, entry, index, false)?,
        StashCommand::Pop { entry, index, quiet: _ } => apply(ctx, &repo, entry, index, true)?,
        StashCommand::Drop { entry, quiet: _ } => {
            let e = repo.stash_entry(entry.as_deref())?;
            journal(ctx, &repo, "stash-drop", false, || {
                repo.stash_drop(&e)?;
                Ok(((), format!("drop stash@{{{}}}", e.index)))
            })?;
            say!("Dropped stash@{{{}}} ({})", e.index, veyra_core::short(&e.commit));
        }
        StashCommand::Clear => {
            ctx.confirm_destructive("stash clear")?;
            let n = journal(ctx, &repo, "stash-clear", false, || {
                let n = repo.stash_clear()?;
                Ok((n, format!("clear {n} stash entries")))
            })?;
            anstream::println!("Cleared {n} stash {}.", if n == 1 { "entry" } else { "entries" });
        }
    }
    Ok(())
}

fn apply(ctx: &Ctx, repo: &veyra_core::Repo, entry: Option<String>, index: bool, pop: bool) -> Result<()> {
    let e = repo.stash_entry(entry.as_deref())?;
    let verb = if pop { "pop" } else { "apply" };
    let outcome = journal(ctx, repo, &format!("stash-{verb}"), true, || {
        let outcome = repo.stash_apply(e.commit, index)?;
        if pop && matches!(outcome, StashApply::Applied { .. }) {
            repo.stash_drop(&e)?;
        }
        Ok((outcome, format!("stash {verb} stash@{{{}}}", e.index)))
    })?;
    super::report_auto_resolutions(repo);
    match outcome {
        StashApply::Applied { paths } => {
            say!("Applied stash@{{{}}} ({}): {}", e.index, plural(paths, "path"), e.message);
            if pop {
                say!("Dropped stash@{{{}}} ({})", e.index, veyra_core::short(&e.commit));
            }
        }
        StashApply::Conflicts(paths) => {
            for p in &paths {
                anstream::println!("CONFLICT (content): merge conflict in {p}");
            }
            if index {
                anstream::eprintln!("Index was not unstashed.");
            }
            anstream::println!("The stash entry is kept. Resolve the conflicts, then `veyra stash drop` it when done.");
            return Err(Reported.into());
        }
    }
    Ok(())
}
