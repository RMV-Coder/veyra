//! `push`: the client side of Git's `receive-pack` protocol, built on gitoxide's transport
//! and handshake (gitoxide itself has no push yet).
//!
//! Flow (see Git's `Documentation/gitprotocol-pack.txt`, section "Pushing Data To a Server"):
//!
//! 1. Handshake for `git-receive-pack` (protocol v0/v1 — v2 has no push). The server advertises
//!    its refs and capabilities. Authentication goes through the configured credential helpers.
//! 2. Plan: for every refspec, compare the remote's value with ours. Non-fast-forward updates, and tags
//!    that move, are rejected unless forced; `--force-with-lease` checks that the remote has what we expect.
//!    If one of the names is wrong, nothing is pushed at all.
//! 3. Send `<old> <new> <ref>` command pkt-lines, a flush, then a packfile with every object the
//!    remote is missing.
//! 4. Read the `report-status` response and update remote-tracking refs for what was accepted.
//!
//! The packfile is written without deltas for now (correct, but larger than Git's). Delta
//! compression via `gix-pack`'s output pipeline is a planned optimisation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind;
use gix::protocol::transport::client::blocking_io::Transport;
use gix::protocol::transport::client::{MessageKind, WriteMode};

use crate::Repo;

/// One ref to update on the remote.
#[derive(Debug, Clone, Default)]
pub struct PushSpec {
    /// Local source, resolved to an object (`None` deletes `dst`).
    pub src: Option<ObjectId>,
    /// The local ref that the source is, if it is one, e.g. `refs/heads/main`.
    pub src_ref: Option<String>,
    /// What the pre-push hook gets as the source, as in Git: the full name of the ref, or what was given (`HEAD`, `main~1`).
    pub src_name: String,
    /// Display name of the source (e.g. `main`).
    pub src_label: String,
    /// The remote ref: its full name, or a short one as it was given. What that means depends on the refs that are there.
    pub dst: String,
    /// Allow updates that aren't a fast-forward, and tags that move (`+refspec` or `--force`).
    pub force: bool,
    /// One of all tags (`--tags`). If another one is for the same remote ref, that one counts.
    pub implied: bool,
}

impl PushSpec {
    /// Push the local ref `full`, which points to `id`, to `dst`.
    pub fn of_ref(full: &str, id: ObjectId, dst: &str) -> PushSpec {
        PushSpec {
            src: Some(id),
            src_ref: Some(full.to_owned()),
            src_name: full.to_owned(),
            src_label: crate::refs::shorten(full).to_owned(),
            dst: dst.to_owned(),
            ..Default::default()
        }
    }
}

/// How to push.
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    pub leases: Vec<Lease>,
}

/// `--force-with-lease`: a remote ref is only changed, deleted or created if it is what we expect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// The remote ref, by its full or its short name. `None` is every ref that no other lease names.
    pub name: Option<String>,
    pub expected: Expected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expected {
    /// What our remote-tracking ref says.
    LastFetched,
    /// This object. For `None`, the ref doesn't exist yet.
    Object(Option<ObjectId>),
}

impl Lease {
    /// Read `<ref>` or `<ref>:<expected>`. Nothing after the colon means that the ref doesn't exist yet.
    pub fn parse(repo: &Repo, value: &str) -> Result<Lease> {
        let (name, expected) = match value.split_once(':') {
            None => (value, Expected::LastFetched),
            Some((name, "")) => (name, Expected::Object(None)),
            Some((name, rev)) => {
                // (The object of a full id doesn't have to be here.)
                let id = ObjectId::from_hex(rev.as_bytes())
                    .or_else(|_| repo.rev_parse(rev))
                    .map_err(|err| anyhow!("--force-with-lease={value}: {err:#}"))?;
                (name, Expected::Object((!id.is_null()).then_some(id)))
            }
        };
        Ok(Lease { name: Some(name.to_owned()), expected })
    }

    /// Whether this is for the remote ref with the full name `dst`.
    pub fn covers(&self, dst: &str) -> bool {
        self.name
            .as_deref()
            .is_none_or(|name| refs_named(name, |full| Ok(full == dst)).is_ok_and(|refs| !refs.is_empty()))
    }

    /// Why a push has to leave a remote ref alone that is `old` there and `fetched` in our remote-tracking ref.
    fn is_broken(&self, old: Option<ObjectId>, fetched: Option<ObjectId>) -> Option<String> {
        let short = crate::short;
        let why = match (self.expected, old) {
            (Expected::LastFetched, _) if fetched == old => return None,
            (Expected::LastFetched, _) if fetched.is_none() => {
                "there is no remote-tracking branch to compare it with".to_owned()
            }
            (Expected::LastFetched, None) => "it was deleted on the remote since your last fetch".to_owned(),
            (Expected::LastFetched, Some(_)) => "the remote changed since your last fetch".to_owned(),
            (Expected::Object(expected), _) if expected == old => return None,
            (Expected::Object(None), Some(old)) => format!("it exists on the remote already ({})", short(&old)),
            (Expected::Object(_), None) => "it doesn't exist on the remote".to_owned(),
            (Expected::Object(Some(expected)), Some(old)) => {
                format!("it is {} on the remote, not {}", short(&old), short(&expected))
            }
        };
        Some(format!("stale info: {why}"))
    }
}

/// What happened to one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefStatus {
    /// Nothing to do: the remote has it already, or, for a deletion, doesn't have it.
    UpToDate,
    /// Accepted by the remote (or would be, on a dry run).
    Updated {
        forced: bool,
    },
    Created,
    Deleted,
    /// Refused locally before sending (e.g. non-fast-forward).
    RejectedLocally(String),
    /// Refused by the remote, with its reason.
    RejectedByRemote(String),
}

#[derive(Debug, Clone)]
pub struct RefResult {
    pub dst: String,
    /// The local ref that the source is, if it is one ([`PushSpec::src_ref`]).
    pub src_ref: Option<String>,
    /// What the pre-push hook gets as the source ([`PushSpec::src_name`]).
    pub src_name: String,
    pub src_label: String,
    pub old: Option<ObjectId>,
    pub new: Option<ObjectId>,
    /// `--force` or `+` was given for it ([`PushSpec::force`]).
    pub force: bool,
    pub status: RefStatus,
}

impl RefResult {
    pub fn is_success(&self) -> bool {
        !matches!(self.status, RefStatus::RejectedLocally(_) | RefStatus::RejectedByRemote(_))
    }

    /// Whether something changes on the remote.
    pub fn is_change(&self) -> bool {
        matches!(self.status, RefStatus::Created | RefStatus::Updated { .. } | RefStatus::Deleted)
    }
}

#[derive(Debug, Clone, Default)]
pub struct PushOutcome {
    pub remote: String,
    /// What is pushed to, as it is shown: without a password.
    pub url: String,
    /// The same with everything, for the hook.
    pub full_url: String,
    /// The other push URLs of the remote. Git pushes to all of them, but Veyra only to the first.
    pub left_out: Vec<String>,
    pub results: Vec<RefResult>,
    pub objects_sent: usize,
    pub pack_bytes: u64,
    /// How many objects were sent as deltas.
    pub deltas: usize,
}

impl PushOutcome {
    pub fn all_succeeded(&self) -> bool {
        self.results.iter().all(RefResult::is_success)
    }
}

/// Writes through to `inner` while hashing everything written (for the pack trailer).
struct HashingWriter<W: Write> {
    inner: W,
    hasher: gix::hash::Hasher,
    written: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Encode one pkt-line (`0006a\n` style: 4 hex digits of total length, then the data).
pub fn pkt_line(data: &[u8]) -> Vec<u8> {
    let mut out = format!("{:04x}", data.len() + 4).into_bytes();
    out.extend_from_slice(data);
    out
}

/// Which objects to send, and good delta bases for them.
#[derive(Debug, Default)]
pub struct PackPlan {
    pub objects: Vec<ObjectId>,
    /// Object → the previous version of the same path (a delta base candidate).
    pub base_hints: HashMap<ObjectId, ObjectId>,
    /// Objects the remote is known to have (usable as bases of a thin pack).
    pub remote_has: HashSet<ObjectId>,
}

/// Blobs larger than this are sent whole (deltifying them costs too much memory and time).
const MAX_DELTA_SOURCE: usize = 32 * 1024 * 1024;
/// Longest allowed chain of deltas within one pack.
const MAX_DELTA_DEPTH: u32 = 16;

fn write_entry_header(w: &mut impl Write, type_code: u8, size: usize) -> std::io::Result<()> {
    // Type in bits 4-6 of the first byte, size as a little-endian base-128 varint.
    let mut size = size as u64;
    let mut header = Vec::with_capacity(10);
    let mut byte = (type_code << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        header.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    header.push(byte);
    w.write_all(&header)
}

/// Write a version-2 packfile containing `objects` without deltas. Returns the bytes written.
pub fn write_pack(repo: &Repo, objects: &[ObjectId], out: impl Write) -> Result<u64> {
    let plan = PackPlan { objects: objects.to_vec(), ..Default::default() };
    write_pack_with_deltas(repo, &plan, out).map(|(bytes, _)| bytes)
}

/// Write a version-2 packfile for `plan`, storing blobs as `REF_DELTA`s against their previous
/// version when that is much smaller. Bases are either in this pack or on the remote (a "thin"
/// pack, which receive-pack completes with `index-pack --fix-thin`). Returns (bytes, deltas).
pub fn write_pack_with_deltas(repo: &Repo, plan: &PackPlan, out: impl Write) -> Result<(u64, usize)> {
    let mut w = HashingWriter { inner: out, hasher: gix::hash::hasher(repo.object_hash()), written: 0 };
    w.write_all(b"PACK")?;
    w.write_all(&2u32.to_be_bytes())?;
    w.write_all(&(u32::try_from(plan.objects.len()).context("too many objects for one pack")?).to_be_bytes())?;
    let level = repo.git.pack_compression().unwrap_or_default();
    let in_pack: HashSet<ObjectId> = plan.objects.iter().copied().collect();
    let mut depth: HashMap<ObjectId, u32> = HashMap::new();
    let mut deltas = 0usize;
    for id in &plan.objects {
        let object = repo.git.find_object(*id).with_context(|| format!("object {id} is missing locally"))?;
        let type_code: u8 = match object.kind {
            gix::objs::Kind::Commit => 1,
            gix::objs::Kind::Tree => 2,
            gix::objs::Kind::Blob => 3,
            gix::objs::Kind::Tag => 4,
        };

        // Try a delta against the hinted base.
        let mut delta_entry: Option<(ObjectId, Vec<u8>)> = None;
        if object.kind == gix::objs::Kind::Blob
            && object.data.len() <= MAX_DELTA_SOURCE
            && let Some(base_id) = plan.base_hints.get(id)
            && (plan.remote_has.contains(base_id) || in_pack.contains(base_id))
            && depth.get(base_id).copied().unwrap_or(0) < MAX_DELTA_DEPTH
            && let Ok(base) = repo.git.find_object(*base_id)
            && base.kind == gix::objs::Kind::Blob
            && base.data.len() <= MAX_DELTA_SOURCE
            && let Some(delta) = crate::delta::create(&base.data, &object.data)
            && delta.len() < object.data.len() / 2
        {
            debug_assert_eq!(crate::delta::apply(&base.data, &delta).as_deref(), Some(&object.data[..]));
            delta_entry = Some((*base_id, delta));
        }

        match delta_entry {
            Some((base_id, delta)) => {
                write_entry_header(&mut w, 7, delta.len())?;
                w.write_all(base_id.as_bytes())?;
                let mut deflate = gix::zlib::stream::deflate::Write::new(&mut w, level);
                deflate.write_all(&delta)?;
                deflate.flush()?;
                drop(deflate);
                depth.insert(*id, depth.get(&base_id).copied().unwrap_or(0) + 1);
                deltas += 1;
            }
            None => {
                write_entry_header(&mut w, type_code, object.data.len())?;
                let mut deflate = gix::zlib::stream::deflate::Write::new(&mut w, level);
                deflate.write_all(&object.data)?;
                deflate.flush()?;
                drop(deflate);
            }
        }
    }
    let digest = std::mem::replace(&mut w.hasher, gix::hash::hasher(repo.object_hash())).try_finalize()?;
    w.inner.write_all(digest.as_bytes())?;
    w.inner.flush()?;
    Ok((w.written + digest.as_bytes().len() as u64, deltas))
}

impl Repo {
    /// Objects reachable from `wants` that are not reachable from `haves` (approximated, like
    /// Git, by excluding everything in the trees of the boundary commits).
    pub fn objects_to_send(&self, wants: &[ObjectId], haves: &[ObjectId]) -> Result<Vec<ObjectId>> {
        Ok(self.pack_plan(wants, haves)?.objects)
    }

    /// Like [`Repo::objects_to_send`], plus delta-base hints for the pack writer.
    pub fn pack_plan(&self, wants: &[ObjectId], haves: &[ObjectId]) -> Result<PackPlan> {
        let mut out = Vec::new();
        let mut seen: HashSet<ObjectId> = HashSet::new();

        // Annotated tags among the wants travel as themselves.
        let mut commit_wants = Vec::new();
        for want in wants {
            let mut id = *want;
            loop {
                let object = self.git.find_object(id)?;
                match object.kind {
                    gix::objs::Kind::Tag => {
                        if !haves.contains(&id) && seen.insert(id) {
                            out.push(id);
                        }
                        id = object.into_tag().target_id()?.detach();
                    }
                    gix::objs::Kind::Commit => {
                        commit_wants.push(id);
                        break;
                    }
                    gix::objs::Kind::Tree | gix::objs::Kind::Blob => {
                        self.collect_tree_objects(id, &mut seen, &mut out)?;
                        break;
                    }
                }
            }
        }
        if commit_wants.is_empty() {
            return Ok(PackPlan { objects: out, ..Default::default() });
        }

        let hidden: Vec<ObjectId> = haves
            .iter()
            .copied()
            .filter(|h| self.git.has_object(h))
            .filter_map(|h| self.peel_to_commit(h).ok())
            .collect();
        let walk = self.git.rev_walk(commit_wants).with_hidden(hidden.iter().copied()).all()?;
        let mut new_commits = Vec::new();
        let mut new_set = HashSet::new();
        for info in walk {
            let info = info.map_err(|e| anyhow!("history traversal failed: {e}"))?;
            new_set.insert(info.id);
            new_commits.push(info.id);
        }

        // Everything in the trees of commits the remote already has (the boundary) is known there.
        let mut known: HashSet<ObjectId> = HashSet::new();
        let mut boundary: Vec<ObjectId> = Vec::new();
        for c in &new_commits {
            for p in self.commit_info(*c)?.parents {
                if !new_set.contains(&p) && self.git.has_object(p) {
                    boundary.push(p);
                }
            }
        }
        boundary.sort();
        boundary.dedup();
        for b in boundary {
            let tree = self.commit_tree_id(b)?;
            let mut sink = Vec::new();
            self.collect_tree_objects(tree, &mut known, &mut sink)?;
        }

        seen.extend(known.iter().copied());
        let mut base_hints = HashMap::new();
        for c in &new_commits {
            if seen.insert(*c) {
                out.push(*c);
            }
            let info = self.commit_info(*c)?;
            self.collect_tree_objects(info.tree, &mut seen, &mut out)?;
            // The previous version of each changed path is a natural delta base.
            if let Some(parent) = info.parents.first().filter(|p| self.git.has_object(*p)) {
                let old_tree = self.git.find_tree(self.commit_tree_id(*parent)?)?;
                let new_tree = self.git.find_tree(info.tree)?;
                if let Ok(changes) = self.git.diff_tree_to_tree(Some(&old_tree), Some(&new_tree), None) {
                    use gix::object::tree::diff::ChangeDetached as C;
                    for change in changes {
                        match change {
                            C::Modification { previous_id, id, .. } => {
                                base_hints.entry(id).or_insert(previous_id);
                            }
                            C::Rewrite { source_id, id, .. } => {
                                base_hints.entry(id).or_insert(source_id);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok(PackPlan { objects: out, base_hints, remote_has: known })
    }

    /// Add `tree` and everything below it to `out`, skipping objects already in `seen`.
    fn collect_tree_objects(
        &self,
        tree: ObjectId,
        seen: &mut HashSet<ObjectId>,
        out: &mut Vec<ObjectId>,
    ) -> Result<()> {
        if !seen.insert(tree) {
            return Ok(());
        }
        out.push(tree);
        let object = self.git.find_object(tree)?;
        if object.kind != gix::objs::Kind::Tree {
            return Ok(());
        }
        let tree_obj = object.into_tree();
        let entries: Vec<(EntryKind, ObjectId)> =
            tree_obj.decode()?.entries.iter().map(|e| (e.mode.kind(), e.oid.to_owned())).collect();
        for (kind, id) in entries {
            match kind {
                EntryKind::Tree => self.collect_tree_objects(id, seen, out)?,
                EntryKind::Commit => {} // submodule commits live in other repositories
                _ => {
                    if seen.insert(id) {
                        out.push(id);
                    }
                }
            }
        }
        Ok(())
    }

    /// Connect to `remote_name`, and decide what a push of `specs` changes there. [`PushPlan::send`] does it.
    pub fn plan_push(&self, remote_name: &str, specs: &[PushSpec], options: &PushOptions) -> Result<PushPlan<'_>> {
        use gix::protocol::transport::client::blocking_io::connect;

        let remote = self.find_remote(remote_name)?;
        let mut urls = remote.urls(gix::remote::Direction::Push);
        let url = urls.next().ok_or_else(|| anyhow!("remote '{remote_name}' has no URL"))?.to_owned();
        let shown = |url: &gix::Url| crate::remote::without_login(&url.to_bstring().to_str_lossy());
        let url_display = shown(&url);
        let left_out = urls.map(shown).collect();

        let ssh =
            if url.scheme == gix::url::Scheme::Ssh { self.git.ssh_connect_options()? } else { Default::default() };
        let mut transport = connect::connect(
            url.clone(),
            connect::Options { version: gix::protocol::transport::Protocol::V1, ssh, trace: false },
        )
        .with_context(|| format!("could not connect to {url_display}"))?;

        let (mut cascade, _, prompt) = self.git.config_snapshot().credential_helpers(url.clone())?;
        let authenticate = move |action| cascade.invoke(action, prompt.clone());
        let handshake = gix::protocol::handshake(
            &mut transport,
            gix::protocol::transport::Service::ReceivePack,
            authenticate,
            Vec::new(),
            &mut gix::progress::Discard,
        )
        .with_context(|| format!("could not talk to {url_display} (git-receive-pack)"))?;

        let mut remote_refs: BTreeMap<String, ObjectId> = BTreeMap::new();
        for r in handshake.refs.unwrap_or_default() {
            use gix::protocol::handshake::Ref;
            match r {
                Ref::Direct { full_ref_name, object } => {
                    remote_refs.insert(full_ref_name.to_string(), object);
                }
                Ref::Peeled { full_ref_name, tag, .. } => {
                    remote_refs.insert(full_ref_name.to_string(), tag);
                }
                Ref::Symbolic { .. } | Ref::Unborn { .. } => {}
            }
        }
        let caps = &handshake.capabilities;
        let has_cap = |name: &str| caps.contains(name);

        // ---- plan -----------------------------------------------------------------------
        let mut plan = PushPlan {
            repo: self,
            transport: Some(transport),
            haves: remote_refs.values().copied().collect(),
            atomic: has_cap("atomic"),
            quiet: has_cap("quiet"),
            outcome: PushOutcome {
                remote: remote_name.to_owned(),
                url: url_display,
                full_url: url.to_bstring().to_string(),
                left_out,
                ..Default::default()
            },
        };
        for (spec, dst) in destinations(specs, &remote_refs, remote_name)? {
            let old = remote_refs.get(&dst).copied();
            let fetched = tracking_ref(remote_name, &dst).map(|t| self.ref_target(&t)).transpose()?.flatten();
            // The first one that names the ref, or else one for all.
            let lease = options.leases.iter().filter(|l| l.covers(&dst)).min_by_key(|l| l.name.is_none());
            let broken = lease.and_then(|lease| lease.is_broken(old, fetched));
            let mut result = RefResult {
                dst,
                src_ref: spec.src_ref.clone(),
                src_name: spec.src_name.clone(),
                src_label: spec.src_label.clone(),
                old,
                new: spec.src,
                force: spec.force,
                status: RefStatus::UpToDate,
            };
            match (old, spec.src, broken) {
                (Some(old), Some(new), _) if old == new => {}
                (_, _, Some(why)) => result.status = RefStatus::RejectedLocally(why),
                (None, None, _) => {}
                (_, None, _) => {
                    if !has_cap("delete-refs") {
                        result.status = RefStatus::RejectedLocally("the remote does not allow deleting refs".into());
                    } else {
                        result.status = RefStatus::Deleted;
                    }
                }
                (None, Some(_), _) => result.status = RefStatus::Created,
                (Some(o), Some(n), _) => {
                    // Whoever has a tag keeps it, so one that moves is never a fast-forward.
                    let is_tag = result.dst.starts_with("refs/tags/");
                    let fast_forward = !is_tag && self.git.has_object(o) && self.is_ancestor(o, n).unwrap_or(false);
                    if fast_forward || spec.force || lease.is_some() {
                        result.status = RefStatus::Updated { forced: !fast_forward };
                    } else if is_tag {
                        result.status = RefStatus::RejectedLocally(
                            "already exists: others may have this tag, so it only moves with --force".into(),
                        );
                    } else if !self.git.has_object(o) {
                        result.status =
                            RefStatus::RejectedLocally("fetch first: the remote has commits you don't have".into());
                    } else {
                        result.status = RefStatus::RejectedLocally(
                            "non-fast-forward: pull (or merge) first, or use --force-with-lease".into(),
                        );
                    }
                }
            }
            plan.outcome.results.push(result);
        }
        Ok(plan)
    }
}

/// What a push changes on the remote, which is connected and waits. If this is dropped, nothing is sent.
pub struct PushPlan<'repo> {
    repo: &'repo Repo,
    /// `None` once the push was sent.
    transport: Option<Box<dyn Transport + Send>>,
    /// What the refs of the remote point to.
    haves: Vec<ObjectId>,
    /// The remote can do all of it or nothing.
    atomic: bool,
    quiet: bool,
    outcome: PushOutcome,
}

impl Drop for PushPlan<'_> {
    fn drop(&mut self) {
        // Tell receive-pack there is nothing to do (a lone flush), so it exits right away
        // instead of waiting for commands.
        if let Some(mut transport) = self.transport.take()
            && let Ok(request) = transport.request(WriteMode::Binary, MessageKind::Flush, false)
        {
            let (mut writer, _reader) = request.into_parts();
            let _ = writer.write_all(b"0000");
            let _ = writer.flush();
        }
    }
}

impl PushPlan<'_> {
    /// What becomes of each ref, if the remote accepts it.
    pub fn outcome(&self) -> &PushOutcome {
        &self.outcome
    }

    /// Whether there is anything to send.
    pub fn has_changes(&self) -> bool {
        self.outcome.results.iter().any(RefResult::is_change)
    }

    /// Send it, and update the remote-tracking refs for what the remote accepted, or had already.
    pub fn send(mut self) -> Result<PushOutcome> {
        let mut outcome = std::mem::take(&mut self.outcome);
        if outcome.results.iter().any(RefResult::is_change) {
            self.transmit(&mut outcome)?;
        }
        let mut tracking_edits = Vec::new();
        for result in outcome.results.iter().filter(|r| r.is_success()) {
            if let Some(tracking) = tracking_ref(&outcome.remote, &result.dst)
                && self.repo.ref_target(&tracking)? != result.new
            {
                tracking_edits.push((tracking, result.new));
            }
        }
        self.repo.set_refs(&tracking_edits, &format!("update by push to {}", outcome.remote))?;
        Ok(outcome)
    }

    /// Send the commands and objects, and read what the remote says about each ref.
    fn transmit(&mut self, outcome: &mut PushOutcome) -> Result<()> {
        let repo = self.repo;
        let commands: Vec<&RefResult> = outcome.results.iter().filter(|r| r.is_change()).collect();

        // ---- objects --------------------------------------------------------------------
        let wants: Vec<ObjectId> = commands.iter().filter_map(|c| c.new).collect();
        let plan = if wants.is_empty() { PackPlan::default() } else { repo.pack_plan(&wants, &self.haves)? };

        // ---- send -----------------------------------------------------------------------
        let null = ObjectId::null(repo.object_hash());
        let mut transport = self.transport.take().expect("a plan is only sent once");
        let request = transport
            .request(WriteMode::Binary, MessageKind::Flush, false)
            .with_context(|| format!("could not start the push to {}", outcome.url))?;
        let (mut writer, mut reader) = request.into_parts();
        let mut capabilities = vec!["report-status".to_owned()];
        if commands.len() > 1 && self.atomic {
            capabilities.push("atomic".into());
        }
        if self.quiet {
            capabilities.push("quiet".into());
        }
        capabilities.push(format!("agent=veyra/{}", env!("CARGO_PKG_VERSION")));
        for (i, RefResult { old, new, dst, .. }) in commands.iter().enumerate() {
            let mut line = format!("{} {} {dst}", old.unwrap_or(null), new.unwrap_or(null)).into_bytes();
            if i == 0 {
                line.push(0);
                line.extend_from_slice(capabilities.join(" ").as_bytes());
            }
            line.push(b'\n');
            writer.write_all(&pkt_line(&line))?;
        }
        writer.write_all(b"0000")?;
        if !wants.is_empty() {
            let (bytes, deltas) = write_pack_with_deltas(repo, &plan, &mut writer)?;
            outcome.pack_bytes = bytes;
            outcome.objects_sent = plan.objects.len();
            outcome.deltas = deltas;
        }
        writer.flush()?;
        drop(writer);

        // ---- report-status ----------------------------------------------------------------
        let mut statuses: BTreeMap<String, Result<(), String>> = BTreeMap::new();
        let mut line = String::new();
        let mut unpack_error = None;
        loop {
            line.clear();
            let n =
                reader.readline_str(&mut line).context("the remote closed the connection before reporting status")?;
            if n == 0 {
                break;
            }
            let text = line.trim_end_matches('\n');
            if let Some(rest) = text.strip_prefix("unpack ") {
                if rest != "ok" {
                    unpack_error = Some(rest.to_owned());
                }
            } else if let Some(r) = text.strip_prefix("ok ") {
                statuses.insert(r.to_owned(), Ok(()));
            } else if let Some(rest) = text.strip_prefix("ng ") {
                let (r, reason) = rest.split_once(' ').unwrap_or((rest, "rejected"));
                statuses.insert(r.to_owned(), Err(reason.to_owned()));
            }
        }
        if let Some(err) = unpack_error {
            bail!("the remote failed to unpack the objects: {err}");
        }

        for result in outcome.results.iter_mut().filter(|r| r.is_change()) {
            if let Some(Err(reason)) = statuses.get(&result.dst) {
                result.status = RefStatus::RejectedByRemote(reason.clone());
            }
        }
        Ok(())
    }
}

/// The refs that `specs` change on `remote`, which has the refs `there`.
///
/// What a push does on a remote can't be undone. So if one of the names is wrong, or could mean several refs, nothing is pushed
/// at all, as in Git.
fn destinations<'s>(
    specs: &'s [PushSpec],
    there: &BTreeMap<String, ObjectId>,
    remote: &str,
) -> Result<Vec<(&'s PushSpec, String)>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for spec in specs {
        let name = &spec.dst;
        let dst = match &refs_named(name, |full| Ok(there.contains_key(full)))?[..] {
            [full] => full.clone(),
            // A full name is clear, also if there is nothing to delete.
            [] if name.starts_with("refs/") => name.clone(),
            [] if spec.src.is_none() => {
                bail!("there is no '{name}' to delete on '{remote}', so nothing was changed there")
            }
            // It gets to be there what the source is here.
            [] => match spec.src_ref.as_deref().unwrap_or_default() {
                src if src.starts_with("refs/heads/") => format!("refs/heads/{name}"),
                src if src.starts_with("refs/tags/") => format!("refs/tags/{name}"),
                _ => bail!(
                    "there is no '{name}' on '{remote}' yet, and '{}' is neither a branch nor a tag, so nothing was \
                     changed there\n  hint: say what it should be: refs/heads/{name} or refs/tags/{name}",
                    spec.src_label
                ),
            },
            several => bail!(
                "'{name}' is more than one ref on '{remote}', so nothing was changed there\n  \
                 hint: say which one is meant: {}",
                several.join(" or ")
            ),
        };
        if seen.insert(dst.clone()) {
            out.push((spec, dst));
        } else if !spec.implied {
            bail!("'{dst}' is given twice, so nothing was changed on '{remote}'");
        }
    }
    Ok(out)
}

/// The refs that `name` can mean, of those that exist: as in Git, `x` is `refs/x`, `refs/tags/x` or `refs/heads/x`, and only if
/// there is none of them, a remote-tracking ref.
fn refs_named(name: &str, exists: impl Fn(&str) -> Result<bool>) -> Result<Vec<String>> {
    if name.starts_with("refs/") {
        return Ok(if exists(name)? { vec![name.to_owned()] } else { Vec::new() });
    }
    let mut found = Vec::new();
    for full in [format!("refs/{name}"), format!("refs/tags/{name}"), format!("refs/heads/{name}")] {
        if exists(&full)? {
            found.push(full);
        }
    }
    for full in [format!("refs/remotes/{name}"), format!("refs/remotes/{name}/HEAD")] {
        if found.is_empty() && exists(&full)? {
            found.push(full);
        }
    }
    Ok(found)
}

/// `refs/heads/x` on remote `origin` is tracked locally as `refs/remotes/origin/x`.
pub fn tracking_ref(remote: &str, dst: &str) -> Option<String> {
    dst.strip_prefix("refs/heads/").map(|b| format!("refs/remotes/{remote}/{b}"))
}

/// Read a refspec like `main`, `main:release`, `+main`, `:old-branch`, `HEAD`, `v1.0`, and look up its source.
pub fn parse_refspec(repo: &Repo, refspec: &str) -> Result<PushSpec> {
    let (force, spec) = match refspec.strip_prefix('+') {
        Some(s) => (true, s),
        None => (false, refspec),
    };
    // (The source can have a colon, too: `HEAD:a.txt`.)
    let (src, dst) = match spec.rsplit_once(':') {
        Some((s, d)) => (s, Some(d)),
        None => (spec, None),
    };
    match dst {
        None | Some("") if src.is_empty() => bail!("empty refspec"),
        Some("") => {
            bail!(
                "invalid refspec '{refspec}': nothing after the colon\n  hint: to push to the same name, leave the colon out"
            )
        }
        Some(dst) => {
            gix::validate::reference::name_partial(dst.into())
                .map_err(|err| anyhow!("invalid refspec '{refspec}': {err}"))?;
        }
        None => {}
    }
    let source = if src.is_empty() { PushSpec::default() } else { source(repo, src)? };
    let dst = match dst {
        Some(dst) => dst.to_owned(),
        None if !source.dst.is_empty() => source.dst.clone(),
        None if source.src_label == "HEAD" => {
            bail!("HEAD is detached; name the destination, e.g. HEAD:refs/heads/topic")
        }
        None => bail!("'{src}' is not a branch or tag; give a destination like {src}:refs/heads/<name>"),
    };
    Ok(PushSpec { dst, force, ..source })
}

/// What `src`, the source of a refspec, is here. `dst` is the ref of the same name, if that says where to push it.
fn source(repo: &Repo, src: &str) -> Result<PushSpec> {
    if src == "HEAD" || src == "@" {
        let src_name = "HEAD".to_owned();
        return match repo.head_state()? {
            crate::HeadState::Detached(id) => {
                Ok(PushSpec { src: Some(id), src_label: src_name.clone(), src_name, ..Default::default() })
            }
            crate::HeadState::Branch { name, target } => {
                let full = name.to_str_lossy();
                let Some(id) = target else {
                    bail!("'{}' has no commits yet, so there is nothing to push", crate::refs::shorten(&full));
                };
                Ok(PushSpec { src_name, ..PushSpec::of_ref(&full, id, &full) })
            }
        };
    }
    let is_name = gix::validate::reference::name_partial(src.into()).is_ok();
    let found = if is_name { refs_named(src, |full| Ok(local_ref(repo, full)?.is_some()))? } else { Vec::new() };
    match &found[..] {
        [] => {
            let id = repo.rev_parse(src)?;
            Ok(PushSpec { src: Some(id), src_name: src.into(), src_label: src.into(), ..Default::default() })
        }
        [full] => {
            let (id, leads_to) = local_ref(repo, full)?.with_context(|| format!("'{full}' is gone"))?;
            // (Git would push `origin/main` as `refs/remotes/origin/main`, which is hardly ever what is meant.)
            let is_clear = src.starts_with("refs/") || !full.starts_with("refs/remotes/");
            Ok(PushSpec::of_ref(full, id, if is_clear { &leads_to } else { "" }))
        }
        several => bail!("'{src}' is more than one ref here\n  hint: say which one is meant: {}", several.join(" or ")),
    }
}

/// The local ref `full`: its object, and its name, or for a symbolic one the name of the ref that it leads to.
fn local_ref(repo: &Repo, full: &str) -> Result<Option<(ObjectId, String)>> {
    // (`refs/stash` and others of one level aren't pushed by their names.)
    let Some((kind, _)) = full.strip_prefix("refs/").and_then(|rest| rest.split_once('/')) else { return Ok(None) };
    let Some(mut found) = repo.git.try_find_reference(full)? else { return Ok(None) };
    // Where the case of file names doesn't matter, `refs/heads/MAIN` also finds the file of `refs/heads/main`. But on the
    // remote it would be another branch.
    let refs = repo.git.references()?;
    if !refs.prefixed(format!("refs/{kind}/").as_str())?.flatten().any(|r| r.name().as_bstr() == full) {
        return Ok(None);
    }
    let id = found.follow_to_object()?.detach();
    Ok(Some((id, found.name().as_bstr().to_str_lossy().into_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stash::tests::Fixture;

    #[test]
    fn pkt_lines_have_a_hex_length_prefix() {
        assert_eq!(pkt_line(b"a\n"), b"0006a\n");
        assert_eq!(pkt_line(b""), b"0004");
    }

    #[test]
    fn a_refspec_needs_something_after_the_colon() {
        let fx = Fixture::new();
        let read = |refspec: &str| match parse_refspec(&fx.repo, refspec) {
            Ok(s) => Ok((s.src_ref, s.dst, s.force)),
            Err(err) => Err(err.to_string()),
        };
        for spec in ["main:", "+main:", "HEAD:", "refs/heads/main:"] {
            let err = read(spec).unwrap_err();
            assert!(err.contains(&format!("invalid refspec '{spec}': nothing after the colon")), "{err}");
        }
        for spec in ["", ":", "+", "+:"] {
            assert_eq!(read(spec).unwrap_err(), "empty refspec", "{spec}");
        }
        for spec in ["main:a..b", "main:refs/heads/", "main:/x", "main:@", ":a..b", "main:refs/heads/*"] {
            let err = read(spec).unwrap_err();
            assert!(err.contains(&format!("invalid refspec '{spec}'")), "{err}");
        }
        assert_eq!(read(":main").unwrap(), (None, "main".into(), false));
        let main = Some("refs/heads/main".to_owned());
        assert_eq!(read("HEAD").unwrap(), (main.clone(), "refs/heads/main".into(), false));
        assert_eq!(read("+HEAD:x").unwrap(), (main, "x".into(), true));
    }

    /// The source is one ref here, or something else that has an object. Without a colon it goes to the same name.
    #[test]
    fn a_source_is_one_local_ref_or_an_expression() {
        let fx = Fixture::new();
        let [old, new] = ["one\n", "two\n"].map(|text| {
            fx.commit(&[("a", text)]);
            fx.repo.rev_parse("HEAD").unwrap()
        });
        for (name, id) in [
            ("refs/heads/topic", old),
            ("refs/heads/both", old),
            ("refs/tags/both", new),
            ("refs/tags/v1", old),
            ("refs/foo/x", old),
            ("refs/remotes/origin/main", old),
            ("refs/remotes/origin/topic", new),
            ("refs/remotes/topic", new),
            ("refs/stash", new),
            ("refs/topic", new),
        ] {
            fx.repo.set_ref(name, id, None, "").unwrap();
        }
        let read = |refspec: &str| match parse_refspec(&fx.repo, refspec) {
            Ok(s) => Ok((s.src_ref.unwrap_or_default(), s.dst, s.src.unwrap())),
            Err(err) => Err(err.to_string()),
        };
        for (refspec, src_ref, dst, id) in [
            ("main", "refs/heads/main", "refs/heads/main", new),
            ("@", "refs/heads/main", "refs/heads/main", new),
            ("@:x", "refs/heads/main", "x", new),
            ("topic", "refs/heads/topic", "refs/heads/topic", old),
            ("heads/topic", "refs/heads/topic", "refs/heads/topic", old),
            ("heads/both", "refs/heads/both", "refs/heads/both", old),
            ("tags/both", "refs/tags/both", "refs/tags/both", new),
            ("refs/heads/both", "refs/heads/both", "refs/heads/both", old),
            ("v1", "refs/tags/v1", "refs/tags/v1", old),
            ("v1:v2", "refs/tags/v1", "v2", old),
            ("foo/x", "refs/foo/x", "refs/foo/x", old),
            ("origin/topic:x", "refs/remotes/origin/topic", "x", new),
            ("refs/remotes/origin/main", "refs/remotes/origin/main", "refs/remotes/origin/main", old),
            // No refs, but there is an object.
            ("main~1:x", "", "x", old),
            ("stash:x", "", "x", new),
            (&format!("{old}:refs/heads/x"), "", "refs/heads/x", old),
        ] {
            assert_eq!(read(refspec).unwrap(), (src_ref.to_owned(), dst.to_owned(), id), "{refspec}");
        }
        let blob = fx.repo.rev_parse("HEAD:a").unwrap();
        assert_eq!(read("HEAD:a:refs/tags/a").unwrap(), (String::new(), "refs/tags/a".into(), blob));
        for (refspec, says) in [
            ("both", "'both' is more than one ref here"),
            ("both", "refs/tags/both or refs/heads/both"),
            ("both:x", "'both' is more than one ref here"),
            ("nosuch", "unknown revision 'nosuch'"),
            ("refs/heads/nosuch:x", "unknown revision 'refs/heads/nosuch'"),
            ("main~9:x", "unknown revision 'main~9'"),
            ("main~1", "'main~1' is not a branch or tag; give a destination"),
            ("stash", "'stash' is not a branch or tag; give a destination"),
            ("origin/main", "'origin/main' is not a branch or tag; give a destination"),
            // On Windows and macOS, this finds the file of `main`.
            ("MAIN", "'MAIN'"),
            ("refs/heads/MAIN", "'refs/heads/MAIN'"),
        ] {
            let err = read(refspec).unwrap_err();
            assert!(err.contains(says), "{refspec}: {err}");
        }
    }

    /// `destinations` of `<source>:<destination>` on a remote with these refs. The source is a ref with its full name, something
    /// else (`HEAD~1`), or empty to delete.
    fn dsts(there: &[&str], specs: &[&str]) -> Result<String, String> {
        let id = ObjectId::null(gix::hash::Kind::Sha1);
        let there = there.iter().map(|name| ((*name).to_owned(), id)).collect();
        let spec = |spec: &&str| {
            let (src, dst) = spec.split_once(':').unwrap();
            PushSpec {
                src: (!src.is_empty()).then_some(id),
                src_ref: src.starts_with("refs/").then(|| src.to_owned()),
                src_label: src.into(),
                dst: dst.into(),
                ..Default::default()
            }
        };
        let specs: Vec<_> = specs.iter().map(spec).collect();
        let dsts = destinations(&specs, &there, "origin").map_err(|err| err.to_string())?;
        Ok(dsts.into_iter().map(|(_, dst)| dst).collect::<Vec<_>>().join(" "))
    }

    #[test]
    fn one_wrong_destination_is_an_error_for_all() {
        const THERE: &[&str] = &["refs/heads/main", "refs/heads/x"];
        let ok = |specs: &[&str]| dsts(THERE, specs).unwrap();
        assert_eq!(ok(&[":main", "refs/heads/new:new", ":x"]), "refs/heads/main refs/heads/new refs/heads/x");
        assert_eq!(ok(&[":x", ":refs/heads/nosuch"]), "refs/heads/x refs/heads/nosuch", "a full name is clear");
        for (specs, why) in [
            (&[":main", ":nosuch"][..], "there is no 'nosuch' to delete on 'origin'"),
            (&[":nosuch", "refs/heads/x:x"], "there is no 'nosuch' to delete on 'origin'"),
            (&[":x", ":refs/heads/x"], "'refs/heads/x' is given twice"),
            (&["refs/heads/x:x", "refs/heads/main:x"], "'refs/heads/x' is given twice"),
        ] {
            let err = dsts(THERE, specs).unwrap_err();
            assert!(err.starts_with(why) && err.contains("nothing was changed"), "{specs:?}: {err}");
        }
    }

    #[test]
    fn a_short_destination_is_what_the_remote_has() {
        const THERE: &[&str] = &[
            "HEAD",
            "refs/heads/main",
            "refs/heads/both",
            "refs/tags/both",
            "refs/tags/v1",
            "refs/heads/a/b",
            "refs/foo/x",
            "refs/one",
            "refs/remotes/main",
            "refs/remotes/up/main",
            "refs/remotes/far/HEAD",
        ];
        for (spec, dst) in [
            ("refs/heads/x:main", "refs/heads/main"),
            ("refs/tags/x:main", "refs/heads/main"),
            ("HEAD~1:main", "refs/heads/main"),
            ("refs/heads/x:heads/main", "refs/heads/main"),
            ("refs/heads/x:v1", "refs/tags/v1"),
            (":v1", "refs/tags/v1"),
            (":tags/both", "refs/tags/both"),
            (":heads/both", "refs/heads/both"),
            (":refs/heads/both", "refs/heads/both"),
            ("refs/heads/x:foo/x", "refs/foo/x"),
            (":one", "refs/one"),
            // Only if nothing else has the name.
            (":up/main", "refs/remotes/up/main"),
            (":far", "refs/remotes/far/HEAD"),
            // They aren't there yet.
            ("refs/heads/x:new", "refs/heads/new"),
            ("refs/tags/x:new", "refs/tags/new"),
            ("refs/heads/x:b", "refs/heads/b"),
            ("refs/heads/x:heads/new", "refs/heads/heads/new"),
            ("refs/heads/x:HEAD", "refs/heads/HEAD"),
            ("HEAD~1:refs/heads/new", "refs/heads/new"),
            ("refs/heads/x:refs/for/main", "refs/for/main"),
        ] {
            assert_eq!(dsts(THERE, &[spec]).unwrap(), dst, "{spec}");
        }
        for (spec, says) in [
            ("refs/heads/x:both", "'both' is more than one ref on 'origin', so nothing was changed there"),
            (":both", "hint: say which one is meant: refs/tags/both or refs/heads/both"),
            ("HEAD~1:new", "there is no 'new' on 'origin' yet, and 'HEAD~1' is neither a branch nor a tag"),
            ("HEAD~1:new", "hint: say what it should be: refs/heads/new or refs/tags/new"),
            ("refs/remotes/origin/x:new", "is neither a branch nor a tag"),
            (":HEAD", "there is no 'HEAD' to delete"),
            (":b", "there is no 'b' to delete"),
        ] {
            let err = dsts(THERE, &["refs/heads/x:other", spec]).unwrap_err();
            assert!(err.contains(says), "{spec}: {err}");
        }
    }

    #[test]
    fn a_lease_is_for_a_ref_and_expects_something() {
        let fx = Fixture::new();
        let head = fx.repo.rev_parse("HEAD").unwrap();
        let far = "1".repeat(40);
        let object = |id: &str| Expected::Object(Some(ObjectId::from_hex(id.as_bytes()).unwrap()));
        for (value, name, expected) in [
            ("main", "main", Expected::LastFetched),
            ("refs/heads/a/b", "refs/heads/a/b", Expected::LastFetched),
            ("main:", "main", Expected::Object(None)),
            (&format!("main:{}", "0".repeat(40)), "main", Expected::Object(None)),
            ("x:HEAD", "x", Expected::Object(Some(head))),
            (&format!("x:{}", &head.to_string()[..8]), "x", Expected::Object(Some(head))),
            // It doesn't have to be here.
            (&format!("x:{far}"), "x", object(&far)),
        ] {
            let lease = Lease { name: Some(name.to_owned()), expected };
            assert_eq!(Lease::parse(&fx.repo, value).unwrap(), lease, "{value}");
        }
        for value in ["x:nosuch", "x:HEAD~5", "x:HEAD:more", "nosuch:nosuch"] {
            let err = Lease::parse(&fx.repo, value).unwrap_err().to_string();
            assert!(err.starts_with(&format!("--force-with-lease={value}: ")), "{err}");
        }

        let covers = |name: &str, dst: &str| Lease::parse(&fx.repo, name).unwrap().covers(dst);
        for name in ["x", "heads/x", "refs/heads/x"] {
            assert!(covers(name, "refs/heads/x"), "{name}");
        }
        assert!(covers("x", "refs/tags/x") && covers("foo/x", "refs/foo/x"));
        for name in ["X", "tags/x", "origin/x", "y", "", "*", "refs/heads/*"] {
            assert!(!covers(name, "refs/heads/x"), "{name}");
        }
        assert!(!covers("x", "refs/heads/foo/x"));
        assert!(Lease { name: None, expected: Expected::LastFetched }.covers("refs/heads/x"));
    }

    #[test]
    fn tracking_refs() {
        assert_eq!(tracking_ref("origin", "refs/heads/main").as_deref(), Some("refs/remotes/origin/main"));
        assert_eq!(tracking_ref("origin", "refs/tags/v1"), None);
    }
}
