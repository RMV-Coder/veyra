//! Reading and editing references (branches, tags, remote-tracking refs).

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

use crate::Repo;

/// The namespace Veyra uses for its own bookkeeping refs. Never part of a user-facing view.
pub const VEYRA_REF_PREFIX: &str = "refs/veyra/";

/// Validate a short branch name and return `refs/heads/<name>`.
pub fn branch_full_name(short: &str) -> Result<String> {
    if short == "HEAD" || short.starts_with('-') || short.starts_with("refs/") {
        bail!("'{short}' is not a valid branch name");
    }
    let full = format!("refs/heads/{short}");
    gix::validate::reference::branch_name(full.as_bytes().as_bstr())
        .map_err(|err| anyhow!("'{short}' is not a valid branch name: {err}"))?;
    Ok(full)
}

/// Validate a short tag name and return `refs/tags/<name>`.
pub fn tag_full_name(short: &str) -> Result<String> {
    let full = format!("refs/tags/{short}");
    gix::validate::reference::name(full.as_bytes().as_bstr())
        .map_err(|err| anyhow!("'{short}' is not a valid tag name: {err}"))?;
    Ok(full)
}

/// Strip the well-known prefixes for display.
pub fn shorten(full: &str) -> &str {
    for prefix in ["refs/heads/", "refs/tags/", "refs/remotes/"] {
        if let Some(s) = full.strip_prefix(prefix) {
            return s;
        }
    }
    full
}

/// A ref that can't exist together with `name`, because one would be a file and the other a directory.
pub(crate) fn in_the_way<'a, T>(refs: &'a BTreeMap<String, T>, name: &str) -> Option<&'a String> {
    let above = name.match_indices('/').find_map(|(at, _)| refs.get_key_value(&name[..at]));
    let below = format!("{name}/");
    let below = refs.range(below.clone()..).next().filter(|(other, _)| other.starts_with(&below));
    above.or(below).map(|(other, _)| other)
}

/// A branch and the commit it points to.
#[derive(Debug, Clone)]
pub struct BranchInfo {
    pub name: String,
    pub full_name: String,
    pub target: ObjectId,
    pub is_head: bool,
    pub is_remote: bool,
}

/// Every reference except Veyra's own.
#[derive(Debug, Clone, Default)]
pub struct AllRefs {
    /// Those that point to an object, with its id (unpeeled).
    pub plain: BTreeMap<String, ObjectId>,
    /// Those that stand for another one, such as `refs/remotes/origin/HEAD`, with its name. (`HEAD` isn't one of them.)
    pub symbolic: BTreeMap<String, String>,
}

impl Repo {
    /// Every reference except Veyra's own, mapped to the object it points to (unpeeled). Symbolic ones aren't there.
    pub fn all_refs(&self) -> Result<BTreeMap<String, ObjectId>> {
        Ok(self.read_refs()?.plain)
    }

    /// Every reference except Veyra's own.
    pub fn read_refs(&self) -> Result<AllRefs> {
        let mut out = AllRefs::default();
        let platform = self.git.references()?;
        for reference in platform.all()? {
            let reference = reference.map_err(|e| anyhow!("could not read reference: {e}"))?;
            let name = reference.name().as_bstr().to_str_lossy().into_owned();
            if name.starts_with(VEYRA_REF_PREFIX) {
                continue;
            }
            match reference.target() {
                gix::refs::TargetRef::Object(id) => {
                    out.plain.insert(name, id.to_owned());
                }
                gix::refs::TargetRef::Symbolic(target) => {
                    out.symbolic.insert(name, target.as_bstr().to_str_lossy().into_owned());
                }
            }
        }
        Ok(out)
    }

    /// Local branches, plus remote-tracking branches when `include_remote` is set.
    pub fn branches(&self, include_remote: bool) -> Result<Vec<BranchInfo>> {
        let head = self.head_state()?;
        let head_name = match &head {
            crate::HeadState::Branch { name, .. } => Some(name.to_str_lossy().into_owned()),
            crate::HeadState::Detached(_) => None,
        };
        let mut out = Vec::new();
        for (full, target) in self.all_refs()? {
            let (short, is_remote) = if let Some(s) = full.strip_prefix("refs/heads/") {
                (s.to_owned(), false)
            } else if let Some(s) = full.strip_prefix("refs/remotes/") {
                if !include_remote || s.ends_with("/HEAD") {
                    continue;
                }
                (s.to_owned(), true)
            } else {
                continue;
            };
            let target = self.peel_to_commit(target).unwrap_or(target);
            out.push(BranchInfo {
                is_head: head_name.as_deref() == Some(full.as_str()),
                name: short,
                full_name: full,
                target,
                is_remote,
            });
        }
        Ok(out)
    }

    /// Tags as `(short name, target object)`.
    pub fn tags(&self) -> Result<Vec<(String, ObjectId)>> {
        Ok(self
            .all_refs()?
            .into_iter()
            .filter_map(|(full, id)| full.strip_prefix("refs/tags/").map(|s| (s.to_owned(), id)))
            .collect())
    }

    /// Follow tag objects until a commit is reached.
    pub fn peel_to_commit(&self, id: ObjectId) -> Result<ObjectId> {
        let object = self.git.find_object(id)?;
        Ok(object.peel_to_kind(gix::object::Kind::Commit)?.id)
    }

    /// The object a reference points to, if it exists.
    pub fn ref_target(&self, full_name: &str) -> Result<Option<ObjectId>> {
        let Some(mut reference) = self.git.try_find_reference(full_name)? else {
            return Ok(None);
        };
        match reference.target() {
            gix::refs::TargetRef::Object(id) => Ok(Some(id.to_owned())),
            gix::refs::TargetRef::Symbolic(_) => Ok(Some(reference.peel_to_id()?.detach())),
        }
    }

    /// Create or move a reference. `expected` guards against concurrent modification:
    /// `Some(None)` = must not exist, `Some(Some(id))` = must currently point to `id`,
    /// `None` = no check.
    pub fn set_ref(
        &self,
        full_name: &str,
        target: ObjectId,
        expected: Option<Option<ObjectId>>,
        reflog: &str,
    ) -> Result<()> {
        let name: gix::refs::FullName =
            full_name.try_into().with_context(|| format!("invalid ref name {full_name}"))?;
        let previous = match expected {
            None => PreviousValue::Any,
            Some(None) => PreviousValue::MustNotExist,
            Some(Some(id)) => PreviousValue::MustExistAndMatch(gix::refs::Target::Object(id)),
        };
        self.git
            .edit_reference(RefEdit::update(name, target, previous, reflog))
            .with_context(|| format!("could not update {full_name}"))?;
        Ok(())
    }

    /// Let the reference `full_name` stand for `target`.
    pub fn set_symbolic_ref(&self, full_name: &str, target: &str, reflog: &str) -> Result<()> {
        let full = |name: &str| -> Result<gix::refs::FullName> {
            name.try_into().with_context(|| format!("invalid ref name {name}"))
        };
        let log = LogChange { mode: RefLog::AndReference, force_create_reflog: false, message: reflog.into() };
        let edit = RefEdit::update_with_log(
            full(full_name)?,
            gix::refs::Target::Symbolic(full(target)?),
            PreviousValue::Any,
            log,
        );
        self.git.edit_reference(edit).with_context(|| format!("could not update {full_name}"))?;
        Ok(())
    }

    /// Delete a reference (and its reflog). `expected` works as in [`Repo::set_ref`].
    pub fn delete_ref(&self, full_name: &str, expected: Option<ObjectId>) -> Result<()> {
        let name: gix::refs::FullName =
            full_name.try_into().with_context(|| format!("invalid ref name {full_name}"))?;
        let previous = match expected {
            None => PreviousValue::MustExist,
            Some(id) => PreviousValue::MustExistAndMatch(gix::refs::Target::Object(id)),
        };
        self.git
            .edit_reference(RefEdit::new(name, Change::Delete { expected: previous, log: RefLog::AndReference }))
            .with_context(|| format!("could not delete {full_name}"))?;
        Ok(())
    }

    /// Apply many ref updates/deletions in one transaction. `None` deletes.
    pub fn set_refs(&self, edits: &[(String, Option<ObjectId>)], reflog: &str) -> Result<()> {
        // `x` can only be made once `x/y` is gone, and the other way round. So such a deletion comes before the others, and
        // is taken back if they fail.
        let made: BTreeMap<String, ()> =
            edits.iter().filter(|(_, target)| target.is_some()).map(|(name, _)| (name.clone(), ())).collect();
        let (first, rest): (Vec<_>, Vec<_>) =
            edits.iter().cloned().partition(|(name, target)| target.is_none() && in_the_way(&made, name).is_some());
        if first.is_empty() {
            return self.edit_refs(edits, reflog);
        }
        let before =
            first.iter().map(|(name, _)| Ok((name.clone(), self.ref_target(name)?))).collect::<Result<Vec<_>>>()?;
        self.edit_refs(&first, reflog)?;
        self.edit_refs(&rest, reflog).inspect_err(|_| {
            let _ = self.edit_refs(&before, reflog);
        })
    }

    fn edit_refs(&self, edits: &[(String, Option<ObjectId>)], reflog: &str) -> Result<()> {
        let mut out = Vec::new();
        for (full, target) in edits {
            let name: gix::refs::FullName =
                full.as_str().try_into().with_context(|| format!("invalid ref name {full}"))?;
            out.push(match target {
                Some(id) => RefEdit::update(name, *id, PreviousValue::Any, reflog),
                None => RefEdit::new(name, Change::Delete { expected: PreviousValue::Any, log: RefLog::AndReference }),
            });
        }
        if !out.is_empty() {
            self.git.edit_references(out)?;
        }
        Ok(())
    }

    /// Update whatever `HEAD` points to (the current branch, or `HEAD` itself when detached).
    pub fn update_head_target(&self, new: ObjectId, expected: Option<ObjectId>, reflog: &str) -> Result<()> {
        let previous = match expected {
            Some(id) => PreviousValue::MustExistAndMatch(gix::refs::Target::Object(id)),
            None => PreviousValue::MustNotExist,
        };
        self.git
            .edit_reference(RefEdit::update("HEAD".try_into().expect("valid"), new, previous, reflog).with_deref(true))
            .context("could not update HEAD")?;
        Ok(())
    }

    /// The default branch to compare against: `init.defaultBranch`, else `main`, else `master`.
    pub fn default_branch(&self) -> Result<Option<String>> {
        let configured = self.git.config_snapshot().string("init.defaultBranch").map(|s| s.to_string());
        for candidate in configured.into_iter().chain(["main".to_owned(), "master".to_owned()]) {
            if self.ref_target(&format!("refs/heads/{candidate}"))?.is_some() {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }
}

impl Repo {
    /// Rename a branch like `git branch -m`: the new branch inherits the old one's reflog, and
    /// `HEAD` follows if it pointed at the old branch.
    pub fn rename_branch(&self, old_full: &str, new_full: &str) -> Result<()> {
        let target = self.ref_target(old_full)?.with_context(|| format!("branch '{}' not found", shorten(old_full)))?;
        if self.ref_target(new_full)?.is_some() {
            bail!("a branch named '{}' already exists", shorten(new_full));
        }
        let logs = self.common_dir().join("logs");
        let old_log = std::fs::read(logs.join(old_full)).ok();
        let msg = format!("Branch: renamed {old_full} to {new_full}");
        self.set_ref(new_full, target, Some(None), &msg)?;
        if let Some(old) = old_log {
            // Keep the history: old entries first, then the rename entry gix just wrote.
            let new_path = logs.join(new_full);
            let created = std::fs::read(&new_path).unwrap_or_default();
            let mut merged = old;
            merged.extend_from_slice(&created);
            if let Some(parent) = new_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&new_path, merged)?;
        }
        let head_follows = matches!(self.head_state()?, crate::HeadState::Branch { ref name, .. } if name == old_full);
        if head_follows {
            self.set_head_symbolic(new_full, &msg)?;
        }
        self.delete_ref(old_full, Some(target))?;
        // Its settings move with the branch: the upstreams, the description and what others keep there.
        let config = self.config_path(crate::config::Scope::Local)?;
        // (What is left of a deleted branch with the new name would get mixed with them, or even count instead.)
        crate::config::remove_section_in_file(&config, "branch", Some(shorten(new_full)))?;
        crate::config::rename_subsection_in_file(&config, "branch", shorten(old_full), shorten(new_full))?;
        Ok(())
    }
}

/// What the configuration says about a branch, such as its upstream.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BranchSettings {
    pub branch: String,
    /// The sections, as they are written there.
    pub text: String,
}

impl Repo {
    /// Remove what the configuration says about `branch`, which is deleted, as Git does: a new branch of that name has
    /// nothing to do with it. [`Self::take_branch_settings`] returns it.
    pub fn forget_branch(&self, branch: &str) -> Result<()> {
        let config = self.config_path(crate::config::Scope::Local)?;
        if let Some(text) = crate::config::take_section_in_file(&config, "branch", Some(branch))? {
            let settings = BranchSettings { branch: branch.to_owned(), text };
            self.branch_settings.lock().unwrap_or_else(|e| e.into_inner()).push(settings);
        }
        Ok(())
    }

    /// What [`Self::forget_branch`] removed, on this handle since the last call.
    pub fn take_branch_settings(&self) -> Vec<BranchSettings> {
        std::mem::take(&mut *self.branch_settings.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Put back what was removed, unless there is something newer about the branch.
    pub fn restore_branch_settings(&self, settings: &BranchSettings) -> Result<()> {
        let config = self.config_path(crate::config::Scope::Local)?;
        let prefix = format!("branch.{}.", settings.branch);
        if crate::config::list_file(&config)?.iter().any(|(key, _)| key.starts_with(&prefix)) {
            return Ok(());
        }
        crate::config::append_in_file(&config, &settings.text)
    }
}

impl Repo {
    /// How many commits `a` has that `b` doesn't (ahead), and vice versa (behind).
    pub fn ahead_behind(&self, a: ObjectId, b: ObjectId) -> Result<(usize, usize)> {
        Ok((self.commits_since(&[a], &[b])?.len(), self.commits_since(&[b], &[a])?.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_can_be_in_the_way_of_another() {
        let names = ["refs/heads/a", "refs/heads/b-", "refs/heads/b/c"];
        let refs = BTreeMap::from(names.map(|name| (name.to_owned(), ())));
        for (name, expected) in [
            ("refs/heads/a", None),
            ("refs/heads/ab", None),
            ("refs/heads/a/x", Some("refs/heads/a")),
            ("refs/heads/a/x/y", Some("refs/heads/a")),
            ("refs/heads/b", Some("refs/heads/b/c")),
            ("refs/heads/b/d", None),
        ] {
            assert_eq!(in_the_way(&refs, name).map(String::as_str), expected, "{name}");
        }
    }

    #[test]
    fn a_ref_can_take_the_place_of_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), Some("main")).unwrap();
        let config = repo.config_path(crate::config::Scope::Local).unwrap();
        for (key, value) in [("user.name", "T"), ("user.email", "t@e"), ("core.logAllRefUpdates", "always")] {
            crate::config::set_in_file(&config, key, value).unwrap();
        }
        repo.reload().unwrap();
        let id = repo.write_blob(b"x").unwrap();
        let set = |edits: &[(&str, bool)]| {
            let edits: Vec<_> =
                edits.iter().map(|(name, is_there)| ((*name).to_owned(), is_there.then_some(id))).collect();
            repo.set_refs(&edits, "test")
        };
        let names = || repo.all_refs().unwrap().into_keys().collect::<Vec<_>>();
        set(&[("refs/x/a", true), ("refs/x/z", true)]).unwrap();
        set(&[("refs/x/a", false), ("refs/x/a/b", true), ("refs/x/z", false)]).unwrap();
        assert_eq!(names(), ["refs/x/a/b"]);
        set(&[("refs/x/a", true), ("refs/x/a/b", false)]).unwrap();
        assert_eq!(names(), ["refs/x/a"]);
        // If the rest fails, the one that was in the way is still there.
        assert!(set(&[("refs/x/a", false), ("refs/x/a/b", true), ("refs/x/not valid", true)]).is_err());
        assert_eq!(names(), ["refs/x/a"]);
    }
}
