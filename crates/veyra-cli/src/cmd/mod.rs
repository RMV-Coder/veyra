//! Command implementations.

mod ai;
mod analysis;
mod branch;
mod gitx;
mod history;
mod log;
mod lstree;
mod pull;
mod remote;
mod repo;
pub mod revs;
mod safety;
mod sequence;
mod serve;
mod stash;
mod tools;

use anyhow::Result;
use veyra_core::Repo;
use veyra_core::progress::Stopped;
use veyra_core::worktree::{PathReading, Pathspec};
use veyra_ops::{OpLog, StashChange};

use crate::cli::Command;
use crate::{Ctx, ui};

/// Read a message file the way git's `-F` does: `-` reads standard input.
pub fn read_message_file(file: &std::path::Path) -> Result<String> {
    use anyhow::Context;
    if file.as_os_str() == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .context("could not read the message from standard input")?;
        Ok(text)
    } else {
        std::fs::read_to_string(file).with_context(|| format!("could not read {}", file.display()))
    }
}

/// The paragraphs of a message given as `-m` / `-F` options, in command-line order: each `-m`
/// text and each file read is cleaned of surplus whitespace the same way, and one that is empty
/// after that adds nothing, as in git.
pub fn message_paragraphs(parts: Vec<crate::cli::MessagePart>) -> Result<Vec<String>> {
    let mut paragraphs = Vec::new();
    for part in parts {
        let raw = match part {
            crate::cli::MessagePart::Text(text) => text,
            crate::cli::MessagePart::File(file) => read_message_file(&file)?,
        };
        let text = veyra_core::commit::clean_message(&raw, None);
        if !text.is_empty() {
            paragraphs.push(text.trim_end_matches('\n').to_owned());
        }
    }
    Ok(paragraphs)
}

/// The message given as `-m` / `-F` options, joined into paragraphs and cleaned like git
/// (`comment`, when given, also drops the lines starting with it, as git does for tags with the
/// configured comment string). `None` if none was given.
pub fn message_from_parts(parts: Vec<crate::cli::MessagePart>, comment: Option<&str>) -> Result<Option<String>> {
    if parts.is_empty() {
        return Ok(None);
    }
    let text = message_paragraphs(parts)?.join("\n\n");
    Ok(Some(veyra_core::commit::clean_message(&text, comment)))
}

pub fn run(ctx: &Ctx, command: Command) -> Result<()> {
    use Command::*;
    ui::set_quiet(command.is_quiet());
    match command {
        Init { directory, initial_branch, object_format, quiet: _ } => {
            repo::init(ctx, directory, initial_branch, object_format)
        }
        Clone { url, directory, scope, sparse, depth, filter, quiet: _ } => {
            repo::clone(ctx, &url, directory, scope, sparse, depth, filter)
        }
        Status { short, porcelain } => {
            if let Some(version) = porcelain.as_deref().filter(|v| *v != "v1" && *v != "1") {
                anyhow::bail!("status --porcelain={version} isn't supported; use --porcelain (v1) or --json");
            }
            repo::status(ctx, short || porcelain.is_some())
        }
        Add { paths, patch: true, .. } => repo::add_patch(ctx, paths),
        Add { paths, all, update, force, intent_to_add, patch: false } => {
            repo::add(ctx, paths, all, update, force, intent_to_add)
        }
        Rm(args) => repo::rm(ctx, args),
        Mv { source, destination, force } => repo::mv(ctx, &source, &destination, force),
        Restore(args) => repo::restore(ctx, args),
        Discard { paths } => repo::restore(ctx, crate::cli::RestoreArgs { paths, ..Default::default() }),
        Unstage { paths } => repo::restore(ctx, crate::cli::RestoreArgs { paths, staged: true, ..Default::default() }),
        Commit(args) => repo::commit(ctx, args),
        Log(args) => log::log(ctx, args),
        RevList(args) => log::rev_list(ctx, args),
        Reflog(args) => log::reflog(ctx, args),
        Show(args) => log::show(ctx, args),
        Diff(args) => history::diff(ctx, args),
        Blame { file, rev, lines } => history::blame(ctx, &file, rev, lines),
        Clean { force, dry_run, d, quiet: _, paths } => repo::clean(ctx, force, dry_run, d, paths),
        Branch(args) => branch::branch(ctx, args),
        Switch { branch, create, detach, force, quiet: _ } => branch::switch(ctx, branch, create, detach, force),
        Checkout { target, more, new_branch, force, quiet: _, paths } => {
            branch::checkout(ctx, target, more, new_branch, force, paths)
        }
        Merge { command: Some(crate::cli::MergeCommand::Resolutions { command }), .. } | Rerere { command } => {
            tools::rerere(ctx, command)
        }
        Merge {
            command: None,
            revisions,
            strategy,
            strategy_option,
            ff,
            no_ff,
            ff_only,
            squash,
            no_squash: _,
            autostash,
            no_autostash,
            no_edit: _,
            message,
            file,
            abort,
            continue_,
            quit,
            assist,
            quiet: _,
        } => {
            use veyra_core::merge::{FastForward, MergeOptions};
            if quit {
                return branch::merge_quit(ctx);
            }
            // Like git, every -m and -F is a paragraph, in command-line order.
            let message = message_from_parts(crate::cli::message_parts(&["merge"], message, file), None)?;
            if message.as_deref() == Some("") {
                anyhow::bail!("empty merge message; nothing merged");
            }
            let (strategy, favor) = branch::merge_strategy(strategy.as_deref(), &strategy_option)?;
            let options = MergeOptions {
                ff: [(ff, FastForward::Allow), (no_ff, FastForward::Never), (ff_only, FastForward::Only)]
                    .into_iter()
                    .find_map(|(is_given, ff)| is_given.then_some(ff)),
                message: message.map(|message| veyra_core::commit::clean_message(&message, None)),
                strategy,
                favor,
                squash,
                autostash: (autostash || no_autostash).then_some(autostash),
            };
            branch::merge(ctx, revisions, options, abort, continue_, assist)
        }
        Reset { soft, mixed: _, hard, quiet: _, target, more, paths } => {
            branch::reset(ctx, soft, hard, target, more, paths)
        }
        Tag(args) => branch::tag(ctx, args),
        CherryPick(args) => sequence::pick(ctx, veyra_core::pick::PickKind::CherryPick, args),
        Revert(args) => sequence::pick(ctx, veyra_core::pick::PickKind::Revert, args),
        Rebase(args) => sequence::rebase(ctx, args),
        Remote(args) => remote::remote(ctx, args),
        Fetch(args) => remote::fetch(ctx, args),
        Backfill => remote::backfill(ctx),
        Pull(args) => pull::pull(ctx, args),
        Push(args) => remote::push(ctx, args),
        Sync { push } => remote::sync(ctx, push),
        Undo { op, force, dry_run, what } => safety::undo(ctx, op, force, dry_run, what),
        Redo { force } => safety::redo(ctx, force),
        Op(args) => safety::op(ctx, args.command),
        Stash(args) => stash::stash(ctx, args),
        Shelve { message, include_untracked } => stash::push(ctx, message, include_untracked, false, Vec::new()),
        Unshelve { entry } => stash::run(ctx, crate::cli::StashCommand::Pop { entry, index: false, quiet: false }),
        Checkpoint(args) => safety::checkpoint(ctx, args),
        Explain { command } => crate::explain::run(ctx, &command),
        Doctor { full } => tools::doctor(ctx, full),
        Impact(args) => analysis::impact(ctx, args),
        Serve { port, no_open } => serve::serve(ctx, port, no_open),
        Analyze(args) => analysis::analyze(ctx, args),
        Ai { command } => ai::run(ctx, command.unwrap_or(crate::cli::AiCommand::Status)),
        Verify(args) => tools::verify(ctx, args),
        Attest { command } => tools::attest(ctx, command),
        Storage { command } => tools::storage(ctx, command),
        Worktree { command } => tools::worktree(ctx, command),
        Sparse { command } => tools::sparse(ctx, command),
        Submodule { command } => tools::submodule(ctx, command.unwrap_or(crate::cli::SubmoduleCommand::Status)),
        Maintenance { command } => tools::maintenance(ctx, command),
        Security(args) => tools::security(ctx, args.command),
        Intent(args) => tools::intent(ctx, args.command),
        Config(args) => tools::config(ctx, args),
        RevParse { specs, short } => tools::rev_parse(ctx, specs, short),
        CatFile { kind, size, pretty, object } => tools::cat_file(ctx, kind, size, pretty, &object),
        HashObject { write, files } => tools::hash_object(ctx, write, files),
        LsFiles { stage } => tools::ls_files(ctx, stage),
        LsTree(args) => lstree::ls_tree(ctx, args),
        ShowRef => tools::show_ref(ctx),
        LsRemote { remote, heads, tags } => gitx::ls_remote(ctx, remote, heads, tags),
        WriteTree => gitx::write_tree(ctx),
        CommitTree { tree, parent, message } => gitx::commit_tree(ctx, &tree, &parent, &message),
        UpdateRef { delete, name, new, old, message } => gitx::update_ref(ctx, delete, &name, new, old, message),
        ForEachRef { patterns, format } => gitx::for_each_ref(ctx, &patterns, format),
        MergeBase { a, b, is_ancestor } => gitx::merge_base(ctx, &a, &b, is_ancestor),
        PackObjects { .. } => gitx::pack_objects(ctx),
        Shortlog { range, summary, numbered, email } => gitx::shortlog(ctx, range, summary, numbered, email),
        Describe { revision, tags, long, always, dirty } => gitx::describe(ctx, revision, tags, long, always, dirty),
        Grep(args) => gitx::grep(ctx, args),
        Bisect { command } => gitx::bisect(ctx, command),
        Release { command } => gitx::release(ctx, command),
        Notes { command, r#ref } => gitx::notes(ctx, command, r#ref),
        FormatPatch { range, output_directory, stdout } => gitx::format_patch(ctx, &range, output_directory, stdout),
        Apply { patches, cached, index, check, reverse } => gitx::apply(ctx, &patches, cached, index, check, reverse),
        Am { mailboxes } => gitx::am(ctx, &mailboxes),
        Archive { revision, paths, format, prefix, output } => {
            gitx::archive(ctx, revision, &paths, format, prefix, output)
        }
        Bundle { command } => gitx::bundle(ctx, command),
    }
}

/// Run `f` as a journaled operation: snapshot before, record after.
/// `f` returns the value and the one-line summary stored in the operation log.
pub(crate) fn journal<T>(
    ctx: &Ctx,
    repo: &Repo,
    kind: &str,
    touches_worktree: bool,
    f: impl FnOnce() -> Result<(T, String)>,
) -> Result<T> {
    let profile = std::env::var_os("VEYRA_PROFILE").is_some();
    let t0 = std::time::Instant::now();
    let log = OpLog::open(repo)?;
    let tx = log.begin(kind, &ctx.argv, touches_worktree)?;
    let t1 = std::time::Instant::now();
    let (value, summary) = match f() {
        Ok(done) => done,
        Err(err) => {
            // If files were changed already, `undo` has to know.
            if tx.has_written_files() {
                warn_lost(&tx.commit(&format!("{kind} (stopped by an error)"))?);
            }
            report_autostashes(repo);
            return Err(err);
        }
    };
    let t2 = std::time::Instant::now();
    warn_lost(&tx.commit(&summary)?);
    report_autostashes(repo);
    if profile {
        anstream::eprintln!(
            "[profile] journal begin {:?} · {kind} {:?} · journal commit {:?}",
            t1 - t0,
            t2 - t1,
            t2.elapsed()
        );
    }
    Ok(value)
}

/// Say where the changes are that `--autostash` had put aside, as Git does: on stderr, also with `--quiet`.
pub(crate) fn report_autostashes(repo: &Repo) {
    use veyra_core::autostash::Autostash;
    for what in repo.take_autostashes() {
        match what {
            Autostash::Created(commit) => anstream::println!("Created autostash: {}", veyra_core::short(&commit)),
            Autostash::Applied => anstream::eprintln!("Applied autostash."),
            Autostash::Conflicts(paths) => {
                in_the_stash("Applying autostash resulted in conflicts.");
                ui::hint(&format!("these files have conflict markers now:{}", veyra_core::saving::list(&paths)));
            }
            Autostash::Refused(why) => {
                in_the_stash("Applying autostash resulted in conflicts.");
                ui::hint(&format!("no file was changed: {why}"));
            }
            Autostash::Stored => in_the_stash("Autostash exists; creating a new stash entry."),
            Autostash::NotStored { commit, why } => {
                ui::warn(&format!(
                    "the changes that --autostash had put aside are only in the commit {commit}, because the stash list \
                     can't be written: {why}"
                ));
                ui::hint(&format!("`git stash store {commit}` puts them into the list"));
            }
            Autostash::Missing(id) => {
                ui::warn(&format!("there is no autostash to apply: '{id}' is not a stash commit"))
            }
        }
    }
}

fn in_the_stash(what: &str) {
    anstream::eprintln!(
        "{what}\nYour changes are safe in the stash.\nYou can run \"veyra stash pop\" or \"veyra stash drop\" at any time."
    );
}

/// Say so if the command ended the merge, cherry-pick or revert `before`, which the next commit would have concluded.
/// `changes` says where its changes are now.
pub(crate) fn report_ended(repo: &Repo, before: Option<Stopped>, changes: &str) {
    if let Some(ended) = before.filter(|_| repo.concluded_by_commit().is_none()) {
        ui::warn(&format!("the {} is over, {changes}", ended.name()));
        ui::hint("`veyra undo` goes back to it");
    }
}

/// Did the command overwrite or delete files that `veyra undo` can't bring back?
static LOST_FILES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Name the files that `op` overwrote or deleted without saving them.
pub(crate) fn warn_lost(op: &veyra_ops::Operation) {
    if op.before.lost.is_empty() {
        return;
    }
    LOST_FILES.store(true, std::sync::atomic::Ordering::Relaxed);
    ui::warn(&format!(
        "`veyra undo` can't restore what was in these files, because {}:{}",
        veyra_core::saving::WHY_NOT,
        list(&op.before.lost)
    ));
}

/// Name the files whose content from then couldn't be restored.
pub(crate) fn warn_not_restored(paths: &[String]) {
    if !paths.is_empty() {
        ui::warn(&format!("what was in these files then wasn't saved, so it can't be restored:{}", list(paths)));
    }
}

pub(crate) fn warn_kept(paths: &[String]) {
    if !paths.is_empty() {
        ui::warn(&format!(
            "these files weren't recorded, but may have been there then (ignored files, for example), so they were kept:{}",
            list(paths)
        ));
    }
}

/// Say which stash entries undo, redo or restore made or kept, because the changes are nowhere else.
pub(crate) fn warn_stashes(stashes: &[(StashChange, String)]) {
    let kept: Vec<String> =
        stashes.iter().filter(|(change, _)| *change == StashChange::Kept).map(|(_, message)| message.clone()).collect();
    if !kept.is_empty() {
        ui::warn(&format!(
            "these stash entries stay, because their changes aren't in the files and don't fit there:{}",
            list(&kept)
        ));
    }
    if stashes.iter().any(|(change, _)| *change == StashChange::New) {
        ui::warn("what --autostash had put aside goes into the stash list, because it would be nowhere else");
        ui::hint("`veyra stash pop` applies it");
    }
}

fn list(paths: &[String]) -> String {
    veyra_core::saving::list(&paths.iter().map(|p| p.as_str().into()).collect::<Vec<_>>())
}

/// After something that went well: a hint that `veyra undo` brings everything back, if that is so.
pub(crate) fn undo_hint(text: &str) {
    if !ui::is_quiet() && !LOST_FILES.load(std::sync::atomic::Ordering::Relaxed) {
        ui::hint(text);
    }
}

/// What to say about `veyra undo` next to the command that discards the changes of the files `paths`.
pub(crate) fn recoverable<'p>(repo: &Repo, mut paths: impl Iterator<Item = &'p veyra_core::BString>) -> &'static str {
    let options = veyra_ops::Settings::from_repo(repo).snapshot;
    if paths.any(|p| options.excludes(p.as_ref())) { "" } else { " — recoverable with `veyra undo`" }
}

/// For read-only commands: take a checkpoint if `veyra.autoCheckpoint` is enabled.
pub(crate) fn maybe_auto_checkpoint(ctx: &Ctx, repo: &Repo) {
    if let Ok(log) = OpLog::open(repo)
        && let Err(err) = log.auto_checkpoint(&ctx.argv)
    {
        ui::warn(&format!("automatic checkpoint failed: {err}"));
    }
}

/// Paths given on the command line, as a pathspec relative to the current directory. If there are only exclusions,
/// they are taken from the whole repository.
pub(crate) fn pathspec(ctx: &Ctx, repo: &Repo, paths: &[String]) -> Result<Pathspec> {
    Pathspec::new(repo, &ctx.cwd, paths)
}

/// [`pathspec`] for the commands where Git takes exclusions alone from the current directory: `rm`, `clean`, `grep`.
pub(crate) fn pathspec_from_here(ctx: &Ctx, repo: &Repo, paths: &[String]) -> Result<Pathspec> {
    Pathspec::read(repo, &ctx.cwd, paths, PathReading { from_here: true, ..Default::default() })
}

/// `path`, which is from the top of the repository, as it is written in its directory `dir`.
pub(crate) fn path_from(dir: &str, path: &str) -> String {
    let dirs: Vec<&str> = dir.split('/').filter(|name| !name.is_empty()).collect();
    let above = path.split('/').count() - 1;
    let common = path.split('/').take(above).zip(&dirs).take_while(|(a, b)| a == *b).count();
    let rest: Vec<&str> = path.split('/').skip(common).collect();
    "../".repeat(dirs.len() - common) + &rest.join("/")
}

/// `name`, or for `-`, the branch or commit that was checked out before.
pub(crate) fn dash(repo: &Repo, name: String) -> Result<String> {
    if name == "-" { repo.previous_checkout() } else { Ok(name) }
}

/// The paths to work on: those on the command line, or those in the file given with `--pathspec-from-file`.
pub(crate) fn given_paths(
    ctx: &Ctx,
    paths: Vec<String>,
    from_file: Option<&std::path::Path>,
    nul: bool,
) -> Result<Vec<String>> {
    let paths = match from_file {
        Some(file) => read_path_list(ctx, file, nul)?,
        // (clap doesn't check this if there are paths, which conflict with the option that is missing.)
        None if nul => anyhow::bail!("--pathspec-file-nul requires --pathspec-from-file"),
        None => paths,
    };
    if paths.is_empty() {
        anyhow::bail!("no paths given: which files are meant?");
    }
    Ok(paths)
}

/// The paths that `--pathspec-from-file` gives. `-` reads standard input.
fn read_path_list(ctx: &Ctx, file: &std::path::Path, nul: bool) -> Result<Vec<String>> {
    use anyhow::Context;
    let data = if file.as_os_str() == "-" {
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut data)
            .context("could not read the paths from standard input")?;
        data
    } else {
        std::fs::read(ctx.cwd.join(file)).with_context(|| format!("could not read {}", file.display()))?
    };
    veyra_core::worktree::parse_path_list(&data, nul)
}

/// Tell the user about conflicts Veyra resolved or recorded automatically (never silently).
pub(crate) fn report_auto_resolutions(repo: &Repo) {
    use veyra_core::semantic::ResolutionMethod;
    for r in repo.take_auto_resolutions() {
        match r.method {
            ResolutionMethod::Structural => anstream::println!(
                "{} {} (structural merge: the sides changed different symbols)",
                ui::green("Auto-resolved"),
                r.path
            ),
            ResolutionMethod::Replayed { staged: true } => {
                anstream::println!("{} {} using a recorded resolution (staged)", ui::green("Resolved"), r.path)
            }
            ResolutionMethod::Replayed { staged: false } => anstream::println!(
                "{} {} using a recorded resolution; review it, then `veyra add {}`",
                ui::green("Resolved"),
                r.path,
                r.path
            ),
            ResolutionMethod::Recorded => anstream::println!("{} the resolution of {}", ui::dim("Recorded"), r.path),
        }
        for note in &r.notes {
            anstream::println!("    {}", ui::dim(note));
        }
    }
}

pub(crate) fn plural(n: usize, word: &str) -> String {
    let ending = match n {
        1 => "",
        _ if word.ends_with("ch") => "es",
        _ => "s",
    };
    format!("{n} {word}{ending}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn plurals() {
        for (n, word, text) in
            [(1, "branch", "1 branch"), (2, "branch", "2 branches"), (0, "file", "0 files"), (1, "file", "1 file")]
        {
            assert_eq!(super::plural(n, word), text);
        }
    }

    #[test]
    fn paths_as_written_in_a_directory() {
        for (dir, path, written) in [
            ("", "a/b", "a/b"),
            ("a", "a/b", "b"),
            ("a", "b", "../b"),
            ("a", "a", "../a"),
            ("a", "ab/c", "../ab/c"),
            ("a/b", "a/c/d", "../c/d"),
            ("a/b", "c", "../../c"),
            ("a/b", "a/b/c/d", "c/d"),
        ] {
            assert_eq!(super::path_from(dir, path), written, "{path} in {dir}");
        }
    }
}
