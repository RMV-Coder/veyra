//! Remotes: configuration and clone (through gitoxide's protocol implementation). Fetch is in [`crate::fetch`], and push
//! in [`crate::push`].

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::ByteSlice;

use crate::Repo;

/// How a fetch or clone treats history depth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Depth {
    /// Keep the shallow boundary where it is (a full repository stays full).
    #[default]
    Unchanged,
    /// Have only the last `n` commits of each fetched branch (`--depth n`).
    Last(u32),
    /// Fetch the rest of the history (`--unshallow`).
    Unshallow,
}

/// `url` as it is shown: without a password, and for HTTP without the user, which can be an access token. What is shown can end
/// up in the log of a CI run. Something else can stand before it, as in `--option=<url>`.
pub fn without_login(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_owned() };
    let (host, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let path = without_login(path);
    let Some((login, host)) = host.rsplit_once('@') else { return format!("{scheme}://{host}{path}") };
    let is_http = ["http", "https"].iter().any(|http| scheme.to_ascii_lowercase().ends_with(http));
    match login.split(':').next() {
        Some(user) if !is_http => format!("{scheme}://{user}@{host}{path}"),
        _ => format!("{scheme}://{host}{path}"),
    }
}

/// `text` with every URL in it as [`without_login`] shows it.
pub fn without_logins(text: &str) -> String {
    text.split_inclusive(char::is_whitespace).map(without_login).collect()
}

impl Depth {
    pub(crate) fn shallow(self) -> Result<gix::remote::fetch::Shallow> {
        use gix::remote::fetch::Shallow;
        Ok(match self {
            Depth::Unchanged => Shallow::NoChange,
            Depth::Last(n) => {
                Shallow::DepthAtRemote(std::num::NonZeroU32::new(n).context("--depth must be at least 1")?)
            }
            // Git's --unshallow is a deepen by the largest possible amount.
            Depth::Unshallow => Shallow::Deepen(i32::MAX as u32),
        })
    }
}

/// A remote ref: `(name, id, peeled id when it's an annotated tag)`; no id when unborn.
pub type RemoteRef = (String, Option<ObjectId>, Option<ObjectId>);
use crate::config;

/// A configured remote.
#[derive(Debug, Clone)]
pub struct RemoteInfo {
    pub name: String,
    pub fetch_url: Option<String>,
    pub push_url: Option<String>,
}

static NEVER_INTERRUPT: AtomicBool = AtomicBool::new(false);

impl Repo {
    /// All configured remotes.
    pub fn remotes(&self) -> Result<Vec<RemoteInfo>> {
        let mut out = Vec::new();
        for name in self.git.remote_names() {
            let name = name.to_str_lossy().into_owned();
            let fetch_url = self.config_get(&format!("remote.{name}.url"));
            let push_url = self.config_get(&format!("remote.{name}.pushurl")).or_else(|| fetch_url.clone());
            out.push(RemoteInfo { name, fetch_url, push_url });
        }
        Ok(out)
    }

    /// `git remote add <name> <url>` with the default fetch refspec.
    pub fn remote_add(&self, name: &str, url: &str) -> Result<()> {
        if name.is_empty() || name.contains(['/', ' ', '\\']) || name.starts_with('-') {
            bail!("'{name}' is not a valid remote name");
        }
        if self.remotes()?.iter().any(|r| r.name == name) {
            bail!("remote '{name}' already exists");
        }
        let path = self.config_path(config::Scope::Local)?;
        config::set_in_file(&path, &format!("remote.{name}.url"), url)?;
        config::set_in_file(&path, &format!("remote.{name}.fetch"), &format!("+refs/heads/*:refs/remotes/{name}/*"))?;
        Ok(())
    }

    /// `git remote remove <name>`: drop the config section and its remote-tracking refs.
    pub fn remote_remove(&self, name: &str) -> Result<()> {
        let path = self.config_path(config::Scope::Local)?;
        if !config::remove_section_in_file(&path, "remote", Some(name))? {
            bail!("no such remote: '{name}'");
        }
        let prefix = format!("refs/remotes/{name}/");
        let refs = self.read_refs()?;
        let doomed: Vec<(String, Option<gix::ObjectId>)> = (refs.plain.into_keys().chain(refs.symbolic.into_keys()))
            .filter(|r| r.starts_with(&prefix))
            .map(|r| (r, None))
            .collect();
        self.set_refs(&doomed, &format!("remote: remove {name}"))?;
        Ok(())
    }

    /// The configured remote `name`.
    pub(crate) fn find_remote(&self, name: &str) -> Result<gix::Remote<'_>> {
        use gix::refspec::parse::Operation;
        self.git.find_remote(name).map_err(|err| {
            // gitoxide reads all refspecs of the remote, but doesn't say which one is wrong.
            for (key, operation) in [("fetch", Operation::Fetch), ("push", Operation::Push)] {
                let setting = format!("remote.{name}.{key}");
                for refspec in self.config_strings(&setting) {
                    if let Err(err) = gix::refspec::parse(refspec.as_str().into(), operation) {
                        return anyhow!("{setting} is '{refspec}', which isn't a valid refspec: {err}");
                    }
                }
            }
            anyhow!("no such remote '{name}': {err}")
        })
    }

    /// The refs a remote advertises (`git ls-remote`): `(name, id, peeled id of a tag)`.
    /// `remote` is a configured remote's name or a URL.
    pub fn remote_refs(&self, remote: &str) -> Result<Vec<RemoteRef>> {
        let handle = self.with_absolute_path(self.remote_or_url(remote)?)?;
        let connection = handle
            .connect(gix::remote::Direction::Fetch)
            .with_context(|| format!("could not connect to '{}'", without_login(remote)))?;
        let options =
            gix::remote::ref_map::Options { prefix_from_spec_as_filter_on_remote: false, ..Default::default() };
        let (map, _) = connection
            .ref_map(gix::progress::Discard, options)
            .with_context(|| format!("could not list the refs of '{}'", without_login(remote)))?;
        use gix::protocol::handshake::Ref;
        let mut out: Vec<RemoteRef> = map
            .remote_refs
            .iter()
            .map(|r| match r {
                Ref::Peeled { full_ref_name, tag, object } => (full_ref_name.to_string(), Some(*tag), Some(*object)),
                Ref::Direct { full_ref_name, object } => (full_ref_name.to_string(), Some(*object), None),
                Ref::Symbolic { full_ref_name, tag, object, .. } => {
                    (full_ref_name.to_string(), Some(tag.unwrap_or(*object)), tag.map(|_| *object))
                }
                Ref::Unborn { full_ref_name, .. } => (full_ref_name.to_string(), None, None),
            })
            .collect();
        out.sort_by(|a, b| (a.0 != "HEAD", &a.0).cmp(&(b.0 != "HEAD", &b.0)));
        Ok(out)
    }

    /// Clone `url` into `path` without checking anything out (no index, empty worktree).
    pub fn clone_from_no_checkout(url: &str, path: &Path) -> Result<Repo> {
        Self::clone_from_no_checkout_with(url, path, Depth::Unchanged)
    }

    /// Like [`Repo::clone_from_no_checkout`], optionally shallow.
    pub fn clone_from_no_checkout_with(url: &str, path: &Path, depth: Depth) -> Result<Repo> {
        if path.exists() && std::fs::read_dir(path).map(|mut d| d.next().is_some()).unwrap_or(false) {
            bail!("destination path '{}' already exists and is not an empty directory", path.display());
        }
        std::fs::create_dir_all(path).with_context(|| format!("could not create {}", path.display()))?;
        let mut prepare = gix::prepare_clone(url, path)
            .with_context(|| format!("could not prepare clone of {}", without_login(url)))?
            .with_shallow(depth.shallow()?);
        let (repo, _) = prepare
            .fetch_only(gix::progress::Discard, &NEVER_INTERRUPT)
            .with_context(|| format!("could not fetch {}", without_login(url)))?;
        let repo = Repo::from_gix(repo);
        repo.note_default_branch_of_clone()?;
        Ok(repo)
    }

    /// Clone `url` into `path` and check out the default branch.
    pub fn clone_from(url: &str, path: &Path) -> Result<Repo> {
        Self::clone_from_with(url, path, Depth::Unchanged)
    }

    /// Like [`Repo::clone_from`], optionally shallow (`--depth`).
    pub fn clone_from_with(url: &str, path: &Path, depth: Depth) -> Result<Repo> {
        if path.exists() && std::fs::read_dir(path).map(|mut d| d.next().is_some()).unwrap_or(false) {
            bail!("destination path '{}' already exists and is not an empty directory", path.display());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
        }
        let mut prepare = gix::prepare_clone(url, path)
            .with_context(|| format!("could not prepare clone of {}", without_login(url)))?
            .with_shallow(depth.shallow()?);
        let (mut checkout, _) = prepare
            .fetch_then_checkout(gix::progress::Discard, &NEVER_INTERRUPT)
            .with_context(|| format!("could not fetch {}", without_login(url)))?;
        let (repo, _) = checkout
            .main_worktree(gix::progress::Discard, &NEVER_INTERRUPT)
            .context("could not check out the working tree")?;
        let repo = Repo::from_gix(repo);
        repo.note_default_branch_of_clone()?;
        Ok(repo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_is_shown_without_what_is_secret() {
        for (url, shown) in [
            ("https://user:secret@host/a.git", "https://host/a.git"),
            ("https://token@host:8080/a.git", "https://host:8080/a.git"),
            ("HTTP://user:p@ss@host", "HTTP://host"),
            ("https://host/a@b.git", "https://host/a@b.git"),
            ("https://host/a?x=y@z", "https://host/a?x=y@z"),
            ("ssh://git:secret@host:22/a.git", "ssh://git@host:22/a.git"),
            ("ssh://git@host/a.git", "ssh://git@host/a.git"),
            ("git@host:a/b.git", "git@host:a/b.git"),
            ("file:///C:/a@b", "file:///C:/a@b"),
            ("../a@b", "../a@b"),
            ("--url=https://token@host/a", "--url=https://host/a"),
            ("url.https://token@host/.insteadOf", "url.https://host/.insteadOf"),
            ("https://a:b@host/https://c:d@host/e", "https://host/https://host/e"),
        ] {
            assert_eq!(without_login(url), shown, "{url}");
            assert_eq!(without_logins(url), shown, "{url}");
        }
        let text = "see  https://me:secret@host/a,\nssh://git:secret@host and me@example.com ";
        assert_eq!(without_logins(text), "see  https://host/a,\nssh://git@host and me@example.com ");
    }
}
