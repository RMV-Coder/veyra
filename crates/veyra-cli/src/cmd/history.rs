//! diff, blame, and what `log` and `show` have in common with them.

use std::collections::{BTreeSet, HashSet};

use anyhow::{Result, bail};
use serde_json::json;
use veyra_core::commit::CommitInfo;
use veyra_core::diff::{FileDiff, NewSide, StatFile};
use veyra_core::log::LogEntry;
use veyra_core::magic::is_certainly_magic;
use veyra_core::worktree::{Pathspec, SnapshotOptions, has_wildcards, refuse_empty};
use veyra_core::{BString, FlatTree, ObjectId, PathChange, Repo, flat};

use super::{maybe_auto_checkpoint, pathspec};
use crate::cli::DiffArgs;
use crate::{Ctx, ui};

/// Git's way to tell names and paths apart: `take` gets the arguments that come first, as long as it knows them. Without `--`, the
/// paths start with the first one that it doesn't know, and they have to exist. Returns the paths.
pub(super) fn names_then_paths(
    ctx: &Ctx,
    given: &[String],
    after_dashes: &[String],
    mut take: impl FnMut(&str) -> Result<()>,
) -> Result<Vec<String>> {
    for (i, arg) in given.iter().enumerate() {
        let Err(err) = take(arg) else { continue };
        if has_dashes() {
            return Err(err);
        }
        let paths = &given[i..];
        return match paths.iter().find(|path| !is_path(ctx, path)) {
            None => Ok(paths.to_vec()),
            Some(path) if path == arg => {
                bail!("{err}\n  hint: put `--` before a path that isn't in the working tree")
            }
            Some(path) => bail!("'{path}' is not a path in the working tree\n  hint: put `--` before the paths"),
        };
    }
    Ok(after_dashes.to_vec())
}

/// Is there `--`, so that it's clear what is a path?
pub(super) fn has_dashes() -> bool {
    std::env::args_os().any(|arg| arg == "--")
}

fn is_path(ctx: &Ctx, arg: &str) -> bool {
    is_certainly_magic(arg) || has_wildcards(arg) || ctx.cwd.join(arg).symlink_metadata().is_ok()
}

/// Finds the files that a commit changes.
type StatOf<'a> = dyn Fn(&CommitInfo) -> Result<Option<Vec<StatFile>>> + 'a;

/// The commits of `log --json`. `stat` finds the files that a commit changes, if that is asked for.
pub(super) fn log_json(repo: &Repo, entries: &[LogEntry], stat: Option<&StatOf<'_>>) -> Result<()> {
    let last = repo.shallow_boundary()?;
    let items = entries.iter().map(|entry| commit_json(repo, entry.id, &last, stat)).collect::<Result<Vec<_>>>()?;
    ui::json(&json!(items));
    Ok(())
}

/// What `--json` says about a commit. `last` are those where the history of a shallow clone ends.
pub(super) fn commit_json(
    repo: &Repo,
    id: ObjectId,
    last: &HashSet<ObjectId>,
    stat: Option<&StatOf<'_>>,
) -> Result<serde_json::Value> {
    let mut c = repo.commit_info(id)?;
    // In a shallow clone, the last commits are like root commits: their parents are missing.
    if last.contains(&c.id) {
        c.parents.clear();
    }
    let mut item = json!({
        "id": c.id.to_string(),
        "parents": c.parents.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
        "author": {"name": c.author_name, "email": c.author_email, "time": c.author_time},
        "committer": {"name": c.committer_name, "email": c.committer_email, "time": c.committer_time},
        "summary": c.summary(),
        "message": c.message,
        "trailers": veyra_core::commit::parse_trailers(&c.message).into_iter().map(|(k, v)| json!({"key": k, "value": v})).collect::<Vec<_>>(),
    });
    if let Some(stat) = stat {
        item["stat"] = match stat(&c)? {
            None => serde_json::Value::Null,
            Some(files) => json!({
                "files_changed": files.len(),
                "insertions": files.iter().map(|f| f.added).sum::<usize>(),
                "deletions": files.iter().map(|f| f.removed).sum::<usize>(),
                "files": files.iter().map(|f| json!({
                    "path": f.path,
                    "insertions": f.added,
                    "deletions": f.removed,
                    "binary": f.binary.is_some(),
                })).collect::<Vec<_>>(),
            }),
        };
    }
    Ok(item)
}

fn print_diffs(repo: &Repo, diffs: &[FileDiff], stat: bool, name_only: bool, name_status: bool) {
    if name_only {
        for d in diffs {
            anstream::println!("{}", d.path);
        }
        return;
    }
    if name_status {
        for d in diffs {
            let change = PathChange { path: d.path.clone(), old: d.old, new: d.new };
            anstream::println!("{}\t{}", if d.unmerged { 'U' } else { change.status_letter() }, d.path);
        }
        return;
    }
    if stat {
        print_stat(&stat_files(repo, diffs));
        return;
    }
    for d in diffs {
        anstream::print!("{}", ui::colour_diff(&veyra_core::diff::render(d, None)));
    }
}

/// Diffstat entries for `diffs`; binary files carry their blob sizes.
pub(super) fn stat_files(repo: &Repo, diffs: &[FileDiff]) -> Vec<StatFile> {
    let size = |e: Option<veyra_core::FlatEntry>, path: &BString| -> u64 {
        match e {
            Some(e) if repo.git().has_object(e.id) || repo.is_partial() => {
                repo.read_blob(e.id).map_or(0, |b| b.len() as u64)
            }
            // A very large file, see `worktree_flat`.
            Some(_) => repo.read_worktree_as_git(path.as_ref()).ok().flatten().map_or(0, |b| b.len() as u64),
            None => 0,
        }
    };
    diffs
        .iter()
        .map(|d| StatFile {
            path: d.path.to_string(),
            added: d.added,
            removed: d.removed,
            binary: d.binary.then(|| (size(d.old, &d.path), size(d.new, &d.path))),
            unmerged: d.unmerged,
        })
        .collect()
}

fn print_stat(files: &[StatFile]) {
    anstream::print!("{}", stat_text(files, true));
}

/// The diffstat, or nothing without files.
pub(super) fn stat_text(files: &[StatFile], colour: bool) -> String {
    if files.is_empty() {
        return String::new();
    }
    let (rows, summary) = veyra_core::diff::diffstat(files);
    let signs = |sign: &str, n: usize, start: &str| match n {
        0 => String::new(),
        n if colour => format!("{start}{}{}", sign.repeat(n), veyra_core::colour::RESET),
        n => sign.repeat(n),
    };
    let mut out = String::new();
    for row in rows {
        let space = if row.plus + row.minus > 0 { " " } else { "" };
        let (plus, minus) = (signs("+", row.plus, "\x1b[32m"), signs("-", row.minus, "\x1b[31m"));
        out += &format!("{}{space}{plus}{minus}\n", row.text);
    }
    out + &summary + "\n"
}

/// The diffstat of a commit against its first parent (the empty tree for a root commit), as
/// `git log --stat` shows it: only for `paths`, if there are any, and `None` for merge commits, unless `with_merges`.
pub(super) fn commit_stat(
    repo: &Repo,
    c: &CommitInfo,
    paths: Option<&Pathspec>,
    with_merges: bool,
) -> Result<Option<Vec<StatFile>>> {
    // Where a shallow clone ends, nothing is known about the parents.
    let parents = if repo.shallow_boundary()?.contains(&c.id) { &[] } else { c.parents.as_slice() };
    if parents.len() > 1 && !with_merges {
        return Ok(None);
    }
    let parent = match parents.first() {
        Some(p) => repo.flat_from_commit(*p)?,
        None => FlatTree::new(),
    };
    let mut changes = flat::diff(&parent, &repo.flat_from_tree(c.tree)?);
    changes.retain(|change| paths.is_none_or(|paths| paths.matches(change.path.as_ref())));
    let diffs = repo.diff_changes(&changes, NewSide::Objects, 0)?;
    Ok(Some(stat_files(repo, &diffs)))
}

/// Worktree state restricted to paths tracked in `tracked_in` or only going to be added (git diff ignores untracked files). The
/// contents of very large files aren't saved for this: those are added to `on_disk`.
fn worktree_flat(repo: &Repo, tracked_in: &[&FlatTree], on_disk: &mut BTreeSet<BString>) -> Result<FlatTree> {
    let snap = repo.snapshot(&SnapshotOptions { marked_files: false, ..Default::default() })?;
    let marks = repo.index_marks()?;
    let mut tracked: BTreeSet<_> = tracked_in.iter().flat_map(|t| t.keys()).collect();
    tracked.extend(marks.intents().map(|(path, _)| path));
    let mut flat: FlatTree = snap.flat.into_iter().filter(|(p, _)| tracked.contains(p)).collect();
    on_disk.extend(snap.skipped.into_iter().filter(|p| tracked.contains(p)));
    flat.extend(repo.entries_on_disk(on_disk.iter(), false)?);
    Ok(flat)
}

pub fn diff(ctx: &Ctx, mut args: DiffArgs) -> Result<()> {
    let repo = ctx.repo()?;
    // Like in Git, `diff ':!Cargo.lock'` works without `--`.
    if args.paths.is_empty()
        && let Some(first) = args.revisions.iter().position(|arg| is_certainly_magic(arg))
    {
        args.paths = args.revisions.split_off(first);
    }
    args.revisions.iter().try_for_each(|arg| refuse_empty(arg))?;
    maybe_auto_checkpoint(ctx, &repo);
    let spec = pathspec(ctx, &repo, &args.paths)?;
    let mut on_disk = BTreeSet::new();
    let sides = repo.diff_sides(&ctx.cwd, &args.revisions)?;
    if sides.is_ambiguous {
        ui::warn(&format!("'{}' has several merge bases, and one of them is used", args.revisions[0]));
    }
    let (old, new) = match (sides.old, sides.new) {
        (_, Some(_)) if args.staged => bail!("--staged compares what is staged with one commit, not with two"),
        (Some(old), Some(new)) => (repo.flat_from_tree(old)?, repo.flat_from_tree(new)?),
        (base, None) if args.staged => {
            let base = base.map_or_else(|| repo.flat_head(), |tree| repo.flat_from_tree(tree))?;
            let index = repo.flat_staged(&base)?;
            (base, index)
        }
        (Some(base), None) => {
            let base = repo.flat_from_tree(base)?;
            let index = repo.flat_index()?;
            let worktree = worktree_flat(&repo, &[&base, &index], &mut on_disk)?;
            (base, worktree)
        }
        (None, _) => {
            let mut index = repo.flat_index()?;
            let worktree = worktree_flat(&repo, &[&index], &mut on_disk)?;
            // A file that was only going to be added and is gone counts as an empty one that was deleted.
            for (path, kind) in repo.index_marks()?.intents().filter(|(path, _)| !worktree.contains_key(*path)) {
                index.insert(path.clone(), flat::FlatEntry::new(kind, repo.write_blob(b"")?));
            }
            (index, worktree)
        }
    };
    let changes: Vec<PathChange> =
        flat::diff(&old, &new).into_iter().filter(|c| spec.matches(c.path.as_ref())).collect();
    let (large, changes): (Vec<_>, Vec<_>) = changes.into_iter().partition(|c| on_disk.contains(&c.path));
    if args.semantic {
        return print_semantic(ctx, &repo.semantic_diff_changes(&changes)?);
    }
    let mut diffs = repo.diff_changes(&changes, NewSide::Objects, args.context)?;
    if !large.is_empty() {
        diffs.extend(repo.diff_changes(&large, NewSide::Worktree, args.context)?);
        diffs.sort_by(|a, b| a.path.cmp(&b.path));
    }
    if args.staged {
        // Files in conflict are named, like in Git, whatever the index is compared with.
        let conflicts = repo.index_conflicts()?;
        diffs.extend(conflicts.paths().filter(|p| spec.matches(p.as_ref())).cloned().map(FileDiff::unmerged));
        diffs.sort_by(|a, b| a.path.cmp(&b.path));
    }
    print_diffs(&repo, &diffs, args.stat, args.name_only, args.name_status);
    Ok(())
}

/// `veyra diff --semantic`: changed symbols per file.
fn print_semantic(ctx: &Ctx, files: &[veyra_core::semantic::SemanticFileDiff]) -> Result<()> {
    use veyra_core::semantic_engine::ChangeKind;
    if ctx.json {
        let out: Vec<_> = files
            .iter()
            .map(|f| match &f.diff {
                None => json!({"path": f.path.to_string(), "status": f.status.to_string(), "supported": false}),
                Some(d) => json!({
                    "path": f.path.to_string(),
                    "status": f.status.to_string(),
                    "supported": true,
                    "language": d.lang.name(),
                    "parse_errors": d.parse_errors,
                    "outside_symbols_changed": d.outside_changed,
                    "formatting_only": d.formatting_only(),
                    "changes": d.changes.iter().map(|c| json!({
                        "change": c.change.label(),
                        "kind": c.kind.label(),
                        "name": c.name,
                        "old_name": c.old_name,
                        "old_line": c.old_line,
                        "new_line": c.new_line,
                        "old_signature": c.old_signature,
                        "new_signature": c.new_signature,
                    })).collect::<Vec<_>>(),
                }),
            })
            .collect();
        ui::json(&json!(out));
        return Ok(());
    }
    for f in files {
        let Some(d) = &f.diff else {
            anstream::println!(
                "{} {}  {}",
                f.status,
                ui::bold(&f.path.to_string()),
                ui::dim("(no syntax support; use `veyra diff`)")
            );
            continue;
        };
        let mut header = format!("{} {}  {}", f.status, ui::bold(&f.path.to_string()), ui::dim(d.lang.name()));
        if d.formatting_only() && !d.changes.is_empty() {
            header.push_str(&format!("  {}", ui::dim("formatting only")));
        }
        anstream::println!("{header}");
        if d.parse_errors {
            anstream::println!("    {}", ui::yellow("! syntax errors in one version; results are best-effort"));
        }
        for c in &d.changes {
            let (mark, colour): (&str, fn(&str) -> String) = match c.change {
                ChangeKind::Added => ("+", ui::green),
                ChangeKind::Removed => ("-", ui::red),
                ChangeKind::Modified { .. } => ("~", ui::yellow),
                ChangeKind::Reformatted => ("=", ui::dim),
                ChangeKind::Renamed => (">", ui::cyan),
            };
            let what = match (&c.change, &c.old_name) {
                (ChangeKind::Renamed, Some(old)) => format!("{} {old} → {}", c.kind.label(), c.name),
                _ => format!("{} {}", c.kind.label(), c.name),
            };
            let line = c.new_line.or(c.old_line).map(|l| format!(" (line {l})")).unwrap_or_default();
            anstream::println!("    {} {}  {}", colour(mark), what, ui::dim(&format!("{}{line}", c.change.label())));
            if let (ChangeKind::Modified { signature: true }, Some(old), Some(new)) =
                (&c.change, &c.old_signature, &c.new_signature)
            {
                anstream::println!("        {} {}", ui::red("-"), old);
                anstream::println!("        {} {}", ui::green("+"), new);
            }
        }
        if d.outside_changed {
            anstream::println!(
                "    {} {}",
                ui::yellow("~"),
                ui::dim("code outside any symbol (imports, top-level statements)")
            );
        }
    }
    Ok(())
}

pub fn blame(ctx: &Ctx, file: &str, rev: Option<String>, lines: Option<String>) -> Result<()> {
    let repo = ctx.repo()?;
    let path = repo.to_repo_path(&ctx.cwd, file)?;
    let commit = repo.rev_parse_commit(rev.as_deref().unwrap_or("HEAD"))?;
    let range = match lines {
        Some(spec) => {
            let (a, b) = spec.split_once(',').unwrap_or((spec.as_str(), spec.as_str()));
            let start: usize = a.trim().parse().map_err(|_| anyhow::anyhow!("invalid -L range '{spec}'"))?;
            let end: usize = b.trim().parse().map_err(|_| anyhow::anyhow!("invalid -L range '{spec}'"))?;
            Some((start.max(1), end.max(start)))
        }
        None => None,
    };
    let blamed = repo.blame(path.as_ref(), commit)?;
    let shown: Vec<_> = blamed.iter().filter(|l| range.is_none_or(|(a, b)| l.line >= a && l.line <= b)).collect();
    if ctx.json {
        ui::json(&json!(
            shown
                .iter()
                .map(|l| json!({
                    "line": l.line, "commit": l.commit.to_string(), "author": l.author, "time": l.time,
                    "source_path": l.source_path, "text": l.text,
                }))
                .collect::<Vec<_>>()
        ));
        return Ok(());
    }
    let author_width = shown.iter().map(|l| l.author.chars().count()).max().unwrap_or(0).min(20);
    let line_width = shown.last().map(|l| l.line.to_string().len()).unwrap_or(1);
    for l in shown {
        let date = jiff::Timestamp::from_second(l.time)
            .ok()
            .and_then(|t| {
                jiff::tz::Offset::from_seconds(l.offset)
                    .ok()
                    .map(|o| t.to_zoned(o.to_time_zone()).strftime("%Y-%m-%d").to_string())
            })
            .unwrap_or_default();
        let author: String = l.author.chars().take(author_width).collect();
        let renamed = l.source_path.as_ref().map(|p| format!(" {p}")).unwrap_or_default();
        anstream::println!(
            "{}{} ({:<author_width$} {date} {:>line_width$}) {}",
            ui::yellow(&veyra_core::short(&l.commit)),
            ui::dim(&renamed),
            author,
            l.line,
            l.text
        );
    }
    Ok(())
}
