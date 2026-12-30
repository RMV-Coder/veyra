//! `FETCH_HEAD`: what the last fetch brought, and what of it `veyra merge FETCH_HEAD` and `veyra pull` merge.

use anyhow::{Context, Result};
use gix::ObjectId;

use crate::Repo;

/// A line of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedHead {
    pub id: ObjectId,
    /// Is it to be merged?
    pub for_merge: bool,
    /// What it is, and where it is from: `branch 'main' of ../remote`.
    pub description: String,
}

impl FetchedHead {
    /// `name` is the full name of the ref there, or an id. `url` is shown as [`shown_url`] gives it.
    pub fn new(id: ObjectId, for_merge: bool, name: &str, url: &str) -> FetchedHead {
        let kinds = [("refs/heads/", "branch "), ("refs/tags/", "tag "), ("refs/remotes/", "remote-tracking branch ")];
        let description = match kinds.iter().find_map(|(above, kind)| Some((kind, name.strip_prefix(above)?))) {
            Some((kind, short)) => format!("{kind}'{short}' of {url}"),
            None if name == "HEAD" => url.to_owned(),
            None => format!("'{name}' of {url}"),
        };
        FetchedHead { id, for_merge, description }
    }

    fn read(line: &str) -> Option<FetchedHead> {
        let mut parts = line.splitn(3, '\t');
        let id = ObjectId::from_hex(parts.next()?.as_bytes()).ok()?;
        let for_merge = parts.next()?.is_empty();
        Some(FetchedHead { id, for_merge, description: parts.next()?.to_owned() })
    }
}

/// `url` as Git names it in messages: without a login, a slash at the end, and `.git`.
pub fn shown_url(url: &str) -> String {
    let url = match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let rest = rest[..host].rfind('@').map_or(rest, |at| &rest[at + 1..]);
            format!("{scheme}://{rest}")
        }
        // `user@host:path`
        None => match url.split_once(':') {
            Some((host, path)) if !host.contains('/') => {
                format!("{}:{path}", host.rsplit_once('@').map_or(host, |(_, host)| host))
            }
            _ => url.to_owned(),
        },
    };
    let url = url.trim_end_matches('/');
    url.strip_suffix(".git").filter(|rest| !rest.is_empty()).unwrap_or(url).to_owned()
}

impl Repo {
    /// Say what a fetch brought. What is to be merged comes first.
    pub(crate) fn write_fetched_heads(&self, heads: &[FetchedHead]) -> Result<()> {
        let mut text = String::new();
        for for_merge in [true, false] {
            for head in heads.iter().filter(|head| head.for_merge == for_merge) {
                let mark = if for_merge { "" } else { "not-for-merge" };
                text += &format!("{}\t{mark}\t{}\n", head.id, head.description);
            }
        }
        std::fs::write(self.git_dir().join("FETCH_HEAD"), text).context("could not write FETCH_HEAD")
    }

    /// What the last fetch brought. Empty if there was none.
    pub fn fetched_heads(&self) -> Result<Vec<FetchedHead>> {
        let text = match std::fs::read(self.git_dir().join("FETCH_HEAD")) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).context("could not read FETCH_HEAD"),
        };
        Ok(String::from_utf8_lossy(&text).lines().filter_map(FetchedHead::read).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_shown_as_in_git() {
        for (url, shown) in [
            ("../o.git", "../o"),
            ("../o.git///", "../o"),
            ("../o", "../o"),
            ("./../o.git", "./../o"),
            ("../o.git/.", "../o.git/."),
            (".", "."),
            ("C:/a/o.git", "C:/a/o"),
            ("../a@b/o.git", "../a@b/o"),
            ("file:///C:/a/o.git", "file:///C:/a/o"),
            ("ssh://git:secret@host/o.git", "ssh://host/o"),
            ("ssh://git@host:22/a/o.git/", "ssh://host:22/a/o"),
            ("https://token@host/o.git", "https://host/o"),
            ("https://host/a@b.git", "https://host/a@b"),
            ("git@host:a/o.git", "host:a/o"),
            ("host:o.git", "host:o"),
        ] {
            assert_eq!(shown_url(url), shown, "{url}");
        }
    }

    #[test]
    fn a_line_says_what_it_is() {
        let id = ObjectId::null(gix::hash::Kind::Sha1);
        for (name, description) in [
            ("refs/heads/a/b", "branch 'a/b' of ../o"),
            ("refs/tags/v1", "tag 'v1' of ../o"),
            ("refs/remotes/z/y", "remote-tracking branch 'z/y' of ../o"),
            ("refs/pull/1/head", "'refs/pull/1/head' of ../o"),
            ("HEAD", "../o"),
        ] {
            let head = FetchedHead::new(id, true, name, "../o");
            assert_eq!(head.description, description);
            assert_eq!(FetchedHead::read(&format!("{id}\t\t{description}")), Some(head));
        }
        assert!(!FetchedHead::read(&format!("{id}\tnot-for-merge\tbranch 'x' of ../o")).unwrap().for_merge);
        assert_eq!(FetchedHead::read("not an id\t\tbranch 'x' of ../o"), None);
    }
}
