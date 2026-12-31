//! Repository maintenance without `git gc`: storage statistics, packing loose objects, and
//! pruning unreachable loose objects (with Git's two-week grace period).
//!
//! Safety rules:
//! * Packs are never rewritten or deleted.
//! * A loose object is deleted only after a pack containing it was written *and indexed*,
//!   or when it is not in use in any worktree (see [`crate::needed`]) *and* older than the grace period.
//! * If it isn't certain what is in use, nothing is pruned.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use gix::ObjectId;

use crate::Repo;

/// `veyra storage stats` / `git count-objects -v`.
#[derive(Debug, Clone, Default)]
pub struct StorageStats {
    pub loose_objects: usize,
    pub loose_bytes: u64,
    pub packs: usize,
    pub pack_bytes: u64,
    /// Loose objects that are also present in a pack (safe to delete).
    pub loose_also_packed: usize,
}

/// What a maintenance run did.
#[derive(Debug, Clone, Default)]
pub struct MaintenanceReport {
    pub packed: usize,
    pub pack_bytes: u64,
    pub loose_removed: usize,
    pub pruned: usize,
    pub ops_pruned: usize,
}

static NEVER: AtomicBool = AtomicBool::new(false);

fn objects_dir(repo: &Repo) -> PathBuf {
    repo.common_dir().join("objects")
}

/// Every loose object as `(id, path, size, modified)`.
pub(crate) fn loose_objects(repo: &Repo) -> Result<Vec<(ObjectId, PathBuf, u64, SystemTime)>> {
    let mut out = Vec::new();
    let is_gone = |err: &std::io::Error| err.kind() == std::io::ErrorKind::NotFound;
    let dir = objects_dir(repo);
    for dir in std::fs::read_dir(&dir).with_context(|| format!("could not read {}", dir.display()))? {
        let dir = dir?;
        let name = dir.file_name().to_string_lossy().into_owned();
        if name.len() != 2 || !name.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let files = match std::fs::read_dir(dir.path()) {
            Err(err) if is_gone(&err) => continue,
            files => files.with_context(|| format!("could not read {}", dir.path().display()))?,
        };
        for file in files {
            let file = file?;
            let rest = file.file_name().to_string_lossy().into_owned();
            let Ok(id) = ObjectId::from_hex(format!("{name}{rest}").as_bytes()) else { continue };
            let md = match file.metadata() {
                Err(err) if is_gone(&err) => continue,
                md => md.with_context(|| format!("could not read {}", file.path().display()))?,
            };
            out.push((id, file.path(), md.len(), md.modified()?));
        }
    }
    Ok(out)
}

/// A pack with an index.
pub(crate) struct Pack {
    pub path: PathBuf,
    pub modified: SystemTime,
}

impl Pack {
    /// All packs here. An index without its pack doesn't count: what it lists isn't there.
    pub fn all(repo: &Repo) -> Result<Vec<Pack>> {
        let dir = objects_dir(repo).join("pack");
        let entries = match std::fs::read_dir(&dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries.with_context(|| format!("could not read {}", dir.display()))?,
        };
        let mut out = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "pack") && path.with_extension("idx").exists() {
                let modified = std::fs::metadata(&path).and_then(|md| md.modified());
                let modified = modified.with_context(|| format!("could not read {}", path.display()))?;
                out.push(Pack { path, modified });
            }
        }
        Ok(out)
    }

    pub fn objects(&self, repo: &Repo) -> Result<Vec<ObjectId>> {
        let path = self.path.with_extension("idx");
        let index = gix::odb::pack::index::File::at(&path, repo.object_hash())
            .map_err(|e| anyhow!("could not read pack index {}: {e}", path.display()))?;
        Ok(index.iter().map(|entry| entry.oid).collect())
    }
}

impl Repo {
    pub fn storage_stats(&self) -> Result<StorageStats> {
        let loose = loose_objects(self)?;
        let packed = self.packed_object_ids()?;
        let pack_dir = objects_dir(self).join("pack");
        let (mut packs, mut pack_bytes) = (0, 0);
        if let Ok(entries) = std::fs::read_dir(&pack_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "pack" || x == "idx") {
                    pack_bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                    if p.extension().is_some_and(|x| x == "pack") {
                        packs += 1;
                    }
                }
            }
        }
        Ok(StorageStats {
            loose_objects: loose.len(),
            loose_bytes: loose.iter().map(|(_, _, s, _)| s).sum(),
            packs,
            pack_bytes,
            loose_also_packed: loose.iter().filter(|(id, ..)| packed.contains(id)).count(),
        })
    }

    /// Ids of every object in every pack index.
    fn packed_object_ids(&self) -> Result<HashSet<ObjectId>> {
        let mut out = HashSet::new();
        for pack in Pack::all(self)? {
            out.extend(pack.objects(self)?);
        }
        Ok(out)
    }

    /// Pack all loose objects into one new pack, then delete the loose copies.
    pub fn pack_loose_objects(&self) -> Result<(usize, u64)> {
        let loose = loose_objects(self)?;
        let packed = self.packed_object_ids()?;
        let to_pack: Vec<ObjectId> = loose.iter().map(|(id, ..)| *id).filter(|id| !packed.contains(id)).collect();
        if !to_pack.is_empty() {
            let mut buf = Vec::new();
            crate::push::write_pack(self, &to_pack, &mut buf)?;
            let pack_dir = objects_dir(self).join("pack");
            std::fs::create_dir_all(&pack_dir)?;
            let outcome = gix::odb::pack::Bundle::write_to_directory(
                &mut std::io::BufReader::new(buf.as_slice()),
                Some(&pack_dir),
                &mut gix::progress::Discard,
                &NEVER,
                None::<gix::odb::Handle>,
                self.object_hash(),
                Default::default(),
            )
            .map_err(|e| anyhow!("could not index the new pack: {e}"))?;
            if let Some(keep) = &outcome.keep_path {
                let _ = std::fs::remove_file(keep);
            }
        }
        // Only now, with the pack indexed, remove loose copies of anything packed.
        let packed = self.packed_object_ids()?;
        let mut removed = 0;
        for (id, path, ..) in &loose {
            if packed.contains(id) && std::fs::remove_file(path).is_ok() {
                removed += 1;
                if let Some(dir) = path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
        let bytes = loose.iter().filter(|(id, ..)| to_pack.contains(id)).map(|(_, _, s, _)| s).sum();
        Ok((removed, bytes))
    }

    /// Delete loose objects that are older than `grace` seconds and not in use, see [`crate::needed`]. Returns which. If it
    /// can't be found out what is in use, nothing is deleted.
    pub fn prune_loose(&self, grace: i64, dry_run: bool) -> Result<Vec<ObjectId>> {
        // (From before the search, so that what is written meanwhile is too young.)
        let cutoff =
            SystemTime::now().checked_sub(Duration::from_secs(grace.max(0) as u64)).unwrap_or(std::time::UNIX_EPOCH);
        let needed = self.needed_objects(cutoff).map_err(|err| {
            anyhow!(
                "{err:#}\n  nothing was deleted, because it isn't certain what is still in use\n  \
                 hint: `git fsck` in each worktree shows what is damaged"
            )
        })?;
        let mut pruned = Vec::new();
        for (id, path, _, modified) in loose_objects(self)? {
            if needed.contains(&id) || modified > cutoff {
                continue;
            }
            if !dry_run {
                std::fs::remove_file(&path).with_context(|| format!("could not remove {}", path.display()))?;
                if let Some(dir) = path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
            }
            pruned.push(id);
        }
        Ok(pruned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stash::tests::Fixture;

    /// If a pack is gone, but not its index, what that lists is not packed.
    #[test]
    fn an_index_without_its_pack_does_not_count() {
        let fx = Fixture::new();
        fx.repo.pack_loose_objects().unwrap();
        let pack = Pack::all(&fx.repo).unwrap().pop().unwrap();
        let packed = pack.objects(&fx.repo).unwrap();
        assert!(!packed.is_empty() && loose_objects(&fx.repo).unwrap().is_empty());
        let ids: Vec<ObjectId> =
            [("a", "base\n"), ("k", "new\n")].map(|(_, text)| fx.repo.write_blob(text.as_bytes()).unwrap()).into();
        // The first one is in the pack, so it is only written once that is gone.
        let index = std::fs::read(pack.path.with_extension("idx")).unwrap();
        for entry in std::fs::read_dir(pack.path.parent().unwrap()).unwrap() {
            let path = entry.unwrap().path();
            std::fs::rename(&path, fx.repo.git_dir().join(path.file_name().unwrap())).unwrap();
        }
        let repo = Repo::open(fx.repo.workdir().unwrap()).unwrap();
        repo.write_blob(b"base\n").unwrap();
        std::fs::write(pack.path.with_extension("idx"), index).unwrap();
        assert!(packed.contains(&ids[0]));
        assert!(Pack::all(&repo).unwrap().is_empty());
        assert_eq!(repo.storage_stats().unwrap().loose_also_packed, 0);
        assert!(repo.pack_loose_objects().is_ok());
        let repo = Repo::open(fx.repo.workdir().unwrap()).unwrap();
        assert!(ids.iter().all(|id| repo.read_blob(*id).is_ok()));
    }
}
