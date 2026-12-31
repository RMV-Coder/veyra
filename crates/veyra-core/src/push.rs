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
//! In the packfile, each version of a file is a delta of the one before. The oldest version comes first, and only an object
//! that is written already, or that the remote has, can be a base. So deltas never go in a circle, also if a file changes back.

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

impl RefStatus {
    /// A fixed name for it, for programs.
    pub fn name(&self) -> &'static str {
        match self {
            RefStatus::UpToDate => "up-to-date",
            RefStatus::Updated { .. } => "updated",
            RefStatus::Created => "created",
            RefStatus::Deleted => "deleted",
            RefStatus::RejectedLocally(_) => "rejected",
            RefStatus::RejectedByRemote(_) => "remote-rejected",
        }
    }

    /// Why it was refused, here or by the remote.
    pub fn reason(&self) -> Option<&str> {
        match self {
            RefStatus::RejectedLocally(why) | RefStatus::RejectedByRemote(why) => Some(why),
            _ => None,
        }
    }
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
    /// What the remote wrote about it, line by line, such as the output of its hooks.
    pub remote_says: Vec<String>,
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

/// What the remote answers to a push.
#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    /// What it says about the objects: `ok`, or what went wrong.
    unpack: Option<String>,
    /// What it says about each ref: `Err` is why it refused.
    refs: BTreeMap<String, Result<(), String>>,
    /// Text for people, line by line.
    said: Vec<String>,
}

impl Report {
    /// Read the data of pkt-lines. With `side_band`, their first byte says what they are: 1 for the report, which has pkt-lines
    /// of its own, and 2 or 3 for text.
    fn read(packets: &[Vec<u8>], side_band: bool) -> Report {
        let (mut inner, mut text) = (Vec::new(), Vec::new());
        for packet in packets {
            match packet.split_first() {
                _ if !side_band => inner.extend_from_slice(&pkt_line(packet)),
                Some((1, data)) => inner.extend_from_slice(data),
                Some((2 | 3, data)) => text.extend_from_slice(data),
                _ => text.extend_from_slice(packet),
            }
        }
        let mut report = Report::default();
        let mut rest = &inner[..];
        while let Some((len, after)) = rest.split_at_checked(4) {
            let len = std::str::from_utf8(len).ok().and_then(|len| usize::from_str_radix(len, 16).ok()).unwrap_or(0);
            // (A flush has the length 0.)
            let Some((line, after)) = len.checked_sub(4).and_then(|len| after.split_at_checked(len)) else { break };
            rest = after;
            let line = String::from_utf8_lossy(line);
            let line = line.trim_end_matches('\n');
            if let Some(result) = line.strip_prefix("unpack ") {
                report.unpack = Some(result.to_owned());
            } else if let Some(name) = line.strip_prefix("ok ") {
                report.refs.insert(name.to_owned(), Ok(()));
            } else if let Some(refused) = line.strip_prefix("ng ") {
                let (name, reason) = refused.split_once(' ').unwrap_or((refused, "rejected"));
                report.refs.insert(name.to_owned(), Err(reason.to_owned()));
            }
        }
        // A line of progress is written over the one before with `\r`.
        let text = String::from_utf8_lossy(&text);
        let lines = text.lines().map(|line| line.trim_end().rsplit('\r').next().unwrap_or_default());
        report.said = lines.map(str::to_owned).collect();
        report
    }

    /// Why `name` isn't on the remote now what it should be, if it isn't.
    fn refusal(&self, name: &str) -> Option<String> {
        match (&self.unpack, self.refs.get(name)) {
            (Some(unpack), _) if unpack != "ok" => Some(format!("the objects can't be unpacked there: {unpack}")),
            (_, Some(Ok(()))) => None,
            (_, Some(Err(reason))) => Some(reason.clone()),
            (_, None) => Some("the remote didn't say what became of it".to_owned()),
        }
    }
}

/// Which objects to send, and good delta bases for them.
#[derive(Debug, Default)]
pub struct PackPlan {
    /// In the order in which they are written. An object can only be a delta of one that comes before it.
    pub objects: Vec<ObjectId>,
    /// Object → the previous version of the same path (a delta base candidate).
    pub base_hints: HashMap<ObjectId, ObjectId>,
    /// Objects the remote is known to have (usable as bases of a thin pack).
    pub remote_has: HashSet<ObjectId>,
    /// The remote reads deltas that say where in the pack their base is, and not only what it is called (`ofs-delta`).
    pub offsets: bool,
}

/// Blobs larger than this are sent whole (deltifying them costs too much memory and time).
const MAX_DELTA_SOURCE: usize = 32 * 1024 * 1024;
/// Longest allowed chain of deltas within one pack (Git's default, too).
const MAX_DELTA_DEPTH: u32 = 50;

/// An object that is in the pack already.
struct Written {
    /// Where it begins.
    at: u64,
    /// How many deltas it takes to get it.
    depth: u32,
    /// The object that the chain of deltas begins with: in the pack as a whole, or only on the remote.
    root: ObjectId,
}

impl PackPlan {
    /// The object to store `id` as a delta of, if `written` is what the pack has so far.
    fn base_of(
        &self,
        id: &ObjectId,
        written: &HashMap<ObjectId, Written>,
        in_pack: &HashSet<ObjectId>,
    ) -> Option<ObjectId> {
        let previous = *self.base_hints.get(id)?;
        let Some(base) = written.get(&previous) else {
            // What comes later in the pack may be a delta of this one.
            return (self.remote_has.contains(&previous) && !in_pack.contains(&previous)).then_some(previous);
        };
        // The remote looks for a base that isn't in the pack by its name, and adds it. While a chain waits for that, a base
        // in the pack that is only named counts as missing, too. If the remote has it from other commits (after a
        // rebase, for example), it would be in the pack twice, which many servers refuse.
        let seems_missing = !self.offsets && !in_pack.contains(&base.root);
        Some(if seems_missing || base.depth >= MAX_DELTA_DEPTH { base.root } else { previous })
    }
}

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

/// How far before a delta its base begins (see `gitformat-pack`, "offset encoding"): 7 bits in each byte, the highest first, and
/// one less in all but the last.
fn encode_distance(mut distance: u64) -> Vec<u8> {
    let mut bytes = vec![(distance & 0x7f) as u8];
    while distance > 0x7f {
        distance = (distance >> 7) - 1;
        bytes.push(0x80 | (distance & 0x7f) as u8);
    }
    bytes.reverse();
    bytes
}

/// Write a version-2 packfile containing `objects` without deltas. Returns the bytes written.
pub fn write_pack(repo: &Repo, objects: &[ObjectId], out: impl Write) -> Result<u64> {
    let plan = PackPlan { objects: objects.to_vec(), ..Default::default() };
    write_pack_with_deltas(repo, &plan, out).map(|(bytes, _)| bytes)
}

/// Write a version-2 packfile for `plan`, storing blobs as deltas against their previous
/// version when that is much smaller. Bases are either in this pack or on the remote (a "thin"
/// pack, which receive-pack completes with `index-pack --fix-thin`). Returns (bytes, deltas).
pub fn write_pack_with_deltas(repo: &Repo, plan: &PackPlan, out: impl Write) -> Result<(u64, usize)> {
    let mut w = HashingWriter { inner: out, hasher: gix::hash::hasher(repo.object_hash()), written: 0 };
    w.write_all(b"PACK")?;
    w.write_all(&2u32.to_be_bytes())?;
    w.write_all(&(u32::try_from(plan.objects.len()).context("too many objects for one pack")?).to_be_bytes())?;
    let level = repo.git.pack_compression().unwrap_or_default();
    let in_pack: HashSet<ObjectId> = plan.objects.iter().copied().collect();
    let mut written: HashMap<ObjectId, Written> = HashMap::with_capacity(plan.objects.len());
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
            && let Some(base_id) = plan.base_of(id, &written, &in_pack)
            && let Ok(base) = repo.git.find_object(base_id)
            && base.kind == gix::objs::Kind::Blob
            && base.data.len() <= MAX_DELTA_SOURCE
            && let Some(delta) = crate::delta::create(&base.data, &object.data)
            && delta.len() < object.data.len() / 2
        {
            debug_assert_eq!(crate::delta::apply(&base.data, &delta).as_deref(), Some(&object.data[..]));
            delta_entry = Some((base_id, delta));
        }

        let mut entry = Written { at: w.written, depth: 0, root: *id };
        match delta_entry {
            Some((base_id, delta)) => {
                let base = written.get(&base_id);
                match base.filter(|_| plan.offsets) {
                    Some(base) => {
                        write_entry_header(&mut w, 6, delta.len())?;
                        w.write_all(&encode_distance(entry.at - base.at))?;
                    }
                    None => {
                        write_entry_header(&mut w, 7, delta.len())?;
                        w.write_all(base_id.as_bytes())?;
                    }
                }
                let mut deflate = gix::zlib::stream::deflate::Write::new(&mut w, level);
                deflate.write_all(&delta)?;
                deflate.flush()?;
                drop(deflate);
                (entry.depth, entry.root) = base.map_or((1, base_id), |base| (base.depth + 1, base.root));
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
        written.insert(*id, entry);
    }
    let digest = std::mem::replace(&mut w.hasher, gix::hash::hasher(repo.object_hash())).try_finalize()?;
    w.inner.write_all(digest.as_bytes())?;
    w.inner.flush()?;
    Ok((w.written + digest.as_bytes().len() as u64, deltas))
}

/// `commits`, sorted so that none comes before its parents. `parents` has those of each.
fn parents_first(commits: &[ObjectId], parents: &HashMap<ObjectId, Vec<ObjectId>>) -> Vec<ObjectId> {
    let mut sorted = Vec::with_capacity(commits.len());
    let mut done = HashSet::new();
    let mut waiting = commits.to_vec();
    while let Some(id) = waiting.last().copied() {
        let before = waiting.len();
        if !done.contains(&id) {
            waiting.extend(parents[&id].iter().filter(|p| parents.contains_key(*p) && !done.contains(*p)));
        }
        if waiting.len() == before {
            waiting.pop();
            if done.insert(id) {
                sorted.push(id);
            }
        }
    }
    sorted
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
        let mut parents = HashMap::new();
        for info in walk {
            let info = info.map_err(|e| anyhow!("history traversal failed: {e}"))?;
            parents.insert(info.id, self.commit_info(info.id)?.parents);
            new_commits.push(info.id);
        }

        // Everything in the trees of commits the remote already has (the boundary) is known there.
        let mut known: HashSet<ObjectId> = HashSet::new();
        let mut boundary: Vec<ObjectId> = Vec::new();
        for p in new_commits.iter().flat_map(|c| &parents[c]) {
            if !parents.contains_key(p) && self.git.has_object(*p) {
                boundary.push(*p);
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
        // The oldest commits come first, so that the previous version of a file is in the pack before the next one.
        for c in &parents_first(&new_commits, &parents) {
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
        Ok(PackPlan { objects: out, base_hints, remote_has: known, offsets: false })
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
            // (Without `quiet`, the remote may write progress while nobody reads it yet, until it can't go on.)
            side_band: has_cap("side-band-64k") && has_cap("quiet"),
            offsets: has_cap("ofs-delta"),
            thin: !has_cap("no-thin"),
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
    /// The remote can send text for people next to its report.
    side_band: bool,
    /// See [`PackPlan::offsets`].
    offsets: bool,
    /// The remote completes packs with deltas of what it has.
    thin: bool,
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
        let mut plan = if wants.is_empty() { PackPlan::default() } else { repo.pack_plan(&wants, &self.haves)? };
        plan.offsets = self.offsets;
        if !self.thin {
            plan.remote_has.clear();
        }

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
        if self.side_band {
            capabilities.push("side-band-64k".into());
        }
        capabilities.push(format!("agent=veyra/{}", env!("CARGO_PKG_VERSION")));
        let mut send = || -> Result<(u64, usize)> {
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
            let sent = if wants.is_empty() { (0, 0) } else { write_pack_with_deltas(repo, &plan, &mut writer)? };
            writer.flush()?;
            Ok(sent)
        };
        let mut unsent = None;
        match send() {
            Ok((bytes, deltas)) => {
                outcome.pack_bytes = bytes;
                outcome.objects_sent = plan.objects.len();
                outcome.deltas = deltas;
            }
            // The remote doesn't want the rest, because the pack is too large, for example. Its report says why.
            Err(err) if is_closed(&err) => unsent = Some(err),
            Err(err) => return Err(err),
        }
        drop(writer);

        // ---- report-status ----------------------------------------------------------------
        let mut packets = Vec::new();
        let mut broken = None;
        loop {
            match reader.readline() {
                Some(Ok(Ok(line))) => packets.push(line.as_slice().unwrap_or_default().to_vec()),
                Some(Ok(Err(err))) => broken = Some(anyhow!("{err}")),
                Some(Err(err)) => broken = Some(err.into()),
                None => break,
            }
            if broken.is_some() {
                break;
            }
        }
        let report = Report::read(&packets, self.side_band);
        if report.unpack.is_none() && report.refs.is_empty() {
            let mut what = "the remote closed the connection before reporting status".to_owned();
            report.said.iter().for_each(|line| what += &format!("\n  remote: {}", line.escape_debug()));
            return Err(broken.or(unsent).map_or_else(|| anyhow!("{what}"), |err| err.context(what.clone())));
        }
        for result in outcome.results.iter_mut().filter(|r| r.is_change()) {
            if let Some(reason) = report.refusal(&result.dst) {
                result.status = RefStatus::RejectedByRemote(reason);
            }
        }
        outcome.remote_says = report.said;
        Ok(())
    }
}

/// Whether something couldn't be written because the other side doesn't read any more.
fn is_closed(err: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
    let mut kinds = err.chain().filter_map(|err| err.downcast_ref::<std::io::Error>()).map(std::io::Error::kind);
    kinds.any(|kind| matches!(kind, BrokenPipe | ConnectionAborted | ConnectionReset))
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

    /// As `gitformat-pack` has them, also where one more byte is needed.
    #[test]
    fn distances_in_a_pack() {
        for (distance, bytes) in [
            (1, &[1][..]),
            (127, &[0x7f]),
            (128, &[0x80, 0]),
            (255, &[0x80, 0x7f]),
            (256, &[0x81, 0]),
            (16_511, &[0xff, 0x7f]),
            (16_512, &[0x80, 0x80, 0]),
        ] {
            assert_eq!(encode_distance(distance), bytes, "{distance}");
        }
    }

    #[test]
    fn commits_come_after_their_parents() {
        let id = |c: char| ObjectId::from_hex(c.to_string().repeat(40).as_bytes()).unwrap();
        // `f` merges `e` and `a`, and `b` to `e` are a long way from `a` to `f`. `0` isn't one of them.
        let parents: HashMap<ObjectId, Vec<ObjectId>> = ["a0", "ba", "cb", "dc", "ed", "fae"]
            .iter()
            .map(|names| (id(names.chars().next().unwrap()), names.chars().skip(1).map(id).collect()))
            .collect();
        for commits in ["faedcb", "feadcb", "abcdef", "bdface"] {
            let commits: Vec<ObjectId> = commits.chars().map(id).collect();
            assert_eq!(parents_first(&commits, &parents), "abcdef".chars().map(id).collect::<Vec<_>>());
        }
    }

    #[test]
    fn reports_of_the_remote() {
        let read = |packets: &[&[u8]], side_band| {
            Report::read(&packets.iter().map(|p| p.to_vec()).collect::<Vec<_>>(), side_band)
        };
        let plain = read(&[b"unpack ok\n", b"ok refs/heads/a\n", b"ng refs/heads/b hook declined\n"], false);
        assert_eq!(plain.refusal("refs/heads/a"), None);
        assert_eq!(plain.refusal("refs/heads/b").as_deref(), Some("hook declined"));
        assert!(plain.refusal("refs/heads/c").unwrap().contains("didn't say"));
        assert!(plain.said.is_empty());

        // The report and the text come in pieces of any size.
        let packets: &[&[u8]] = &[
            b"\x02Checking:  50%\rChecking: 100%, done.\nmain is ",
            b"\x01000eunpack ok\n0014ok refs/he",
            b"\x02closed\n\nask someone",
            b"\x01",
            b"\x01ads/a\n0022ng refs/heads/b hook declined\n0000",
        ];
        let report = read(packets, true);
        assert_eq!(report.said, ["Checking: 100%, done.", "main is closed", "", "ask someone"]);
        assert_eq!((report.unpack, report.refs), (plain.unpack, plain.refs));

        let failed = read(&[b"\x01001aunpack index-pack died0022ng refs/heads/a unpacker error0000"], true);
        assert!(failed.refusal("refs/heads/a").unwrap().ends_with("index-pack died"));
        for nonsense in [&b"\x01"[..], b"\x010003", b"\x01zzzz", b"\x01ffff", b"\x01000", b""] {
            assert_eq!(read(&[nonsense], true), Report::default(), "{nonsense:?}");
        }
    }

    /// The base of each object in the pack for `plan` that is a delta.
    fn bases(repo: &Repo, plan: &PackPlan) -> HashMap<ObjectId, ObjectId> {
        let mut pack = Vec::new();
        let (bytes, deltas) = write_pack_with_deltas(repo, plan, &mut pack).unwrap();
        assert_eq!(bytes as usize, pack.len());
        let (mut at, mut places, mut bases) = (12, HashMap::new(), HashMap::new());
        for id in &plan.objects {
            places.insert(at, *id);
            let (start, kind) = (at, pack[at] >> 4 & 7);
            while pack[at] & 0x80 != 0 {
                at += 1;
            }
            at += 1;
            match kind {
                6 => {
                    let mut distance = usize::from(pack[at] & 0x7f);
                    while pack[at] & 0x80 != 0 {
                        at += 1;
                        distance = ((distance + 1) << 7) | usize::from(pack[at] & 0x7f);
                    }
                    at += 1;
                    assert!(plan.offsets);
                    bases.insert(*id, places[&(start - distance)]);
                }
                7 => {
                    bases.insert(*id, ObjectId::try_from(&pack[at..at + 20]).unwrap());
                    at += 20;
                }
                _ => {}
            }
            let mut inflate = gix::zlib::Decompress::new();
            let mut out = vec![0; 1 << 20];
            inflate.decompress(&pack[at..], &mut out, gix::zlib::FlushDecompress::None).unwrap();
            at += inflate.total_in() as usize;
        }
        assert_eq!((at + 20, bases.len()), (pack.len(), deltas));
        bases
    }

    /// The remote can put together every object of the pack for `plan`: each chain of deltas ends, not too far away, at an
    /// object that is whole in the pack, or that the remote has. Returns how many objects are deltas.
    fn check_chains(repo: &Repo, plan: &PackPlan) -> usize {
        let bases = bases(repo, plan);
        for id in &plan.objects {
            let chain: Vec<_> = std::iter::successors(Some(*id), |id| bases.get(id).copied()).take(100).collect();
            assert!(chain.len() <= MAX_DELTA_DEPTH as usize + 1, "{chain:?}");
            let end = chain.last().unwrap();
            assert!(plan.objects.contains(end) || plan.remote_has.contains(end), "{chain:?}");
            // The remote looks for the bases that aren't in the pack by their names. If it has the base of a delta that
            // waits for another one, it adds it to the pack, which has it already.
            if !plan.offsets && !plan.objects.contains(end) {
                assert!(chain.len() <= 2, "{chain:?}");
            }
        }
        bases.len()
    }

    fn text(line: usize) -> String {
        (0..300).map(|i| if i == 150 { format!("this is {line}\n") } else { format!("line {i}\n") }).collect()
    }

    /// Whatever the hints say: no circle, and nothing that isn't there.
    #[test]
    fn hints_for_deltas_that_go_in_a_circle() {
        let fx = Fixture::new();
        let blobs: Vec<ObjectId> = (0..5).map(|n| fx.repo.git.write_blob(text(n)).unwrap().detach()).collect();
        let far = ObjectId::from_hex("1".repeat(40).as_bytes()).unwrap();
        // The objects of the pack, `<object><base>` for each hint, what the remote has, and how many deltas there can be.
        for (objects, hints, remote_has, deltas) in [
            ("01", "01 10", "", 1),
            ("10", "01 10", "", 1),
            ("012", "01 12 20", "", 1),
            ("210", "01 12 20", "", 2),
            ("0123", "10 21 32 03", "", 3),
            ("0", "00", "", 0),
            // On the remote, or nowhere.
            ("012", "03 10 21", "3", 3),
            ("01", "04 10", "", 1),
            ("0", "0-", "-", 0),
            // In the pack, although the remote has it.
            ("01", "01", "1", 0),
            ("10", "01", "1", 1),
        ] {
            let ids = |names: &str| {
                names.bytes().map(|b| if b == b'-' { far } else { blobs[(b - b'0') as usize] }).collect::<Vec<_>>()
            };
            for offsets in [false, true] {
                let plan = PackPlan {
                    objects: ids(objects),
                    base_hints: hints.split(' ').map(|hint| (ids(hint)[0], ids(hint)[1])).collect(),
                    remote_has: ids(remote_has).into_iter().collect(),
                    offsets,
                };
                assert_eq!(check_chains(&fx.repo, &plan), deltas, "{objects}: {hints} ({offsets})");
            }
        }
    }

    /// Each version is a delta of the one before, the oldest one of what the remote has, and a file that changes back costs
    /// nothing. Every now and then, a chain of deltas starts again.
    #[test]
    fn every_version_of_a_file_is_a_delta_that_ends_somewhere() {
        for (first, versions, deltas) in [
            (0, vec![1, 0, 1], 1),
            (0, vec![1, 2, 1], 2),
            (0, vec![1, 2, 3, 1, 3, 2, 0], 3),
            (0, (1..=60).collect(), 60),
        ] {
            let fx = Fixture::new();
            let base = fx.commit(&[("f", &text(first))]);
            let mut tip = base;
            for version in &versions {
                tip = fx.commit(&[("f", &text(*version))]);
            }
            let mut plan = fx.repo.pack_plan(&[tip], &[base]).unwrap();
            // A new file in the history has nothing before it.
            let mut from_the_start = fx.repo.pack_plan(&[tip], &[]).unwrap();
            for offsets in [false, true] {
                (plan.offsets, from_the_start.offsets) = (offsets, offsets);
                assert_eq!(check_chains(&fx.repo, &plan), deltas, "{versions:?} ({offsets})");
                assert_eq!(check_chains(&fx.repo, &from_the_start), deltas, "{versions:?} ({offsets})");
            }
        }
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
