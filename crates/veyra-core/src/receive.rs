//! Getting objects from another repository. gitoxide connects, speaks the protocol and stores the pack. What to ask for
//! is decided here.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};
use gix::negotiate::{Algorithm, Graph, Negotiator};
use gix::objs::tree::EntryKind;
use gix::progress::Discard;
use gix::protocol::fetch::{Arguments, Negotiate, Response, negotiate};
use gix::protocol::handshake::Ref;
use gix::protocol::transport::client::TransportWithoutIO;
use gix::protocol::transport::client::blocking_io::Transport;
use gix::remote::Direction;

use crate::Repo;
use crate::remote::Depth;

static NEVER: AtomicBool = AtomicBool::new(false);

/// What Veyra calls itself when it talks to servers.
fn agent() -> (&'static str, Option<String>) {
    ("agent", Some(format!("veyra/{}", env!("CARGO_PKG_VERSION"))))
}

/// A ref of another repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefThere {
    pub name: String,
    pub id: ObjectId,
    /// What an annotated tag is about.
    pub peeled: Option<ObjectId>,
}

/// The refs of another repository, in the order in which it lists them.
#[derive(Debug, Clone, Default)]
pub(crate) struct RefsThere {
    pub refs: Vec<RefThere>,
    /// The branch that is checked out there, even if it has no commits yet.
    pub head: Option<String>,
    /// Names that aren't UTF-8 or that no ref can have.
    pub unusable: Vec<String>,
}

impl RefsThere {
    fn read(listed: Vec<Ref>) -> RefsThere {
        let mut out = RefsThere::default();
        for listed in listed {
            let (name, id, peeled, target) = match listed {
                Ref::Peeled { full_ref_name, tag, object } => (full_ref_name, Some(tag), Some(object), None),
                Ref::Direct { full_ref_name, object } => (full_ref_name, Some(object), None, None),
                Ref::Symbolic { full_ref_name, target, tag, object } => {
                    (full_ref_name, Some(tag.unwrap_or(object)), tag.map(|_| object), Some(target))
                }
                Ref::Unborn { full_ref_name, target } => (full_ref_name, None, None, Some(target)),
            };
            let usable = name.to_str().ok().filter(|_| gix::validate::reference::name(name.as_bstr()).is_ok());
            let Some(name) = usable else {
                out.unusable.push(name.to_str_lossy().into_owned());
                continue;
            };
            if name == "HEAD" {
                out.head = target.and_then(|target| target.to_str().ok().map(str::to_owned));
            }
            if let Some(id) = id {
                out.refs.push(RefThere { name: name.to_owned(), id, peeled });
            }
        }
        out
    }
}

/// Which objects to get. Everything that they need comes along.
#[derive(Debug, Clone, Default)]
pub(crate) struct Wanted<'a> {
    pub ids: &'a [ObjectId],
    /// Commits that are here with everything they need, so that nothing is sent twice.
    pub tips: &'a [ObjectId],
    /// Those of them that the other side has, too.
    pub common: &'a [ObjectId],
    /// The filter of a partial clone: `blob:none`, `blob:limit=1m` or `tree:0`.
    pub filter: Option<&'a str>,
    /// Also get annotated tags of the commits that are sent.
    pub tags: bool,
    pub depth: Depth,
}

/// Agrees with the other side on what is missing here.
struct Negotiation<'a, 'find, 'cache> {
    wanted: &'a Wanted<'a>,
    negotiator: Box<dyn Negotiator>,
    graph: Graph<'find, 'cache>,
    can_filter: bool,
}

impl Negotiate for Negotiation<'_, '_, '_> {
    fn mark_complete_and_common_ref(&mut self) -> gix::Result<negotiate::Action> {
        for id in self.wanted.common {
            self.negotiator.known_common(*id, &mut self.graph)?;
        }
        for id in self.wanted.tips {
            self.negotiator.add_tip(*id, &mut self.graph)?;
        }
        Ok(negotiate::Action::MustNegotiate { remote_ref_target_known: Vec::new() })
    }

    fn add_wants(&mut self, arguments: &mut Arguments, _known: &[bool]) -> bool {
        for id in self.wanted.ids {
            arguments.want(id);
        }
        if let Some(filter) = self.wanted.filter {
            self.can_filter = arguments.can_use_filter();
            if self.can_filter {
                arguments.filter(filter);
            }
        }
        if self.wanted.tags && arguments.can_use_include_tag() {
            arguments.use_include_tag();
        }
        !self.wanted.ids.is_empty()
    }

    fn one_round(
        &mut self,
        state: &mut negotiate::one_round::State,
        arguments: &mut Arguments,
        previous: Option<&Response>,
    ) -> gix::Result<(negotiate::Round, bool)> {
        negotiate::one_round(&mut *self.negotiator, &mut self.graph, state, arguments, previous)
    }
}

/// A connection to another repository.
pub(crate) struct Source<'remote, 'repo> {
    repo: &'repo Repo,
    connection: gix::remote::Connection<'remote, 'static, 'repo, Box<dyn Transport + Send>>,
    handshake: gix::protocol::Handshake,
    /// What messages call it.
    label: String,
    /// Does it have the objects that this partial clone lacks?
    is_promisor: bool,
}

impl Repo {
    /// The remote `name`, or if there is none, the repository at that URL or path.
    pub(crate) fn remote_or_url(&self, name: &str) -> Result<gix::Remote<'_>> {
        match self.find_remote(name) {
            Ok(remote) => Ok(remote),
            Err(err) if self.git.remote_names().iter().any(|known| known == name) => Err(err),
            Err(_) => {
                let remote = self.git.remote_at(name).map_err(|err| {
                    anyhow!("'{}' is neither a remote nor a URL: {err}", crate::remote::without_login(name))
                })?;
                // (A plain word is most likely a remote's name with a typo, unless it is a folder.)
                let is_word = !name.contains(['/', '\\', ':']);
                if is_word && self.path_of(&remote)?.is_some_and(|path| !path.exists()) {
                    bail!("no such remote '{name}'\n  hint: veyra remote add {name} <url>");
                }
                Ok(remote)
            }
        }
    }

    /// Where the repository of `remote` is, if its URL is a path. That counts from the top of the worktree.
    fn path_of(&self, remote: &gix::Remote<'_>) -> Result<Option<PathBuf>> {
        let Some(url) = remote.url(Direction::Fetch).filter(|url| url.scheme == gix::url::Scheme::File) else {
            return Ok(None);
        };
        let top = std::path::absolute(self.git.workdir().unwrap_or(self.git.git_dir()))?;
        Ok(Some(repository_at(top.join(gix::path::from_bstr(url.path.as_bstr())?))))
    }

    /// `remote`, but if its URL is a path, that is an absolute one: paths count from the top of the worktree, whatever the
    /// current directory is. Like Git, it takes `x.git` for `x` if there is no repository `x`.
    pub(crate) fn with_absolute_path<'repo>(&'repo self, remote: gix::Remote<'repo>) -> Result<gix::Remote<'repo>> {
        let Some(place) = self.path_of(&remote)? else { return Ok(remote) };
        let is_absolute = |url: &gix::Url| gix::path::from_bstr(url.path.as_bstr()).is_ok_and(|path| path == place);
        if remote.url(Direction::Fetch).is_some_and(is_absolute) {
            return Ok(remote);
        }
        let url = gix::path::to_unix_separators_on_windows(gix::path::into_bstr(place)?).into_owned();
        Ok(self.git.remote_at_without_url_rewrite(url.as_bstr())?)
    }

    /// Connect to `remote`. Its settings are those of the one called `name`, if it has a name, and messages call it `label`.
    pub(crate) fn connect<'remote, 'repo>(
        &'repo self,
        remote: &'remote gix::Remote<'repo>,
        name: Option<&str>,
        label: &str,
    ) -> Result<Source<'remote, 'repo>> {
        let mut connection =
            remote.connect(Direction::Fetch).with_context(|| format!("could not connect to '{label}'"))?;
        let authenticate = connection.configured_credentials_for_current_url();
        let transport = connection.transport_mut();
        let url = transport.to_url().into_owned();
        if let Some(options) = self.git.transport_options(url.as_bstr(), name.map(|name| name.as_bytes().as_bstr()))? {
            transport.configure(&*options).with_context(|| format!("could not set up the connection to '{label}'"))?;
        }
        let service = gix::protocol::transport::Service::UploadPack;
        let handshake = gix::protocol::handshake(&mut *transport, service, authenticate, Vec::new(), &mut Discard)
            .with_context(|| format!("could not talk to '{label}' (git-upload-pack)"))?;
        let ours = self.object_hash().to_string();
        let theirs = handshake.capabilities.capability("object-format").and_then(|c| c.value().map(|v| v.to_string()));
        if let Some(theirs) = theirs.filter(|theirs| *theirs != ours) {
            bail!("'{label}' names its objects by {theirs}, and this repository by {ours}, so they can't share any");
        }
        let is_promisor = name.is_some_and(|name| {
            self.promisor_remote().is_some_and(|promisor| promisor == name)
                || self.config_bool(&format!("remote.{name}.promisor")).unwrap_or(false)
        });
        Ok(Source { repo: self, connection, handshake, label: label.to_owned(), is_promisor })
    }

    /// Is everything here that `ids` need? `complete` are commits that have it all.
    ///
    /// A fetch that was interrupted can leave objects without what they need, and later ones must not take those for granted.
    pub(crate) fn has_all_of(&self, ids: &[ObjectId], complete: &[ObjectId]) -> bool {
        self.lacks_nothing(ids, complete).unwrap_or(false)
    }

    fn lacks_nothing(&self, ids: &[ObjectId], complete: &[ObjectId]) -> Result<bool> {
        use gix::objs::Kind;
        let mut seen = HashSet::new();
        let (mut commits, mut trees) = (Vec::new(), Vec::new());
        let mut ids = ids.to_vec();
        while let Some(id) = ids.pop() {
            let object = self.git.find_object(id)?;
            match object.kind {
                Kind::Commit => commits.push(id),
                Kind::Tag => ids.push(object.into_tag().target_id()?.detach()),
                Kind::Tree => trees.push(id),
                Kind::Blob => {}
            }
        }
        for info in self.git.rev_walk(commits).with_hidden(complete.iter().copied()).all()? {
            let tree = self.commit_tree_id(info.map_err(|err| anyhow!("{err}"))?.id)?;
            trees.push(tree);
        }
        // (A partial clone gets the others when they are needed.)
        if self.is_partial() {
            return Ok(true);
        }
        while let Some(id) = trees.pop() {
            if !seen.insert(id) {
                continue;
            }
            for entry in self.git.find_tree(id)?.iter() {
                let entry = entry?;
                let id = entry.oid().to_owned();
                match entry.mode().kind() {
                    EntryKind::Tree => trees.push(id),
                    EntryKind::Commit => {}
                    _ if seen.insert(id) && !self.git.has_object(id) => return Ok(false),
                    _ => {}
                }
            }
        }
        Ok(true)
    }
}

impl Source<'_, '_> {
    /// Does it have the objects that this partial clone lacks?
    pub fn is_promisor(&self) -> bool {
        self.is_promisor
    }

    /// The refs that are there. Most servers only list those that start with one of `prefixes`.
    pub fn refs(&mut self, prefixes: impl IntoIterator<Item = BString>) -> Result<RefsThere> {
        let listed = match self.handshake.refs.take() {
            Some(listed) => listed,
            None => {
                let mut wanted = gix::protocol::ls_refs::RefPrefixes::new();
                wanted.extend(prefixes);
                gix::protocol::LsRefsCommand::new(Some(wanted), &self.handshake.capabilities, agent())
                    .invoke_blocking(self.connection.transport_mut(), &mut Discard, false)
                    .with_context(|| format!("could not list the refs of '{}'", self.label))?
            }
        };
        Ok(RefsThere::read(listed))
    }

    /// Get objects. Gives `false` if the server can't filter them, so that all of them came. (Servers that speak an old
    /// protocol only answer once.)
    pub fn receive(&mut self, wanted: &Wanted) -> Result<bool> {
        if wanted.ids.is_empty() {
            return Ok(true);
        }
        let repo = self.repo;
        let cache = repo.git.commit_graph_if_enabled().ok().flatten();
        let mut negotiation = Negotiation {
            wanted,
            negotiator: Algorithm::Consecutive.into_negotiator(),
            graph: repo.git.revision_graph(cache.as_ref()),
            can_filter: true,
        };
        let pack_dir = repo.common_dir().join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir)?;
        let objects = repo.git.objects.clone().into_arc()?;
        let is_promisor = self.is_promisor;
        gix::protocol::fetch(
            &mut negotiation,
            |reader, progress, interrupt| -> gix::Result<bool> {
                let outcome = gix::odb::pack::Bundle::write_to_directory(
                    reader,
                    Some(&pack_dir),
                    progress,
                    interrupt,
                    Some(objects),
                    repo.object_hash(),
                    Default::default(),
                )
                .map_err(|err| {
                    gix::Error::from_error(std::io::Error::other(format!("could not store the received pack: {err}")))
                })?;
                if let Some(keep) = &outcome.keep_path {
                    let _ = std::fs::remove_file(keep);
                }
                // Like Git, mark packs from a promisor remote: objects they reference may be missing on purpose
                // (`git fsck` and `git gc` rely on this marker).
                if is_promisor && let Some(data) = &outcome.data_path {
                    let _ = std::fs::write(data.with_extension("promisor"), "");
                }
                Ok(true)
            },
            Discard,
            &NEVER,
            gix::protocol::fetch::Context {
                handshake: &mut self.handshake,
                transport: self.connection.transport_mut(),
                user_agent: agent(),
                trace_packetlines: false,
            },
            gix::protocol::fetch::Options {
                shallow_file: repo.git.shallow_file()?,
                shallow: &wanted.depth.shallow()?,
                tags: gix::remote::fetch::Tags::None,
                reject_shallow_remote: false,
            },
        )
        .map_err(|err| anyhow!("fetching from '{}' failed: {err}", self.label))?;
        Ok(negotiation.can_filter)
    }
}

/// `path`, or `path` with `.git` added if that is a repository and `path` is none.
fn repository_at(path: PathBuf) -> PathBuf {
    let is_repository = |dir: &Path| [dir, &dir.join(".git")].into_iter().any(|dir| gix::discover::is_git(dir).is_ok());
    if path.is_file() || is_repository(&path) {
        return path;
    }
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".git");
    Some(path.with_file_name(name)).filter(|other| is_repository(other)).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_can_leave_out_the_ending() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["both", "both.git", "only.git", "folder.git", "file.git"] {
            Repo::init(&at(name), Some("main")).unwrap();
        }
        std::fs::create_dir(at("folder")).unwrap();
        std::fs::write(at("file"), "").unwrap();
        for (path, found) in [
            ("both", "both"),
            ("both.git", "both.git"),
            ("both/.git", "both/.git"),
            ("only", "only.git"),
            ("only/", "only.git"),
            ("only.git", "only.git"),
            ("folder", "folder.git"),
            ("file", "file"),
            ("nothing", "nothing"),
        ] {
            assert_eq!(repository_at(at(path)), at(found), "{path}");
        }
    }
}
