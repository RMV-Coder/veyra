//! What a command did to files that its checkpoints lack, added to the views before and after it.

use std::collections::BTreeSet;

use anyhow::Result;
use veyra_core::saving::{Before, Overwritten, Spellings};
use veyra_core::worktree::SnapshotOptions;
use veyra_core::{BString, FlatEntry, FlatTree, Repo};

use crate::view::Captured;

/// Snapshots don't have ignored, excluded and very large files. Where a command overwrote, deleted or made one, `before`
/// gets what was saved, and `after` what is there now, so that `undo` and `redo` see the difference. Where it didn't,
/// both get the same, so that they don't see one.
pub(crate) fn complete(
    repo: &Repo,
    options: &SnapshotOptions,
    overwritten: &Overwritten,
    before: &mut Captured,
    after: &mut Captured,
) -> Result<()> {
    let (Some(old), Some(new)) = (before.worktree_flat.clone(), after.worktree_flat.clone()) else { return Ok(()) };
    let touched = &overwritten.paths;
    if touched.is_empty() && old == new && before.unsaved == after.unsaved {
        return Ok(());
    }
    let mut old_files: FlatTree = (*old).clone();
    let mut new_files: FlatTree = (*new).clone();
    let (was_unsaved, mut old_unsaved, mut new_unsaved) =
        (before.unsaved.clone(), before.unsaved.clone(), after.unsaved.clone());
    let (old_names, new_names) = (Spellings::of(repo, &old)?, Spellings::of(repo, &new)?);

    let mut lost = Vec::new();
    for (path, what) in touched {
        match what {
            Before::AsInCheckpoint => {}
            Before::Saved(entry) => {
                old_files.insert(path.clone(), *entry);
                old_unsaved.remove(path);
            }
            Before::Lost => {
                lost.push(path.to_string());
                old_unsaved.remove(path);
            }
            Before::Moved => {
                old_unsaved.insert(path.clone());
            }
        }
    }

    // What the command left there. Nearly always that is a version of the file from the repository.
    let missing: Vec<&BString> =
        touched.keys().filter(|p| new_unsaved.contains(*p) || new_names.find(p).is_none()).collect();
    let there = repo.entries_on_disk(missing.iter().copied(), false)?;
    let mut to_save = Vec::new();
    for path in missing {
        let Some(entry) = there.get(path) else {
            if new_unsaved.remove(path) {
                new_files.remove(path);
            }
            continue;
        };
        let is_known = !entry.id.is_null() && repo.git().has_object(entry.id);
        let is_moved = overwritten.moved_to.contains_key(path) && options.excludes(path.as_ref());
        if !is_known && (entry.id.is_null() || is_moved) {
            new_unsaved.insert(path.clone());
            continue;
        }
        new_files.insert(path.clone(), *entry);
        new_unsaved.remove(path);
        if !is_known {
            to_save.push(path);
        }
    }
    repo.entries_on_disk(to_save.into_iter(), true)?;
    for (path, old_path) in &overwritten.moved_to {
        // Under the new name it may not be excluded.
        if let Some(entry) = new_files.get(path).filter(|_| !new_unsaved.contains(path))
            && touched.get(old_path) == Some(&Before::Moved)
        {
            old_files.insert(old_path.clone(), *entry);
            old_unsaved.remove(old_path);
        }
    }

    // The other files are as they were.
    let is_untouched = |p: &BString| match touched.get(p) {
        None => true,
        Some(Before::AsInCheckpoint) => was_unsaved.contains(p),
        Some(_) => false,
    };
    let workdir = repo.workdir()?;
    let is_there = |p: &BString| {
        let file = veyra_core::gix::path::from_bstr(p);
        file.is_ok_and(|file| workdir.join(file).symlink_metadata().is_ok_and(|md| !md.is_dir()))
    };
    let only_in = |tree: &FlatTree, other: &FlatTree, names: &Spellings<'_>| -> Vec<(BString, FlatEntry)> {
        let only = tree.iter().filter(|(p, _)| !other.contains_key(*p) && is_untouched(p));
        only.filter(|(p, _)| names.find(p).is_none() && is_there(p)).map(|(p, e)| (p.clone(), *e)).collect()
    };
    // They count as ignored now, or don't any more.
    let (became_visible, became_ignored) = (only_in(&new, &old, &old_names), only_in(&old, &new, &new_names));
    old_files.extend(became_visible);
    new_files.extend(became_ignored);
    let unsaved: BTreeSet<BString> = old_unsaved.union(&new_unsaved).filter(|p| is_untouched(p)).cloned().collect();
    for path in unsaved {
        let known = match (old_unsaved.contains(&path), new_unsaved.contains(&path)) {
            (false, true) => old_files.get(&path),
            (true, false) => new_files.get(&path),
            _ => None,
        };
        // If neither is known, the snapshots have what was staged.
        let (entry, is_known) = (known.or(old_files.get(&path)).copied(), known.is_some());
        for (files, unsaved) in [(&mut old_files, &mut old_unsaved), (&mut new_files, &mut new_unsaved)] {
            match entry {
                Some(entry) => files.insert(path.clone(), entry),
                None => files.remove(&path),
            };
            if is_known {
                unsaved.remove(&path)
            } else {
                unsaved.insert(path.clone())
            };
        }
    }

    before.view.lost = lost;
    for (captured, files, flat, unsaved) in
        [(&mut *before, old_files, &old, old_unsaved), (&mut *after, new_files, &new, new_unsaved)]
    {
        if files != **flat {
            captured.view.worktree = Some(repo.write_flat(&files)?.to_string());
        }
        let names: BTreeSet<String> = unsaved.iter().map(|p| p.to_string()).collect();
        captured.view.skipped.retain(|p| names.contains(p));
        captured.view.excluded = names.into_iter().filter(|p| !captured.view.skipped.contains(p)).collect();
    }
    Ok(())
}
