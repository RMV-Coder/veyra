//! Where a branch left its upstream, also if the upstream was rewritten since.
//!
//! If somebody force-pushes, commits that are gone there are still below ours here. A plain comparison takes them for ours,
//! and a rebase would bring them back. The reflog of the upstream says that they were part of it once.

use std::collections::HashSet;

use anyhow::{Context, Result};
use gix::ObjectId;
use gix::bstr::ByteSlice;

use crate::Repo;

impl Repo {
    /// Where the history of `head` left that of the ref `upstream`, by all that this ref was at. `None` if there is no such
    /// ref, or if its reflog doesn't say it.
    pub fn fork_point(&self, upstream: &str, head: ObjectId) -> Result<Option<ObjectId>> {
        let Ok(name) = <&gix::refs::PartialNameRef>::try_from(upstream) else { return Ok(None) };
        let Some(reference) = self.git.try_find_reference(name)? else { return Ok(None) };
        let mut was_at: HashSet<ObjectId> =
            self.ref_target(&reference.name().as_bstr().to_str_lossy())?.into_iter().collect();
        let mut log = reference.log_iter();
        let cannot = || format!("could not read the reflog of '{upstream}'");
        for (i, line) in log.all().with_context(cannot)?.into_iter().flatten().enumerate() {
            // (A line that can't be read says nothing.)
            let Ok(line) = line else { continue };
            // The oldest line also says what was before.
            was_at.extend((i == 0).then(|| line.previous_oid()));
            was_at.insert(line.new_oid());
        }
        // Old commits may be gone.
        let was_at: Vec<ObjectId> = was_at.into_iter().filter(|id| self.git.find_commit(*id).is_ok()).collect();
        let bases = self.git.merge_bases_many(head, &was_at)?;
        Ok(match bases[..] {
            [base] if was_at.contains(&base.detach()) => Some(base.detach()),
            _ => None,
        })
    }

    /// The full name of the ref here that `branch` follows, or `None` if it follows none.
    pub fn upstream_of(&self, branch: &str) -> Result<Option<String>> {
        let [remote, name] = ["remote", "merge"].map(|key| self.config_get(&format!("branch.{branch}.{key}")));
        match (remote, name) {
            (Some(remote), Some(name)) if remote == "." => Ok(Some(name)),
            (Some(remote), Some(name)) => self.follower_of(&remote, &name),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stash::tests::Fixture;

    #[test]
    fn the_reflog_says_where_a_branch_began() {
        let fx = Fixture::new();
        let head = || fx.repo.head_commit_id().unwrap().unwrap();
        let base = head();
        let old = fx.commit(&[("a", "old\n")]);
        let mine = fx.commit(&[("b", "mine\n")]);
        fx.repo.reset(base, crate::checkout::ResetMode::Hard).unwrap();
        let new = fx.commit(&[("c", "new\n")]);
        const UP: &str = "refs/remotes/origin/main";
        let set = |to: ObjectId| {
            let from = fx.repo.ref_target(UP).unwrap();
            fx.repo.set_ref(UP, to, Some(from), "test").unwrap();
        };
        let point = |of: ObjectId| fx.repo.fork_point("origin/main", of).unwrap();

        assert_eq!(point(mine), None, "there is no such ref");
        assert_eq!(fx.repo.fork_point("HEAD~1", new).unwrap(), None, "that is no ref");
        // It was at `new` only, so that `mine` began elsewhere.
        set(new);
        assert_eq!((point(mine), point(new)), (None, Some(new)));
        // The oldest line of the reflog begins with `old`.
        set(old);
        set(new);
        let log = fx.repo.common_dir().join("logs").join(UP);
        let lines = std::fs::read_to_string(&log).unwrap();
        assert_eq!(point(mine), Some(old));
        std::fs::write(&log, lines.lines().last().unwrap().to_owned() + "\n").unwrap();
        assert_eq!(point(mine), Some(old));
        // Lines that say nothing.
        let gone = lines.replace(&old.to_string(), &"1".repeat(40));
        std::fs::write(&log, format!("nonsense\n{gone}")).unwrap();
        assert_eq!(point(mine), None);
        std::fs::remove_file(&log).unwrap();
        assert_eq!((point(mine), point(new)), (None, Some(new)));
        // What has nothing of its own begins where it is.
        set(mine);
        assert_eq!((point(mine), point(old)), (Some(mine), None));

        // Two commits are the last ones that both have.
        let [x, y] = [("x", "x\n"), ("y", "y\n")].map(|file| {
            fx.repo.reset(base, crate::checkout::ResetMode::Hard).unwrap();
            fx.commit(&[file])
        });
        let [theirs, ours] = [(x, y), (y, x)].map(|(first, second)| {
            fx.repo.reset(first, crate::checkout::ResetMode::Hard).unwrap();
            fx.repo.merge(second, "other", crate::merge::FastForward::Never).unwrap();
            head()
        });
        std::fs::remove_file(&log).unwrap();
        fx.repo.set_ref("refs/remotes/origin/other", theirs, None, "test").unwrap();
        assert_eq!(fx.repo.fork_point("origin/other", ours).unwrap(), None);
    }
}
