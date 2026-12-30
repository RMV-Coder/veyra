//! Partial clones (`--filter=blob:none` and friends).
//!
//! gitoxide fetches whole histories only and can't fetch a missing object on demand, so [`crate::receive`] asks for
//! exactly the objects that are wanted, optionally with an object filter or a depth.
//!
//! The repository is configured exactly like Git's partial clones (`remote.<name>.promisor`,
//! `remote.<name>.partialclonefilter`, `core.repositoryformatversion = 1`), so Git works in it
//! too. Objects the filter left out are fetched from the promisor remote when Veyra needs them:
//! in batches before checkouts, merges and diffs, and one at a time on any other blob read.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::flat::FlatTree;
use crate::receive::Wanted;
use crate::remote::Depth;
use crate::worktree::AttributeSource;

impl Repo {
    /// The name of the remote that promises the objects this repository lacks, if it's a partial clone.
    pub fn promisor_remote(&self) -> Option<String> {
        if let Some(name) = self.config_get("extensions.partialClone").filter(|n| !n.is_empty()) {
            return Some(name);
        }
        self.git
            .remote_names()
            .into_iter()
            .map(|n| n.to_str_lossy().into_owned())
            .find(|name| self.config_bool(&format!("remote.{name}.promisor")).unwrap_or(false))
    }

    /// Is this a partial clone?
    pub fn is_partial(&self) -> bool {
        self.promisor_remote().is_some()
    }

    /// Get objects from the remote `name`, whatever its refs are.
    fn fetch_objects(&self, name: &str, wanted: &Wanted) -> Result<()> {
        let remote = self.with_absolute_path(self.find_remote(name)?)?;
        self.connect(&remote, Some(name), name)?.receive(wanted)?;
        Ok(())
    }

    /// Fetch `ids` from the promisor remote if any of them are missing. A no-op in repositories
    /// that aren't partial clones.
    pub fn ensure_objects(&self, ids: impl IntoIterator<Item = ObjectId>) -> Result<usize> {
        let Some(remote) = self.promisor_remote() else { return Ok(0) };
        let missing: BTreeSet<ObjectId> =
            ids.into_iter().filter(|id| !id.is_null() && !self.git.has_object(*id)).collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let ids: Vec<ObjectId> = missing.iter().copied().collect();
        self.fetch_objects(&remote, &Wanted { ids: &ids, ..Default::default() })
            .with_context(|| format!("could not fetch {} missing object(s) from '{remote}'", missing.len()))?;
        Ok(missing.len())
    }

    /// Make sure `tree` and every tree below it are present: a `tree:<depth>` filter leaves them
    /// on the promisor remote. Missing trees are fetched one level at a time, each batch with
    /// `blob:none` (as Git's lazy fetch does), which also brings the trees below them. Returns
    /// how many were fetched.
    pub fn ensure_trees(&self, tree: ObjectId) -> Result<usize> {
        let Some(remote) = self.promisor_remote() else { return Ok(0) };
        let mut fetched = 0;
        let mut seen = HashSet::new();
        let mut level = vec![tree];
        while !level.is_empty() {
            let missing: Vec<ObjectId> = level.iter().copied().filter(|id| !self.git.has_object(*id)).collect();
            if !missing.is_empty() {
                let wanted = Wanted { ids: &missing, filter: Some("blob:none"), ..Default::default() };
                self.fetch_objects(&remote, &wanted)
                    .with_context(|| format!("could not fetch {} missing tree(s) from '{remote}'", missing.len()))?;
                fetched += missing.len();
            }
            let mut next = Vec::new();
            for id in level {
                if !seen.insert(id) {
                    continue;
                }
                let tree = self.git.find_tree(id).with_context(|| format!("could not read tree {id}"))?;
                for entry in tree.iter() {
                    let entry = entry?;
                    if entry.mode().is_tree() {
                        next.push(entry.oid().to_owned());
                    }
                }
            }
            level = next;
        }
        Ok(fetched)
    }

    /// Read a tree. A partial clone with a tree filter fetches it when it is first needed.
    pub fn read_tree(&self, id: ObjectId) -> Result<gix::Tree<'_>> {
        let tree = match self.git.find_tree(id) {
            Err(_) if self.is_partial() && self.ensure_trees(id)? > 0 => self.git.find_tree(id),
            tree => tree,
        };
        tree.with_context(|| format!("could not read tree {id}"))
    }

    /// Make sure the blobs of `tree` (only under `paths`, if given) are present.
    pub fn ensure_tree_blobs(&self, flat: &FlatTree, sparse: Option<&crate::sparse::Sparse>) -> Result<usize> {
        if !self.is_partial() {
            return Ok(0);
        }
        let ids = flat
            .iter()
            .filter(|(p, e)| {
                matches!(e.kind, EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link)
                    && sparse.is_none_or(|s| s.includes(p.as_ref()))
            })
            .map(|(_, e)| e.id);
        self.ensure_objects(ids)
    }

    /// Before a three-way merge, fetch the blobs that differ between the trees.
    pub(crate) fn ensure_merge_blobs(&self, base: ObjectId, ours: ObjectId, theirs: ObjectId) -> Result<()> {
        if !self.is_partial() {
            return Ok(());
        }
        let (b, o, t) = (self.flat_from_tree(base)?, self.flat_from_tree(ours)?, self.flat_from_tree(theirs)?);
        let mut ids = HashSet::new();
        for side in [&o, &t] {
            for change in crate::flat::diff(&b, side) {
                ids.extend(change.old.map(|e| e.id));
                ids.extend(change.new.map(|e| e.id));
                // The other side's version is needed for a content merge too.
                ids.extend(o.get(&change.path).map(|e| e.id));
                ids.extend(t.get(&change.path).map(|e| e.id));
            }
        }
        self.ensure_objects(ids)?;
        Ok(())
    }

    /// Clone with an object filter (and optionally a depth), the way `git clone --filter` does:
    /// commits and trees now, blobs only for what gets checked out (within `sparse`, if given).
    pub fn clone_partial(
        url: &str,
        path: &Path,
        filter: &str,
        depth: Option<u32>,
        scope: Option<crate::sparse::ScopeRequest>,
    ) -> Result<(Repo, Option<Vec<String>>)> {
        if path.exists() && std::fs::read_dir(path).map(|mut d| d.next().is_some()).unwrap_or(false) {
            bail!("destination path '{}' already exists and is not an empty directory", path.display());
        }
        let repo = Repo::init(path, None)?;
        let config = repo.config_path(crate::config::Scope::Local)?;
        crate::config::set_in_file(&config, "core.repositoryformatversion", "1")?;
        repo.remote_add("origin", &absolute_url(url)?)?;
        crate::config::set_in_file(&config, "remote.origin.promisor", "true")?;
        crate::config::set_in_file(&config, "remote.origin.partialclonefilter", filter)?;
        let repo = Repo::open(path)?;

        let remote = repo.find_remote("origin")?;
        let mut source = repo.connect(&remote, Some("origin"), &crate::remote::without_login(url))?;
        let there = source.refs(["HEAD", "refs/heads/", "refs/tags/"].map(Into::into))?;
        let mut ids: Vec<ObjectId> = there.refs.iter().filter(|r| r.name != "HEAD").map(|r| r.id).collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Ok((repo, None)); // an empty repository
        }
        let depth = depth.map_or(Depth::Unchanged, Depth::Last);
        let filtered = source.receive(&Wanted { ids: &ids, filter: Some(filter), depth, ..Default::default() })?;
        if !filtered {
            // The server can't filter: this is now a full clone, so don't pretend otherwise.
            crate::config::unset_in_file(&config, "remote.origin.promisor")?;
            crate::config::unset_in_file(&config, "remote.origin.partialclonefilter")?;
        }
        let repo = Repo::open(path)?;

        // Refs, like a normal clone.
        for found in &there.refs {
            if let Some(branch) = found.name.strip_prefix("refs/heads/") {
                repo.set_ref(&format!("refs/remotes/origin/{branch}"), found.id, None, "clone: from origin")?;
            } else if found.name.starts_with("refs/tags/") {
                repo.set_ref(&found.name, found.id, None, "clone: from origin")?;
            }
        }
        let mut branches = there.refs.iter().filter_map(|found| found.name.strip_prefix("refs/heads/"));
        let default_branch = there.default_branch(&repo.preferred_branches());
        let default_branch = default_branch.and_then(|name| name.strip_prefix("refs/heads/"));
        let default_branch = default_branch.filter(|name| branches.clone().any(|branch| branch == *name));
        let Some(branch) = default_branch.or_else(|| branches.next()) else {
            return Ok((repo, None));
        };
        let tip = repo.ref_target(&format!("refs/remotes/origin/{branch}"))?.context("lost the default branch")?;
        repo.set_ref(&format!("refs/heads/{branch}"), tip, None, "clone: from origin")?;
        repo.set_head_symbolic(&format!("refs/heads/{branch}"), "clone")?;
        crate::config::set_in_file(&config, &format!("branch.{branch}.remote"), "origin")?;
        crate::config::set_in_file(&config, &format!("branch.{branch}.merge"), &format!("refs/heads/{branch}"))?;
        let tracking = format!("refs/remotes/origin/{branch}");
        repo.set_symbolic_ref("refs/remotes/origin/HEAD", &tracking, "clone: from origin")?;

        // Check out (sparse if asked): fetch exactly the blobs that will be written.
        let repo = Repo::open(path)?;
        let flat = repo.flat_from_commit(tip)?;
        let dirs = match scope {
            None => None,
            Some(crate::sparse::ScopeRequest::Dirs(d)) => Some(d),
            Some(crate::sparse::ScopeRequest::Named(name)) => {
                let entry = flat
                    .get(gix::bstr::BString::from(".veyra/scopes.toml").as_bstr())
                    .context("the repository has no .veyra/scopes.toml, so --scope names can't be resolved")?;
                repo.ensure_objects([entry.id])?;
                let scopes = crate::sparse::Scopes::parse(&repo.read_blob(entry.id)?.to_str_lossy())?;
                Some(scopes.get(&name)?.paths.clone())
            }
        };
        let sparse = match &dirs {
            Some(d) => Some(repo.write_sparse_cone(d)?),
            None => None,
        };
        repo.ensure_tree_blobs(&flat, sparse.as_ref())?;
        let writes: Vec<_> = flat
            .iter()
            .filter(|(p, _)| sparse.as_ref().is_none_or(|s| s.includes(p.as_ref())))
            .map(|(p, e)| (p.clone(), Some(*e)))
            .collect();
        let stats = repo.write_worktree(&writes, AttributeSource::Target(&flat))?;
        repo.write_index_from_flat(&flat, &stats)?;
        Ok((repo, sparse.map(|s| s.dirs)))
    }

    /// `fetch --refetch`-style backfill: download every blob reachable from HEAD that's missing
    /// (turns a blobless clone's current checkout fully local, e.g. before going offline).
    pub fn backfill(&self) -> Result<usize> {
        let Some(head) = self.head_commit_id()? else { return Ok(0) };
        let flat = self.flat_from_commit(head)?;
        let ids: Vec<ObjectId> = flat.values().filter(|e| e.kind != EntryKind::Commit).map(|e| e.id).collect();
        self.ensure_objects(ids)
    }
}

/// `url`, but a path so that it means the same from anywhere.
fn absolute_url(url: &str) -> Result<String> {
    let parsed = gix::url::parse(url)?;
    let path = gix::path::from_bstr(parsed.path.as_bstr())?.into_owned();
    if parsed.scheme != gix::url::Scheme::File || path.is_absolute() {
        return Ok(url.to_owned());
    }
    let path = gix::path::into_bstr(std::path::absolute(path)?)?.into_owned();
    Ok(gix::path::to_unix_separators_on_windows(path).to_str_lossy().into_owned())
}

/// Parse `--filter` values Veyra accepts (the common ones Git servers support).
pub fn validate_filter(spec: &str) -> Result<()> {
    let ok = spec == "blob:none"
        || spec.strip_prefix("blob:limit=").is_some_and(|n| {
            let digits = n.trim_end_matches(['k', 'K', 'm', 'M', 'g', 'G']);
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        })
        || spec.strip_prefix("tree:").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty());
    if !ok {
        bail!("unsupported --filter '{spec}' (use blob:none, blob:limit=<size>, or tree:<depth>)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn filters() {
        for ok in ["blob:none", "blob:limit=1m", "blob:limit=500", "tree:0"] {
            super::validate_filter(ok).unwrap();
        }
        for bad in ["blob", "blob:limit=", "tree:x", "sparse:oid=abc"] {
            assert!(super::validate_filter(bad).is_err(), "{bad}");
        }
    }
}
