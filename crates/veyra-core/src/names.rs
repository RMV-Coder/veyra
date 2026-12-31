//! What the names stand for that are typed after a command: `HEAD:./a`, `A...B`, `A^!`.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};
use gix::object::Kind;

use crate::Repo;
use crate::listing::path_in_tree;
use crate::log::{Revisions, is_shorthand};
use crate::pretty::Person;

/// What a name stands for, see [`Repo::named`].
#[derive(Debug, Clone)]
pub enum Named {
    Commits(Revisions),
    File(ObjectId),
    Folder(ObjectId),
}

/// An annotated tag, see [`Repo::tags_at`].
#[derive(Debug, Clone)]
pub struct Tag {
    pub(crate) name: BString,
    /// Very old tags have none.
    pub(crate) tagger: Option<Person>,
    /// With the signature, if there is one.
    pub(crate) message: Option<BString>,
}

/// The trees that `diff` compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffSides {
    /// `None` if nothing is named.
    pub old: Option<ObjectId>,
    /// `None` if it is what is checked out, or staged.
    pub new: Option<ObjectId>,
    /// `A...B` has other merge bases than the one in `old`.
    pub is_ambiguous: bool,
}

impl Repo {
    /// The object that a name typed in the directory `cwd` stands for. Unlike with [`Self::rev_parse`], `HEAD:./x` and `:../x`
    /// start in that directory, and the error says what is missing: the commit, or the file in it.
    pub fn rev_parse_in(&self, cwd: &Path, name: &str) -> Result<ObjectId> {
        let Some((of, path)) = split_path(name) else { return self.rev_parse(name) };
        let is_in_index = of.is_empty() || of.starts_with(':');
        if !is_in_index && self.is_partial() {
            self.ensure_trees(self.rev_parse_tree(of)?)?;
        }
        let dir = self.folder_of(cwd);
        let starts_here = path.starts_with("./")
            || path.starts_with("../")
            || (cfg!(windows) && (path.starts_with(".\\") || path.starts_with("..\\")));
        let from_top = match starts_here {
            true => path_in_tree(&dir, path).with_context(|| format!("'{path}' is outside the repository"))?,
            false => path.to_owned(),
        };
        let bare = from_top.strip_suffix('/').unwrap_or(&from_top);
        if let Ok(id) = self.rev_parse(&format!("{of}:{bare}"))
            && (bare == from_top || self.git.find_header(id).is_ok_and(|object| object.kind() != Kind::Blob))
        {
            return Ok(id);
        }
        if !is_in_index {
            self.rev_parse_tree(of)?;
        }
        let mut versions = Vec::new();
        if is_in_index {
            let index = self.load_index()?;
            let entries = index.entries().iter().filter(|entry| entry.path(&index) == bare);
            versions.extend(entries.map(|entry| format!("`:{}:{bare}`", entry.stage_raw())));
        }
        let place = if is_in_index { "the index".to_owned() } else { format!("'{of}'") };
        let mut err = format!("there is no '{path}' in {place}");
        if !versions.is_empty() {
            err = format!("there is no '{name}'\n  hint: the index has {} of this file", versions.join(", "));
        } else if !starts_here && !dir.is_empty() && self.rev_parse(&format!("{of}:{dir}/{bare}")).is_ok() {
            err.push_str(&format!("\n  hint: the one in this folder is `{of}:./{path}`"));
        }
        Err(anyhow!(err))
    }

    /// The directory `cwd` as it is called in a tree. Empty at the top, and where there is no working tree.
    pub fn folder_of(&self, cwd: &Path) -> String {
        let is_in_worktree = self.git.workdir().is_some();
        let dir = is_in_worktree.then(|| self.to_repo_path(cwd, ".").ok()).flatten();
        dir.unwrap_or_default().to_string()
    }

    /// What `name`, typed in the directory `cwd`, stands for.
    pub fn named(&self, cwd: &Path, name: &str) -> Result<Named> {
        let object = match split_path(name) {
            Some(_) => self.rev_parse_in(cwd, name)?,
            None => match self.revisions(name) {
                Ok(commits) => return Ok(Named::Commits(commits)),
                Err(err) => self.rev_parse(name).map_err(|_| err)?,
            },
        };
        let (_, object) = self.tags_at(object)?;
        self.ensure_objects([object])?;
        Ok(match self.git.find_header(object).with_context(|| format!("'{name}' isn't in this repository"))?.kind() {
            Kind::Blob => Named::File(object),
            Kind::Tree => Named::Folder(object),
            // The commit of a submodule can be here too.
            Kind::Commit | Kind::Tag => {
                Named::Commits(Revisions { tips: vec![self.peel_to_commit(object)?], ..Default::default() })
            }
        })
    }

    /// The annotated tags at `object`, a tag of a tag before the one that it is for, and what is behind them.
    pub fn tags_at(&self, mut object: ObjectId) -> Result<(Vec<Tag>, ObjectId)> {
        let mut tags = Vec::new();
        loop {
            self.ensure_objects([object])?;
            if self.git.find_header(object).with_context(|| format!("{object} isn't in this repository"))?.kind()
                != Kind::Tag
            {
                return Ok((tags, object));
            }
            let raw = self.git.find_object(object)?;
            let tag = gix::objs::TagRef::from_bytes(&raw.data, self.object_hash())
                .with_context(|| format!("the tag {object} is damaged"))?;
            let tagger = tag.tagger()?.map(|tagger| -> Result<_> {
                let time = tagger.time()?;
                let (name, email) = (tagger.name.to_owned(), tagger.email.to_owned());
                Ok(Person { name, email, seconds: time.seconds, offset: time.offset })
            });
            // (The parsed message is without the signature.)
            let message = raw.data.split_once_str("\n\n").map(|(_, message)| message.into());
            tags.push(Tag { name: tag.name.to_owned(), tagger: tagger.transpose()?, message });
            object = tag.target();
        }
    }

    /// What `diff` compares if it gets these names in the directory `cwd`. `A..B` is the same as `A B`. `A...B` is what B changed
    /// since it left A, and `A^!` what the commit A changed. In a range, an end without a name is HEAD.
    pub fn diff_sides(&self, cwd: &Path, names: &[String]) -> Result<DiffSides> {
        let tree = |name: &str| -> Result<ObjectId> {
            let name = if name.is_empty() { "HEAD" } else { name };
            let object = self.rev_parse_in(cwd, name)?;
            self.rev_parse_tree(&object.to_string())
                .map_err(|_| anyhow!("'{name}' is a file, not a commit or a folder"))
        };
        let trees =
            |commits: Vec<ObjectId>| commits.into_iter().map(|id| self.commit_tree_id(id)).collect::<Result<Vec<_>>>();
        let (mut from, mut to) = (Vec::new(), Vec::new());
        for name in names {
            // (The dots can also be in the name of a file, or in the text that a commit is searched by.)
            if name.contains("...")
                && let Ok(Revisions { tips, hidden, .. }) = self.revisions(name)
                && let [_, tip] = tips[..]
            {
                let (a, b) = name.split_once("...").unwrap_or_default();
                if names.len() > 1 {
                    bail!("'{name}' already says what to compare\n  hint: put `--` before paths");
                }
                let Some(base) = hidden.first() else {
                    bail!("'{name}' has no merge base: these have nothing in common\n  hint: `{a}..{b}` compares them");
                };
                let [old, new] = [*base, tip].map(|id| self.commit_tree_id(id));
                return Ok(DiffSides { old: Some(old?), new: Some(new?), is_ambiguous: hidden.len() > 1 });
            }
            let range = name.split_once("..").filter(|_| name != "..").map(|(a, b)| Ok((tree(a)?, tree(b)?)));
            match range {
                Some(Ok((a, b))) => {
                    from.push(a);
                    to.push(b);
                }
                _ if is_shorthand(name) => {
                    let commits = self.revisions(name)?;
                    from.extend(trees(commits.hidden)?);
                    to.extend(trees(commits.tips)?);
                }
                range => to.push(tree(name).map_err(|err| range.and_then(Result::err).unwrap_or(err))?),
            }
        }
        let (old, new) = match (&from[..], &to[..]) {
            ([], []) => (None, None),
            ([one], []) | ([], [one]) => (Some(*one), None),
            ([a], [b]) | ([], [a, b]) => (Some(*a), Some(*b)),
            ([_, _, ..], [_]) if names.len() == 1 => {
                let name = names[0].trim_end_matches("^!");
                bail!(
                    "'{name}' is a merge\n  hint: `{name}^-1` is what it changed for its first parent, `{name}^-2` for the second"
                )
            }
            _ => bail!("too many revisions: `diff` compares two"),
        };
        Ok(DiffSides { old, new, is_ambiguous: false })
    }
}

/// The two parts of a name like `HEAD:a/b` or `:2:a/b`: what the path is in, without the colon after it, and the path. `None` for
/// all others, such as `HEAD^{/fix: that}` or `:/fix`, which look for a commit by its message.
pub fn split_path(name: &str) -> Option<(&str, &str)> {
    if let Some(rest) = name.strip_prefix(':') {
        return match rest.as_bytes() {
            [b'/', ..] => None,
            [b'0'..=b'3', b':', ..] => Some((&name[..2], &name[3..])),
            _ => Some(("", rest)),
        };
    }
    let mut depth = 0;
    let colon = name.bytes().position(|c| {
        match c {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        c == b':' && depth == 0
    })?;
    Some((&name[..colon], &name[colon + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_comes_after_the_first_colon() {
        for (name, parts) in [
            ("HEAD:a/b", Some(("HEAD", "a/b"))),
            ("HEAD:", Some(("HEAD", ""))),
            ("HEAD:a:b", Some(("HEAD", "a:b"))),
            ("HEAD^{/fix: that}", None),
            ("HEAD^{/fix: that}:a", Some(("HEAD^{/fix: that}", "a"))),
            ("main@{12:30}:a", Some(("main@{12:30}", "a"))),
            (":a", Some(("", "a"))),
            (":2:a", Some((":2", "a"))),
            (":4:a", Some(("", "4:a"))),
            (":2a", Some(("", "2a"))),
            (":./a", Some(("", "./a"))),
            (":", Some(("", ""))),
            (":/fix: that", None),
            ("main", None),
        ] {
            assert_eq!(split_path(name), parts, "{name}");
        }
    }
}
