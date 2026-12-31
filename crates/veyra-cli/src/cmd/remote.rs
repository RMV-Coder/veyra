//! remote, fetch, push, sync.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use veyra_core::Repo;
use veyra_core::fetch::{FetchRequest, FetchSummary};
use veyra_core::merge::FastForward;
use veyra_core::pick::RebaseOptions;
use veyra_core::push::{Expected, Lease, PushOptions, PushOutcome, PushSpec, RefResult, RefStatus};

use super::journal;
use super::repo::quoted;
use crate::Ctx;
use crate::cli::{FetchArgs, PushArgs, RemoteArgs, RemoteCommand};
use crate::ui::{self, say};

pub fn remote(ctx: &Ctx, args: RemoteArgs) -> Result<()> {
    let repo = ctx.repo()?;
    match args.command {
        Some(RemoteCommand::Add { name, url }) => {
            journal(ctx, &repo, "remote", false, || {
                repo.remote_add(&name, &url)?;
                Ok(((), format!("add remote {name}")))
            })?;
            anstream::println!("Added remote '{name}' → {}", veyra_core::remote::without_login(&url));
        }
        Some(RemoteCommand::Remove { name }) => {
            journal(ctx, &repo, "remote", false, || {
                repo.remote_remove(&name)?;
                Ok(((), format!("remove remote {name}")))
            })?;
            anstream::println!("Removed remote '{name}'");
        }
        Some(RemoteCommand::List { verbose }) => list(ctx, &repo, verbose)?,
        Some(RemoteCommand::Refs { remote, heads, tags }) => return super::gitx::ls_remote(ctx, remote, heads, tags),
        None => list(ctx, &repo, args.verbose)?,
    }
    Ok(())
}

fn list(ctx: &Ctx, repo: &Repo, verbose: bool) -> Result<()> {
    let remotes = repo.remotes()?;
    if ctx.json {
        ui::json(&json!(
            remotes
                .iter()
                .map(|r| json!({"name": r.name, "fetch": r.fetch_url, "push": r.push_url}))
                .collect::<Vec<_>>()
        ));
        return Ok(());
    }
    for r in remotes {
        if verbose {
            anstream::println!("{}\t{} (fetch)", r.name, r.fetch_url.as_deref().unwrap_or(""));
            anstream::println!("{}\t{} (push)", r.name, r.push_url.as_deref().unwrap_or(""));
        } else {
            anstream::println!("{}", r.name);
        }
    }
    Ok(())
}

pub fn fetch(ctx: &Ctx, args: FetchArgs) -> Result<()> {
    fetch_and_report(ctx, &ctx.repo()?, &args).map(drop)
}

/// Fetch, and say what that did. It is an error if a ref could not be updated.
pub(super) fn fetch_and_report(ctx: &Ctx, repo: &Repo, args: &FetchArgs) -> Result<FetchSummary> {
    use veyra_core::remote::Depth;
    let depth = match (args.depth, args.unshallow) {
        (Some(n), _) => Depth::Last(n),
        (None, true) => Depth::Unshallow,
        (None, false) => Depth::Unchanged,
    };
    let prune = (args.prune || args.no_prune).then_some(args.prune);
    let confirm = |refs: &[String]| {
        let refs: Vec<&str> = refs.iter().map(|name| veyra_core::refs::shorten(name)).collect();
        ctx.confirm(
            &format!("this fetch, which deletes or overwrites {},", refs.join(", ")),
            "(nothing was updated; afterwards, `veyra undo` could still bring them back)",
        )
    };
    let request =
        FetchRequest { remote: args.remote.as_deref(), specs: &args.refspecs, depth, prune, confirm: Some(&confirm) };
    let summary = journal(ctx, repo, "fetch", false, || {
        let s = repo.fetch_request(&request)?;
        let mut text = format!("fetch {}: {} ref(s) updated", s.remote, s.updated_refs.len());
        if !s.pruned.is_empty() {
            text += &format!(", {} deleted", s.pruned.len());
        }
        Ok((s, text))
    })?;
    report_fetch(&summary)?;
    Ok(summary)
}

fn report_fetch(summary: &FetchSummary) -> Result<()> {
    use veyra_core::refs::shorten;
    let mut lines: Vec<String> =
        summary.pruned.iter().map(|name| format!("  {:<12} {}", "deleted", shorten(name))).collect();
    lines.extend(summary.updated_refs.iter().map(|(name, how)| format!("  {how:<12} {}", shorten(name))));
    lines.extend(summary.only_noted.iter().map(|head| format!("  {:<12} {}", "FETCH_HEAD", head.description)));
    if !lines.is_empty() {
        say!("From {}", summary.remote);
        lines.iter().for_each(|line| say!("{line}"));
    } else if summary.rejected.is_empty() {
        say!("{}: already up to date", summary.remote);
    }

    for (name, target) in &summary.dangling {
        ui::warn(&format!("'{}' still stands for '{}', which is gone now", shorten(name), shorten(target)));
    }
    if let Some(branch) = &summary.other_default {
        ui::warn(&format!(
            "the default branch of '{0}' is '{branch}' now, but '{0}/HEAD' is another one",
            summary.remote
        ));
        ui::hint(&format!("`git remote set-head {} {branch}` changes that", quoted(&summary.remote)));
    }
    if !summary.unusable.is_empty() {
        ui::warn(&format!(
            "these refs of '{}' were left out, because no ref can have such a name here: {}",
            summary.remote,
            summary.unusable.join(", ")
        ));
    }
    for rejected in &summary.rejected {
        anstream::eprintln!("{} '{}': {}", ui::red("not updated:"), shorten(&rejected.name), rejected.reason);
        if let Some(hint) = &rejected.hint {
            ui::hint(hint);
        }
    }
    if summary.rejected.is_empty() { Ok(()) } else { Err(crate::Reported.into()) }
}

pub fn backfill(ctx: &Ctx) -> Result<()> {
    let repo = ctx.repo()?;
    if !repo.is_partial() {
        anstream::println!("This isn't a partial clone; every object is already here.");
        return Ok(());
    }
    let n = repo.backfill()?;
    anstream::println!("Downloaded {} for the current commit.", super::plural(n, "missing object"));
    Ok(())
}

/// A refspec as what to send: with the object that it means now.
fn push_spec(repo: &Repo, refspec: &str, force: bool) -> Result<PushSpec> {
    let spec = veyra_core::push::parse_refspec(repo, refspec)?;
    Ok(PushSpec { force: spec.force || force, ..spec })
}

/// What a push to `remote` sends if the command line doesn't say it: what `remote.<name>.push` says, else the current
/// `branch`, to where `push.default` says. What a push does on a remote can't be undone. So if it isn't clear what is meant,
/// this refuses, as Git does: a branch made from `origin/main` has `main` as its upstream, but may not belong there.
fn default_specs(repo: &Repo, remote: &str, branch: Option<&str>, force: bool) -> Result<Vec<PushSpec>> {
    let propose = |refspec: &str, to: &str| {
        format!("\n  hint: `veyra push {} {}` pushes to '{to}'", quoted(remote), quoted(refspec))
    };
    let by_name = match branch {
        Some(branch) => propose("HEAD", branch),
        None => propose("HEAD:refs/heads/topic", "topic"),
    };

    let setting = format!("remote.{remote}.push");
    let configured = repo.config_strings(&setting);
    if !configured.is_empty() {
        let spec = |refspec: &String| -> Result<PushSpec> {
            // (`:` is every branch that both sides have, and `^` leaves some out.)
            if refspec.contains('*') || refspec.starts_with('^') || matches!(refspec.as_str(), ":" | "+:") {
                bail!("{setting} is '{refspec}', which Veyra doesn't support, so say what to push{by_name}");
            }
            push_spec(repo, refspec, force).map_err(|err| anyhow!("{setting} is '{refspec}': {err:#}"))
        };
        return configured.iter().map(spec).collect();
    }

    let Some(branch) = branch else {
        bail!("HEAD is detached, so say what to push{by_name}");
    };
    let Some(tip) = repo.head_commit_id()? else {
        bail!("'{branch}' has no commits yet, so there is nothing to push");
    };
    let same_name = format!("refs/heads/{branch}");
    let short = |full: &str| full.strip_prefix("refs/heads/").unwrap_or(full).to_owned();
    let upstream_remote = repo.config_get(&format!("branch.{branch}.remote")).unwrap_or_default();
    let mut upstreams = repo.config_strings(&format!("branch.{branch}.merge"));
    if upstream_remote.is_empty() {
        upstreams.clear();
    }
    let default = repo.config_get("push.default").unwrap_or_else(|| "simple".into());
    let to = match default.as_str() {
        "current" => same_name,
        // Git wants an upstream first. But this can't be another branch than the one that is meant.
        "simple" | "upstream" | "tracking" if upstreams.is_empty() => same_name,
        "simple" if upstream_remote != remote || (upstreams.len() == 1 && short(&upstreams[0]) == branch) => same_name,
        "upstream" | "tracking" if upstream_remote != remote => bail!(
            "push.default is '{default}', but the upstream of '{branch}' is on '{upstream_remote}', so say where to push\
             {by_name}"
        ),
        "upstream" | "tracking" if upstreams.len() == 1 => upstreams.remove(0),
        "simple" | "upstream" | "tracking" => {
            let names: Vec<String> = upstreams.iter().map(|u| short(u)).collect();
            let others = names.iter().filter(|name| *name != branch);
            let others: String = others.map(|name| propose(&format!("HEAD:{name}"), name)).collect();
            let (what, settings) = match names.len() {
                1 => (
                    "an upstream with another name",
                    "\n  hint: `veyra config push.default current` always pushes to the same name, `upstream` to the upstream",
                ),
                _ => ("several upstreams", ""),
            };
            bail!(
                "'{branch}' has {what} ('{}' on '{remote}'), so say where to push\
                 {by_name} (-u makes that the upstream){others}{settings}",
                names.join("', '")
            )
        }
        "nothing" => bail!("push.default is 'nothing', so say what to push{by_name}"),
        "matching" => bail!("push.default is 'matching', which Veyra doesn't support, so say what to push{by_name}"),
        _ => bail!(
            "push.default is '{default}', which isn't valid\n  \
             hint: `veyra config push.default simple`, or `current`, `upstream` or `nothing` (in lower case)"
        ),
    };
    let dst = if to.starts_with("refs/") { to } else { format!("refs/heads/{to}") };
    Ok(vec![PushSpec { force, ..PushSpec::of_ref(&format!("refs/heads/{branch}"), tip, &dst) }])
}

/// The remote that `push` goes to with these arguments on this `branch`, and what it sends there.
fn what_to_push(repo: &Repo, branch: Option<&str>, args: &PushArgs) -> Result<(String, Vec<PushSpec>)> {
    let remotes = repo.remotes()?;
    let is_remote = |name: &str| remotes.iter().any(|r| r.name == name);
    // Which remote: explicit, then branch.<b>.pushRemote, remote.pushDefault, branch.<b>.remote, origin.
    let default_remote = || {
        branch
            .and_then(|b| repo.config_get(&format!("branch.{b}.pushRemote")))
            .or_else(|| repo.config_get("remote.pushDefault"))
            .or_else(|| branch.and_then(|b| repo.config_get(&format!("branch.{b}.remote"))))
            .unwrap_or_else(|| "origin".into())
    };
    if args.delete && args.refspecs.is_empty() {
        let (remote, name) = match args.remote.as_deref() {
            // The one name that is given may be the one to delete.
            Some(name) if !is_remote(name) => (default_remote(), quoted(name)),
            Some(remote) => (remote.to_owned(), "<branch>".into()),
            None => (default_remote(), "<branch>".into()),
        };
        bail!(
            "--delete needs the name of what to delete on the remote\n  hint: `veyra push {} --delete {name}`",
            quoted(&remote)
        );
    }
    let remote = args.remote.clone().unwrap_or_else(default_remote);
    if remote == "." {
        let what = match (args.remote.is_some(), branch.and_then(|branch| repo.upstream_of(branch).ok()?)) {
            (false, Some(upstream)) => {
                let upstream = veyra_core::refs::shorten(&upstream);
                format!("the upstream is '{upstream}', a branch in this repository, so there is no remote to push to")
            }
            _ => "'.' is this repository, and Veyra only pushes to a remote".into(),
        };
        let hint = match (&remotes[..], branch) {
            ([], _) => "`veyra remote add origin <url>` adds a remote to push to".into(),
            ([first, ..], Some(branch)) => {
                format!("`veyra push {} {}` pushes the branch to a remote", quoted(&first.name), quoted(branch))
            }
            ([first, ..], None) => format!("`veyra push {} <branch>` pushes to a remote", quoted(&first.name)),
        };
        bail!("{what}\n  hint: {hint}\n  hint: to update a branch here, switch to it and use `veyra merge`");
    }
    if !is_remote(&remote) {
        bail!("no such remote '{remote}'\n  hint: veyra remote add {remote} <url>");
    }

    // Which refs.
    if args.refspecs.is_empty() && !args.tags {
        let specs = default_specs(repo, &remote, branch, args.force)?;
        return Ok((remote, specs));
    }
    let mut specs = Vec::new();
    for raw in &args.refspecs {
        if args.delete && (raw.is_empty() || raw.contains(':')) {
            bail!("--delete takes the names of what to delete on the remote, not '{raw}'");
        }
        let refspec = if args.delete { format!(":{raw}") } else { raw.clone() };
        specs.push(push_spec(repo, &refspec, args.force)?);
    }
    if args.tags {
        for (name, id) in repo.tags()? {
            let full = format!("refs/tags/{name}");
            specs.push(PushSpec { force: args.force, implied: true, ..PushSpec::of_ref(&full, id, &full) });
        }
    }
    Ok((remote, specs))
}

/// In agent mode, a push that deletes or forces something needs `--yes`. This says what that is.
fn confirm_push(ctx: &Ctx, plan: &PushOutcome) -> Result<()> {
    let change = |r: &RefResult| {
        let name = match (r.dst.strip_prefix("refs/heads/"), r.dst.strip_prefix("refs/tags/")) {
            (Some(branch), _) => format!("the branch '{branch}'"),
            (_, Some(tag)) => format!("the tag '{tag}'"),
            _ => format!("'{}'", r.dst),
        };
        let old = r.old.map(|old| veyra_core::short(&old)).unwrap_or_default();
        let change = match r.status {
            RefStatus::Deleted => format!("deletes {name} ({old})"),
            RefStatus::Updated { forced: true } if r.force => format!("overwrites {name} ({old})"),
            RefStatus::Updated { .. } if r.force => format!("moves {name} ({old}) with force"),
            RefStatus::Created if r.force => format!("creates {name} with force"),
            _ => return None,
        };
        Some(change.into())
    };
    let changes: Vec<_> = plan.results.iter().filter_map(change).collect();
    if changes.is_empty() {
        return Ok(());
    }
    ctx.confirm(
        &format!("this push to '{}'", plan.remote),
        &format!(
            "`veyra undo` can't take back what a push does on a remote, and this one{}",
            veyra_core::saving::list(&changes)
        ),
    )
}

/// The pre-push hook: `<remote> <url>`, stdin lines `<local ref> <local sha> <remote ref> <remote sha>`.
fn pre_push(repo: &Repo, plan: &PushOutcome) -> Result<()> {
    let null = veyra_core::ObjectId::null(repo.object_hash());
    let mut stdin = String::new();
    for r in plan.results.iter().filter(|r| r.is_change()) {
        let local_ref = if r.new.is_some() { r.src_name.as_str() } else { "(delete)" };
        stdin.push_str(&format!("{local_ref} {} {} {}\n", r.new.unwrap_or(null), r.dst, r.old.unwrap_or(null)));
    }
    repo.run_hook("pre-push", &[&plan.remote, &plan.full_url], Some(stdin.as_bytes())).map(|_| ())
}

pub fn push(ctx: &Ctx, args: PushArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let current = repo.head_state()?.branch_short().map(str::to_owned);
    let (remote_name, specs) = what_to_push(&repo, current.as_deref(), &args)?;
    let lease = |value: &String| match value.as_str() {
        crate::cli::EVERY_REF => Ok(Lease { name: None, expected: Expected::LastFetched }),
        value => Lease::parse(&repo, value),
    };
    let options = PushOptions { leases: args.force_with_lease.iter().map(lease).collect::<Result<_>>()? };
    let plan = repo.plan_push(&remote_name, &specs, &options)?;
    for lease in &options.leases {
        if let Some(name) = lease.name.as_ref().filter(|_| !plan.outcome().results.iter().any(|r| lease.covers(&r.dst)))
        {
            ui::warn(&format!("--force-with-lease={name} protects nothing, because this doesn't push to '{name}'"));
        }
    }
    let outcome = if args.dry_run {
        // This changes nothing, so it leaves no journal entry (one would claim refs were updated).
        plan.outcome().clone()
    } else {
        confirm_push(ctx, plan.outcome())?;
        journal(ctx, &repo, "push", false, || {
            if plan.has_changes() && !args.no_verify {
                pre_push(&repo, plan.outcome())?;
            }
            let o = plan.send()?;
            let accepted = o.results.iter().filter(|r| r.is_change()).count();
            Ok((o, format!("push to {remote_name}: {accepted} ref(s) updated")))
        })?
    };

    if ctx.json {
        ui::json(&json!({
            "remote": outcome.remote, "url": outcome.url, "not_pushed_to": outcome.left_out, "dry_run": args.dry_run,
            "objects": outcome.objects_sent, "bytes": outcome.pack_bytes,
            "refs": outcome.results.iter().map(|r| json!({
                "ref": r.dst, "source": r.src_label,
                "old": r.old.map(|o| o.to_string()), "new": r.new.map(|n| n.to_string()),
                "status": format!("{:?}", r.status), "result": r.status.name(), "reason": r.status.reason(),
            })).collect::<Vec<_>>(),
            "remote_says": outcome.remote_says,
        }));
    } else {
        // With `-q`, only what went wrong.
        let shown: Vec<_> = outcome.results.iter().filter(|r| !ui::is_quiet() || !r.is_success()).collect();
        if !ui::is_quiet() || !shown.is_empty() {
            anstream::println!("To {}", outcome.url);
        }
        for r in shown {
            let dst = veyra_core::refs::shorten(&r.dst);
            let arrow = if r.src_label.is_empty() { dst.to_owned() } else { format!("{} -> {dst}", r.src_label) };
            let short = |o: Option<veyra_core::ObjectId>| o.map(|o| veyra_core::short(&o)).unwrap_or_default();
            let line = match &r.status {
                RefStatus::UpToDate if r.new.is_none() => format!(" = {:<17} {dst}", "[not there]"),
                RefStatus::UpToDate => format!(" = {:<17} {arrow}", "[up to date]"),
                RefStatus::Created if r.dst.starts_with("refs/tags/") => {
                    ui::green(&format!(" * {:<17} {arrow}", "[new tag]"))
                }
                RefStatus::Created => ui::green(&format!(" * {:<17} {arrow}", "[new branch]")),
                RefStatus::Updated { forced: false } => {
                    format!("   {:<17} {arrow}", format!("{}..{}", short(r.old), short(r.new)))
                }
                RefStatus::Updated { forced: true } => ui::yellow(&format!(
                    " + {:<17} {arrow} (forced update)",
                    format!("{}...{}", short(r.old), short(r.new))
                )),
                RefStatus::Deleted => ui::red(&format!(" - {:<17} {dst}", "[deleted]")),
                RefStatus::RejectedLocally(why) => ui::red(&format!(" ! {:<17} {arrow} ({why})", "[rejected]")),
                RefStatus::RejectedByRemote(why) => ui::red(&format!(" ! {:<17} {arrow} ({why})", "[remote rejected]")),
            };
            anstream::println!("{line}");
        }
        if args.dry_run {
            say!("{}", ui::dim("(dry run: nothing was sent)"));
        } else if outcome.objects_sent > 0 {
            say!(
                "{}",
                ui::dim(&format!(
                    "{} objects ({} as deltas), {} sent",
                    outcome.objects_sent,
                    outcome.deltas,
                    human_bytes(outcome.pack_bytes)
                ))
            );
        }
    }

    if !outcome.left_out.is_empty() {
        ui::warn(&format!(
            "'{remote_name}' has several push URLs, and Veyra only pushes to the first. Nothing goes to {}",
            outcome.left_out.join(", ")
        ));
        ui::hint("`git push` with the same arguments pushes to all of them");
    }

    if args.set_upstream && !args.dry_run {
        let config = repo.config_path(veyra_core::config::Scope::Local)?;
        for result in outcome.results.iter().filter(|r| r.is_success()) {
            let branch = |full: &str| full.strip_prefix("refs/heads/").map(str::to_owned);
            let (Some(ours), Some(theirs)) = (result.src_ref.as_deref().and_then(branch), branch(&result.dst)) else {
                continue;
            };
            veyra_core::config::set_in_file(&config, &format!("branch.{ours}.remote"), &remote_name)?;
            veyra_core::config::set_in_file(&config, &format!("branch.{ours}.merge"), &result.dst)?;
            let done = format!("branch '{ours}' set up to track '{remote_name}/{theirs}'.");
            match ctx.json {
                true if !ui::is_quiet() => anstream::eprintln!("{done}"),
                true => {}
                false => say!("{done}"),
            }
        }
    }
    if !outcome.all_succeeded() {
        if outcome.results.iter().any(|r| matches!(&r.status, RefStatus::RejectedLocally(w) if w.starts_with("non-fast-forward") || w.starts_with("fetch first"))) {
            ui::hint("the remote has commits you don't have: `veyra pull`, then push again");
        }
        if outcome.results.iter().any(|r| matches!(r.status, RefStatus::RejectedByRemote(_))) {
            for line in &outcome.remote_says {
                let line = anstream::adapter::strip_str(line).to_string();
                anstream::eprintln!("remote: {}", line.replace(|c: char| c.is_control() && c != '\t', ""));
            }
            ui::hint(&format!(
                "'{remote_name}' itself refused this. Its hooks or its rules, for a protected branch, for example, can be \
                 the reason. If `git push` can do it, please report that as a mistake in Veyra"
            ));
        }
        return Err(crate::Reported.into());
    }
    Ok(())
}

fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KiB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

/// `veyra sync`: fetch, then bring the current branch up to date with its upstream when the
/// working tree is clean — fast-forward if possible, otherwise rebase. Pushes only with --push.
pub fn sync(ctx: &Ctx, push_after: bool) -> Result<()> {
    let repo = ctx.repo()?;
    let branch = repo.head_state()?.branch_short().map(str::to_owned).context("cannot sync a detached HEAD")?;
    let remote = repo
        .config_get(&format!("branch.{branch}.remote"))
        .with_context(|| format!("'{branch}' has no upstream\n  hint: `veyra push -u` sets one"))?;
    let publish = PushArgs::default();
    if push_after && let Err(err) = what_to_push(&repo, Some(&branch), &publish) {
        bail!("{err:#}\n  hint: nothing was fetched or changed; `veyra sync` does that without pushing");
    }
    let merge = repo.config_get(&format!("branch.{branch}.merge")).unwrap_or_else(|| format!("refs/heads/{branch}"));
    let upstream_branch = merge.trim_start_matches("refs/heads/").to_owned();
    // The upstream can be a branch of this repository. Then there is nothing to fetch.
    let is_here = remote == ".";
    let (tracking, label) = match is_here {
        true => (merge.clone(), upstream_branch.clone()),
        false => (format!("refs/remotes/{remote}/{upstream_branch}"), format!("{remote}/{upstream_branch}")),
    };
    let ours = repo.head_commit_id()?.context("the branch has no commits")?;
    // (The fetch may be what makes the upstream drop commits.)
    let fork_point = match repo.config_bool("rebase.forkPoint") {
        Some(false) => None,
        _ => repo.fork_point(&tracking, ours)?,
    };
    if !is_here {
        fetch(ctx, FetchArgs { remote: Some(remote.clone()), ..Default::default() })?;
    }
    match repo.ref_target(&tracking)? {
        None => anstream::println!("{label} doesn't exist yet."),
        Some(theirs) => {
            let (ahead, behind) = repo.ahead_behind(ours, theirs)?;
            if behind == 0 {
                anstream::println!("{branch} is up to date with {label} ({ahead} ahead).");
            } else {
                let changes = repo.worktree_changes()?;
                if !changes.is_clean() || repo.flat_index()? != repo.flat_head()? {
                    bail!(
                        "{branch} is {behind} behind, but you have uncommitted changes\n  hint: commit or `veyra stash` them, then `veyra sync` again"
                    );
                }
                if ahead == 0 {
                    journal(ctx, &repo, "sync", true, || {
                        repo.merge(theirs, &label, FastForward::Only)?;
                        Ok(((), format!("sync: fast-forward to {label}")))
                    })?;
                    anstream::println!("Fast-forwarded {branch} to {label} ({}).", veyra_core::short(&theirs));
                } else {
                    let options = RebaseOptions { fork_point, ..Default::default() };
                    super::sequence::start_rebase(ctx, &repo, &label, theirs, options)?;
                }
            }
        }
    }
    if push_after {
        push(ctx, publish)?;
    }
    Ok(())
}
