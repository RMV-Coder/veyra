//! `fetch`: which branches and tags of another repository to get, and what becomes of the refs here.
//!
//! All of it is decided before anything is received, except for what depends on the commits that come: whether a branch
//! only moves forward, and which tags belong to it. The objects are received by [`crate::receive`].

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};
use gix::objs::Kind;
use gix::refs::Target;
use gix::refs::transaction::{Change, PreviousValue, RefEdit, RefLog};
use gix::refspec::Instruction;
use gix::refspec::instruction::Fetch;
use gix::refspec::parse::Operation;
use gix::remote::Direction;

use crate::Repo;
use crate::fetched::{FetchedHead, shown_url};
use crate::receive::{RefThere, RefsThere, Wanted};
use crate::refs::{AllRefs, VEYRA_REF_PREFIX, branch_full_name, in_the_way, shorten};
use crate::remote::{Depth, without_login};

/// Is asked about the refs whose commits may get lost.
pub type Confirm<'a> = &'a dyn Fn(&[String]) -> Result<()>;

/// What to fetch.
#[derive(Clone, Copy, Default)]
pub struct FetchRequest<'a> {
    /// The name of a remote, a URL or a path. Without it, the remote of the current branch.
    pub remote: Option<&'a str>,
    /// Refspecs, which can be the names of branches and tags. Without them, what the settings of the remote say.
    pub specs: &'a [String],
    pub depth: Depth,
    /// Delete refs here if what they follow is gone there? Without it, what the settings say.
    pub prune: Option<bool>,
    /// Is asked before branches or tags are deleted or lose commits, unless they only follow a remote. If it fails, no ref
    /// changes.
    pub confirm: Option<Confirm<'a>>,
}

/// What a fetch did.
#[derive(Debug, Clone, Default)]
pub struct FetchSummary {
    /// The name of the remote, or its URL without a login.
    pub remote: String,
    /// The refs here that are new or somewhere else, and how they got there.
    pub updated_refs: Vec<(String, String)>,
    /// The refs that were deleted because what they followed is gone there.
    pub pruned: Vec<String>,
    /// The refs that stay as they were.
    pub rejected: Vec<Rejected>,
    /// What `FETCH_HEAD` says now.
    pub heads: Vec<FetchedHead>,
    /// Those of them that no ref here follows, though they were asked for.
    pub only_noted: Vec<FetchedHead>,
    /// Symbolic refs, such as `refs/remotes/origin/HEAD`, and the refs that they point to, which were deleted.
    pub dangling: Vec<(String, String)>,
    /// The default branch there, if `refs/remotes/<remote>/HEAD` is another one and the settings want that to be said.
    pub other_default: Option<String>,
    /// Refs there whose names can't be used here.
    pub unusable: Vec<String>,
}

/// A ref that could not be updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub name: String,
    pub reason: String,
    /// What to do about it.
    pub hint: Option<String>,
}

/// A refspec. The name there can be a short one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Spec {
    /// What it is about there: a name, a pattern with a `*`, or an id.
    source: String,
    /// The full name here, or a pattern. Without it, only `FETCH_HEAD` says what was fetched.
    destination: Option<String>,
    /// Also if commits get lost here.
    force: bool,
    /// The other refspecs don't mean this one.
    exclude: bool,
}

/// What `*` stands for if `name` is one that `pattern` means. That is nothing if it has no `*`.
fn star<'a>(pattern: &str, name: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        Some((before, after)) => name.strip_prefix(before)?.strip_suffix(after),
        None => (name == pattern).then_some(""),
    }
}

/// The full names that `name` can stand for, the first one that exists is the one.
fn full_names(name: &str) -> [String; 6] {
    [
        name.to_owned(),
        format!("refs/{name}"),
        format!("refs/tags/{name}"),
        format!("refs/heads/{name}"),
        format!("refs/remotes/{name}"),
        format!("refs/remotes/{name}/HEAD"),
    ]
}

/// The full name of a ref that is to be updated. Without a hint at something else, that is a branch.
fn full_destination(name: &str) -> Result<String> {
    let full = if name.starts_with("refs/") {
        name.to_owned()
    } else if ["heads/", "tags/", "remotes/"].iter().any(|above| name.starts_with(above)) {
        format!("refs/{name}")
    } else {
        format!("refs/heads/{name}")
    };
    if full.starts_with(VEYRA_REF_PREFIX) {
        bail!("'{full}' belongs to Veyra");
    }
    let example = full.replacen('*', "x", 1);
    match example.strip_prefix("refs/heads/") {
        Some(branch) => drop(branch_full_name(branch)?),
        None => {
            gix::validate::reference::name(example.as_bytes().as_bstr())
                .map_err(|err| anyhow!("'{full}' is not a valid name for a ref: {err}"))?;
        }
    }
    Ok(full)
}

impl Spec {
    fn parse(text: &str) -> Result<Spec> {
        let parsed = gix::refspec::parse(text.into(), Operation::Fetch)
            .map_err(|err| anyhow!("'{text}' is not a valid refspec: {err}"))?;
        let Instruction::Fetch(parsed) = parsed.instruction() else { bail!("'{text}' is not about fetching") };
        let spec = |source: &gix::bstr::BStr| Spec {
            source: source.to_string(),
            destination: None,
            force: false,
            exclude: false,
        };
        Ok(match parsed {
            Fetch::Only { src } => spec(src),
            Fetch::Exclude { src } => Spec { exclude: true, ..spec(src) },
            Fetch::AndUpdate { src, dst, allow_non_fast_forward } => Spec {
                destination: Some(full_destination(&dst.to_string())?),
                force: allow_non_fast_forward,
                ..spec(src)
            },
        })
    }

    /// The refspecs on a command line, where `tag <name>` stands for one.
    fn given(arguments: &[String]) -> Result<Vec<Spec>> {
        let mut out = Vec::new();
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            out.push(if argument == "tag" {
                let name = arguments.next().context("say which tag to fetch: `tag <name>`")?;
                Spec::parse(&format!("refs/tags/{name}:refs/tags/{name}"))?
            } else {
                Spec::parse(argument)?
            });
        }
        Ok(out)
    }

    /// All tags, which stay what they are.
    fn all_tags() -> Spec {
        let tags = "refs/tags/*".to_owned();
        Spec { source: tags.clone(), destination: Some(tags), force: false, exclude: false }
    }

    fn is_pattern(&self) -> bool {
        self.source.contains('*')
    }

    /// What it means there, with the refs here.
    fn find(&self, there: &RefsThere) -> Result<Vec<(RefThere, Option<String>)>> {
        if !self.is_pattern() {
            let found = there.find(&self.source).cloned().or_else(|| {
                // (Servers may give everything that a branch has.)
                let id = ObjectId::from_hex(self.source.as_bytes()).ok()?;
                Some(RefThere { name: id.to_string(), id, peeled: None })
            });
            let found = found.with_context(|| match self.source.as_str() {
                "HEAD" => "there are no commits yet".to_owned(),
                name => format!("there is no '{name}'"),
            })?;
            return Ok(vec![(found, self.destination.clone())]);
        }
        let matching = there.refs.iter().filter_map(|found| {
            let star = star(&self.source, &found.name)?;
            let destination = self.destination.as_ref().map(|pattern| pattern.replacen('*', star, 1));
            let is_ours = destination.as_ref().is_some_and(|name| name.starts_with(VEYRA_REF_PREFIX));
            (!is_ours).then(|| (found.clone(), destination))
        });
        Ok(matching.collect())
    }

    /// What the ref `name` there becomes here.
    fn destination_of(&self, name: &str, there: &RefsThere) -> Option<String> {
        let destination = self.destination.as_ref().filter(|_| !self.exclude)?;
        if self.is_pattern() {
            return Some(destination.replacen('*', star(&self.source, name)?, 1));
        }
        (there.find(&self.source)?.name == name).then(|| destination.clone())
    }
}

/// Does one of the refspecs leave out the ref `name` there?
fn is_left_out<'a>(name: &str, specs: impl IntoIterator<Item = &'a Spec>) -> bool {
    specs.into_iter().any(|spec| spec.exclude && star(&spec.source, name).is_some())
}

impl RefsThere {
    /// The ref that a name means, which can be short.
    fn find(&self, name: &str) -> Option<&RefThere> {
        full_names(name).iter().find_map(|full| self.refs.iter().find(|found| found.name == *full))
    }

    /// The full name of the default branch. If only its commit is known, `preferred` are the names to try first.
    pub fn default_branch(&self, preferred: &[String]) -> Option<&str> {
        if let Some(name) = &self.head {
            return Some(name);
        }
        let id = self.refs.iter().find(|found| found.name == "HEAD")?.id;
        let mut candidates = self.refs.iter().filter(|r| r.id == id && r.name.starts_with("refs/heads/"));
        let is_preferred = |r: &&RefThere| preferred.iter().any(|name| *name == shorten(&r.name));
        let found = candidates.clone().find(is_preferred).or_else(|| candidates.next())?;
        Some(&found.name)
    }
}

/// Which tags to get besides those that were asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tags {
    /// Those of commits that are here afterwards.
    Follow,
    All,
    None,
}

/// How `FETCH_HEAD` mentions something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Noted {
    ForMerge,
    NotForMerge,
    Not,
}

/// A ref there that is fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Chosen {
    /// Its name there, or its id if that is what was asked for.
    name: String,
    id: ObjectId,
    /// The ref here that gets it.
    destination: Option<String>,
    force: bool,
    noted: Noted,
}

#[derive(Default)]
struct Choices {
    list: Vec<Chosen>,
    /// Where in the list something for a ref here is.
    at: HashMap<String, usize>,
}

impl Choices {
    fn add(&mut self, found: &RefThere, destination: Option<String>, force: bool, noted: Noted) -> Result<()> {
        if let Some(destination) = &destination {
            if let Some(first) = self.at.get(destination).map(|at| &mut self.list[*at]) {
                if first.name == found.name {
                    first.force |= force;
                } else if noted != Noted::Not {
                    bail!("both '{}' and '{}' would become '{destination}' here", first.name, found.name);
                }
                // What the settings say about a ref only counts if the command line says nothing about it.
                return Ok(());
            }
            self.at.insert(destination.clone(), self.list.len());
        }
        self.list.push(Chosen { name: found.name.clone(), id: found.id, destination, force, noted });
        Ok(())
    }
}

/// What the command line and the settings say.
#[derive(Debug)]
struct Wish {
    /// The refspecs on the command line.
    given: Vec<Spec>,
    /// Those of the remote.
    configured: Vec<Spec>,
    /// The upstreams of the current branch that are on this remote.
    upstreams: Vec<String>,
    tags: Tags,
    prune: bool,
    /// Tags are like branches: also delete those that are gone there.
    prune_tags: bool,
}

impl Wish {
    /// The refspecs that say what to fetch.
    fn specs(&self) -> &[Spec] {
        if self.given.is_empty() { &self.configured } else { &self.given }
    }

    /// Do the tags come along that belong to what is fetched? Only if that goes somewhere here, too.
    fn follows_tags(&self) -> bool {
        self.tags == Tags::Follow && self.specs().iter().any(|spec| spec.destination.is_some())
    }

    /// The other side only needs to list refs that start like this.
    fn prefixes(&self) -> BTreeSet<BString> {
        let mut out = BTreeSet::from([BString::from("HEAD")]);
        let upstreams = if self.given.is_empty() { self.upstreams.as_slice() } else { &[] };
        let sources = self.specs().iter().filter(|spec| !spec.exclude).map(|spec| &spec.source);
        for source in sources.chain(upstreams) {
            match source.split_once('*') {
                Some((before, _)) => out.extend([BString::from(before)]),
                None => out.extend(full_names(source).map(BString::from)),
            }
        }
        if self.tags == Tags::All || self.prune_tags || self.follows_tags() {
            out.insert("refs/tags/".into());
        }
        out
    }

    /// What to fetch of what is there. What only `FETCH_HEAD` mentions first is for `merge FETCH_HEAD`.
    fn choose(&self, there: &RefsThere) -> Result<Vec<Chosen>> {
        let mut out = Choices::default();
        let specs = self.specs();
        let noted = if self.given.is_empty() { Noted::NotForMerge } else { Noted::ForMerge };
        for spec in specs.iter().filter(|spec| !spec.exclude) {
            for (found, destination) in spec.find(there)? {
                if !is_left_out(&found.name, specs) {
                    out.add(&found, destination, spec.force, noted)?;
                }
            }
        }
        if self.given.is_empty() {
            self.choose_for_merge(there, &mut out)?;
        }
        if self.tags == Tags::All || self.prune_tags {
            for (found, destination) in Spec::all_tags().find(there)? {
                out.add(&found, destination, false, Noted::NotForMerge)?;
            }
        }
        // The refs that follow the branches that were asked for move, too.
        if !self.given.is_empty() {
            for chosen in out.list.clone() {
                let found = RefThere { name: chosen.name, id: chosen.id, peeled: None };
                for spec in &self.configured {
                    if let Some(destination) = spec.destination_of(&found.name, there) {
                        out.add(&found, Some(destination), spec.force, Noted::Not)?;
                    }
                }
            }
        }
        Ok(out.list)
    }

    /// What would be fetched if no refspec left it out. As in Git, its tags are fetched all the same.
    fn left_out(&self, there: &RefsThere) -> Result<HashSet<ObjectId>> {
        let specs = self.specs();
        let mut out = HashSet::new();
        for spec in specs.iter().filter(|spec| !spec.exclude) {
            out.extend(
                spec.find(there)?.iter().filter(|(ref_, _)| is_left_out(&ref_.name, specs)).map(|(ref_, _)| ref_.id),
            );
        }
        Ok(out)
    }

    /// Without names on the command line, the upstreams are what `veyra pull` merges.
    fn choose_for_merge(&self, there: &RefsThere, out: &mut Choices) -> Result<()> {
        for upstream in &self.upstreams {
            // (It can be gone there.)
            let Some(found) = there.find(upstream) else { continue };
            match out.list.iter_mut().find(|chosen| chosen.name == found.name) {
                Some(chosen) => chosen.noted = Noted::ForMerge,
                None => out.add(found, None, false, Noted::ForMerge)?,
            }
        }
        if !self.upstreams.is_empty() {
            return Ok(());
        }
        match self.configured.iter().find(|spec| !spec.exclude) {
            Some(first) if first.is_pattern() => {}
            Some(_) => out.list.iter_mut().take(1).for_each(|chosen| chosen.noted = Noted::ForMerge),
            None => {
                let head = Spec { source: "HEAD".into(), destination: None, force: false, exclude: false };
                for (found, _) in head.find(there)? {
                    out.add(&found, None, false, Noted::ForMerge)?;
                }
            }
        }
        Ok(())
    }

    /// Those of the refs `here` that follow something that is gone there.
    fn stale<'a>(&self, there: &RefsThere, here: impl IntoIterator<Item = &'a String>) -> Vec<String> {
        let tags = self.prune_tags.then(Spec::all_tags);
        let specs: Vec<&Spec> = self.specs().iter().chain(&tags).collect();
        let names: HashSet<&str> = there.refs.iter().map(|found| found.name.as_str()).collect();
        let is_stale = |name: &&String| {
            let mut follows = false;
            for spec in specs.iter().filter(|spec| !spec.exclude) {
                let Some(star) = spec.destination.as_deref().and_then(|pattern| star(pattern, name)) else { continue };
                let source = spec.source.replacen('*', star, 1);
                // (What a refspec without a `*` means is there, or nothing would be fetched.)
                let is_there = !spec.is_pattern() || names.contains(source.as_str());
                if is_there || is_left_out(&source, specs.iter().copied()) {
                    return false;
                }
                follows = true;
            }
            // The default branch isn't a branch of its own.
            follows && !(name.starts_with("refs/remotes/") && name.ends_with("/HEAD"))
        };
        here.into_iter().filter(is_stale).cloned().collect()
    }
}

/// A change of a ref here.
struct Update {
    name: String,
    old: Option<ObjectId>,
    /// `None` deletes it.
    new: Option<ObjectId>,
    /// How messages call it.
    how: &'static str,
}

impl Update {
    fn edit(&self) -> Result<RefEdit> {
        let name: gix::refs::FullName =
            self.name.as_str().try_into().with_context(|| format!("invalid ref name {}", self.name))?;
        let expected = match self.old {
            Some(id) => PreviousValue::MustExistAndMatch(Target::Object(id)),
            None => PreviousValue::MustNotExist,
        };
        let reflog = match self.how {
            "new" => "fetch: storing head".to_owned(),
            how => format!("fetch: {how}"),
        };
        Ok(match self.new {
            Some(id) => RefEdit::update(name, id, expected, reflog),
            None => RefEdit::new(name, Change::Delete { expected, log: RefLog::AndReference }),
        })
    }
}

impl Repo {
    /// Fetch from `remote`, or from the remote of the current branch, what the settings say.
    pub fn fetch(&self, remote: Option<&str>) -> Result<FetchSummary> {
        self.fetch_request(&FetchRequest { remote, ..Default::default() })
    }

    /// Fetch what `request` says, and note it in `FETCH_HEAD`.
    pub fn fetch_request(&self, request: &FetchRequest) -> Result<FetchSummary> {
        let given = Spec::given(request.specs)?;
        // The old one would be mistaken for what this fetch brought, even if it fails.
        self.write_fetched_heads(&[])?;
        let from = match request.remote {
            Some(from) => from.to_owned(),
            None => self.default_fetch_remote()?,
        };
        let remote = self.remote_or_url(&from)?;
        let name = remote.name().map(|_| from.as_str());
        let url = remote.url(Direction::Fetch).with_context(|| format!("remote '{from}' has no URL"))?;
        let url = url.to_bstring().to_str_lossy().into_owned();
        let label = name.map_or_else(|| without_login(&url), str::to_owned);
        let wish = self.wish(request, given, name, &from)?;

        // What is there, and what of it becomes what here?
        let remote = self.with_absolute_path(remote)?;
        let mut source = self.connect(&remote, name, &label)?;
        let there = source.refs(wish.prefixes())?;
        let cannot = || format!("could not fetch from '{label}'");
        let mut chosen = wish.choose(&there).with_context(cannot)?;
        let mut here = self.read_refs()?;
        let stale = if wish.prune { wish.stale(&there, here.plain.keys()) } else { Vec::new() };
        self.refuse_in_use(&chosen, &stale)?;

        // Get the commits, and see which tags belong to them.
        let destinations: HashSet<&str> = chosen.iter().filter_map(|c| c.destination.as_deref()).collect();
        let is_new_tag = |found: &&RefThere| {
            let name = found.name.as_str();
            name.starts_with("refs/tags/") && !here.plain.contains_key(name) && !destinations.contains(name)
        };
        let follow = wish.follows_tags();
        let new_tags = there.refs.iter().filter(|_| follow).filter(is_new_tag).collect();
        let tips = self.commits_of(here.plain.values().copied().chain(self.head_commit_id()?));
        let are_tips: HashSet<ObjectId> = tips.iter().copied().collect();
        let common: Vec<ObjectId> = there
            .refs
            .iter()
            .map(|found| found.peeled.unwrap_or(found.id))
            .filter(|id| are_tips.contains(id))
            .collect();
        let filter = name.filter(|_| source.is_promisor());
        let filter = filter.and_then(|name| self.config_get(&format!("remote.{name}.partialclonefilter")));
        let wanted = Wanted {
            tips: &tips,
            common: &common,
            filter: filter.as_deref(),
            tags: follow,
            depth: request.depth,
            ..Default::default()
        };
        let again = |wanted: &Wanted| self.connect(&remote, name, &label)?.receive(wanted);
        let ids = chosen.iter().map(|chosen| chosen.id).collect();
        let left_out = wish.left_out(&there)?;
        let receive = |wanted: &Wanted| source.receive(wanted);
        let tags = self.receive_all(ids, new_tags, &left_out, &wanted, receive, again).with_context(cannot)?;
        chosen.extend(tags.into_iter().map(|tag| Chosen {
            name: tag.name.clone(),
            id: tag.id,
            destination: Some(tag.name.clone()),
            force: false,
            noted: Noted::NotForMerge,
        }));

        // Now everything is here that the refs need.
        let mut summary =
            FetchSummary { remote: label.clone(), unusable: there.unusable.clone(), ..Default::default() };
        self.update_refs(&mut here, &chosen, stale, &from, request.confirm, &mut summary)?;
        if let Some(name) = name.filter(|_| wish.given.is_empty()) {
            self.follow_default_branch(name, &there, &wish, &here, &mut summary)?;
        }
        let shown = shown_url(&url);
        let head = |chosen: &Chosen| FetchedHead::new(chosen.id, chosen.noted == Noted::ForMerge, &chosen.name, &shown);
        let followed: HashSet<&str> =
            chosen.iter().filter(|c| c.destination.is_some()).map(|c| c.name.as_str()).collect();
        summary.heads = chosen.iter().filter(|chosen| chosen.noted != Noted::Not).map(head).collect();
        let is_only_noted = |c: &&Chosen| c.noted == Noted::ForMerge && !followed.contains(c.name.as_str());
        summary.only_noted = chosen.iter().filter(is_only_noted).map(head).collect();
        self.write_fetched_heads(&summary.heads)?;
        Ok(summary)
    }

    /// The full name of the ref here that follows the ref `name` of `remote`, by the settings of the remote. `None` if none
    /// does.
    pub fn follower_of(&self, remote: &str, name: &str) -> Result<Option<String>> {
        let specs = self.config_strings(&format!("remote.{remote}.fetch"));
        let specs = specs.iter().map(|text| Spec::parse(text)).collect::<Result<Vec<_>>>()?;
        if is_left_out(name, &specs) {
            return Ok(None);
        }
        let follower = |spec: &Spec| {
            let star = match spec.is_pattern() {
                true => star(&spec.source, name)?,
                false => full_names(&spec.source).iter().any(|full| full == name).then_some("")?,
            };
            Some(spec.destination.as_ref()?.replacen('*', star, 1))
        };
        Ok(specs.iter().filter(|spec| !spec.exclude).find_map(follower))
    }

    /// The remote to fetch from if the command line names none.
    fn default_fetch_remote(&self) -> Result<String> {
        if let Some(branch) = self.head_state()?.branch_short()
            && let Some(remote) = self.config_get(&format!("branch.{branch}.remote")).filter(|name| !name.is_empty())
        {
            return Ok(remote);
        }
        let names: Vec<String> = self.git.remote_names().iter().map(|name| name.to_str_lossy().into_owned()).collect();
        match names.as_slice() {
            [] => bail!("no remote configured\n  hint: veyra remote add origin <url>"),
            [only] => Ok(only.clone()),
            names if names.iter().any(|name| name == "origin") => Ok("origin".into()),
            names => bail!("there are several remotes, so say from which one to fetch: {}", names.join(", ")),
        }
    }

    /// `name` is the remote's name, if it has one, and `from` that or its URL.
    fn wish(&self, request: &FetchRequest, given: Vec<Spec>, name: Option<&str>, from: &str) -> Result<Wish> {
        let key = |key: &str| name.map(|name| format!("remote.{name}.{key}"));
        let flag = |own: &str, general: &str| {
            key(own).and_then(|key| self.config_bool(&key)).or_else(|| self.config_bool(general)).unwrap_or(false)
        };
        let configured = key("fetch").map(|key| self.config_strings(&key)).unwrap_or_default();
        let configured = configured.iter().map(|text| Spec::parse(text)).collect::<Result<Vec<_>>>();
        let configured = configured.with_context(|| format!("the settings of remote '{from}' are wrong"))?;
        let upstreams = match self.head_state()?.branch_short() {
            Some(branch) if self.config_get(&format!("branch.{branch}.remote")).as_deref() == Some(from) => {
                self.config_strings(&format!("branch.{branch}.merge"))
            }
            _ => Vec::new(),
        };
        let tags = match key("tagOpt").and_then(|key| self.config_get(&key)).as_deref() {
            Some("--tags") => Tags::All,
            Some("--no-tags") => Tags::None,
            _ => Tags::Follow,
        };
        let prune = request.prune.unwrap_or_else(|| flag("prune", "fetch.prune"));
        let prune_tags = prune && given.is_empty() && name.is_some() && flag("pruneTags", "fetch.pruneTags");
        Ok(Wish { given, configured, upstreams, tags, prune, prune_tags })
    }

    /// The files of a branch that is checked out would seem to be changed if it moved.
    fn refuse_in_use(&self, chosen: &[Chosen], stale: &[String]) -> Result<()> {
        for used in self.branches_in_use()? {
            let full = format!("refs/heads/{}", used.branch);
            let place = format!("it is {} in {}", used.how, used.path.display());
            if chosen.iter().any(|chosen| chosen.destination.as_ref() == Some(&full)) {
                bail!(
                    "can't fetch into '{}': {place}\n  hint: `veyra pull` there fetches and updates the files, too",
                    used.branch
                );
            }
            if stale.contains(&full) {
                bail!("'{}' is gone there, but {place}, so nothing was deleted", used.branch);
            }
        }
        Ok(())
    }

    /// The commits that `ids` are about. (Objects that can't be read are none.)
    fn commits_of(&self, ids: impl IntoIterator<Item = ObjectId>) -> Vec<ObjectId> {
        let ids: BTreeSet<ObjectId> = ids.into_iter().collect();
        let commits: BTreeSet<ObjectId> = ids.into_iter().filter_map(|id| self.peel_to_commit(id).ok()).collect();
        commits.into_iter().collect()
    }

    /// Get `ids` and those of the tags `new_tags` whose commits are here then, or are `left_out`. Gives these tags. `again`
    /// receives something on another connection.
    fn receive_all<'a>(
        &self,
        mut ids: Vec<ObjectId>,
        new_tags: Vec<&'a RefThere>,
        left_out: &HashSet<ObjectId>,
        wanted: &Wanted,
        receive: impl FnOnce(&Wanted) -> Result<bool>,
        again: impl FnOnce(&Wanted) -> Result<bool>,
    ) -> Result<Vec<&'a RefThere>> {
        // (Looking for new packs each time an object isn't here would take long.)
        let has = |repo: &gix::Repository, id: ObjectId| {
            let mut quick = repo.clone();
            quick.objects.refresh_never();
            quick.has_object(id)
        };
        let target = |tag: &RefThere| tag.peeled.unwrap_or(tag.id);
        let is_known = |tag: &&RefThere| has(&self.git, target(tag));
        // (In this order, Git notes them in `FETCH_HEAD`: first those that belong to what the other side listed.)
        let tips: HashSet<ObjectId> = ids.iter().chain(left_out).copied().collect();
        let (mut tags, others): (Vec<_>, Vec<_>) =
            new_tags.into_iter().partition(|tag| tips.contains(&target(tag)) || is_known(tag));
        ids.extend(tags.iter().map(|tag| tag.id));
        ids.sort();
        ids.dedup();
        let missing = match wanted.depth {
            Depth::Unchanged => self.not_here(&ids, wanted.tips),
            // The other side only says where history is to end for what is asked for.
            _ => ids.clone(),
        };
        if missing.is_empty() {
            return Ok(tags);
        }
        receive(&Wanted { ids: &missing, ..wanted.clone() })?;
        // (This finds the new pack.)
        self.git.has_object(missing[0]);
        tags.extend(others.into_iter().filter(is_known));
        // Not all servers send annotated tags along.
        let missing: Vec<ObjectId> = tags.iter().map(|tag| tag.id).filter(|id| !has(&self.git, *id)).collect();
        if !missing.is_empty() {
            again(&Wanted { ids: &missing, tags: false, depth: Depth::Unchanged, ..wanted.clone() })?;
        }
        ids.extend(tags.iter().map(|tag| tag.id));
        if !self.has_all_of(&ids, wanted.tips) {
            bail!("not everything came that the branches and tags need, so nothing was updated");
        }
        Ok(tags)
    }

    /// Those of `ids` that have to be fetched. `complete` are commits that have everything they need.
    fn not_here(&self, ids: &[ObjectId], complete: &[ObjectId]) -> Vec<ObjectId> {
        let (here, mut missing): (Vec<ObjectId>, Vec<ObjectId>) = ids.iter().partition(|id| self.git.has_object(**id));
        if !self.has_all_of(&here, complete) {
            missing.extend(here.iter().filter(|id| !self.has_all_of(&[**id], complete)));
        }
        missing
    }

    /// Delete the refs that are `stale`, and move the others to what was chosen. `here` says afterwards how they are.
    fn update_refs(
        &self,
        here: &mut AllRefs,
        chosen: &[Chosen],
        stale: Vec<String>,
        from: &str,
        confirm: Option<Confirm<'_>>,
        summary: &mut FetchSummary,
    ) -> Result<()> {
        let before = here.plain.clone();
        // They go first, because `x` is in the way of `x/y`.
        let delete = |name: String| Update { old: here.plain.remove(&name), name, new: None, how: "deleted" };
        let deletions: Vec<Update> = stale.into_iter().map(delete).collect();
        let mut updates = Vec::new();
        // Where names that only differ in case are the same file.
        let ignores_case = self.config_bool("core.ignorecase").unwrap_or(false);
        let mut spelled: HashMap<String, String> = HashMap::new();
        if ignores_case {
            spelled.extend(here.plain.keys().map(|name| (name.to_lowercase(), name.clone())));
        }
        for chosen in chosen {
            let Some(name) = &chosen.destination else { continue };
            let old = here.plain.get(name).copied();
            if old == Some(chosen.id) {
                continue;
            }
            let other_case = spelled.get(&name.to_lowercase()).filter(|other| *other != name);
            match self.way_to(here, chosen, name, other_case, from) {
                Ok(how) => {
                    updates.push(Update { name: name.clone(), old, new: Some(chosen.id), how });
                    here.plain.insert(name.clone(), chosen.id);
                    if ignores_case {
                        spelled.insert(name.to_lowercase(), name.clone());
                    }
                }
                Err(rejected) => summary.rejected.push(rejected),
            }
        }
        let loses = |update: &&Update| {
            matches!(update.how, "deleted" | "forced-update") && !update.name.starts_with("refs/remotes/")
        };
        let losers: Vec<String> = deletions.iter().chain(&updates).filter(loses).map(|u| u.name.clone()).collect();
        if let Some(confirm) = confirm.filter(|_| !losers.is_empty()) {
            confirm(&losers)?;
        }

        for part in [deletions, updates] {
            for (update, problem) in part.iter().zip(self.make_updates(&part)) {
                let name = update.name.clone();
                match problem {
                    None if update.new.is_none() => summary.pruned.push(name),
                    None => summary.updated_refs.push((name, update.how.to_owned())),
                    Some(reason) => {
                        match before.get(&name) {
                            Some(old) => here.plain.insert(name.clone(), *old),
                            None => here.plain.remove(&name),
                        };
                        summary.rejected.push(Rejected { name, reason, hint: None });
                    }
                }
            }
        }
        let is_dangling = |target: &String| summary.pruned.contains(target) && !here.plain.contains_key(target);
        let dangling = here.symbolic.iter().filter(|(_, target)| is_dangling(target));
        summary.dangling = dangling.map(|(name, target)| (name.clone(), target.clone())).collect();
        Ok(())
    }

    /// How the ref `name` here gets to what was chosen, or why it can't. `other_case` is one that only differs in case.
    fn way_to(
        &self,
        here: &AllRefs,
        chosen: &Chosen,
        name: &str,
        other_case: Option<&String>,
        from: &str,
    ) -> std::result::Result<&'static str, Rejected> {
        let reject = |reason: String, hint: Option<String>| Rejected { name: name.to_owned(), reason, hint };
        if let Some(target) = here.symbolic.get(name) {
            return Err(reject(format!("it only stands for '{}'", shorten(target)), None));
        }
        let is_commit = |id: ObjectId| self.git.find_header(id).is_ok_and(|header| header.kind() == Kind::Commit);
        if name.starts_with("refs/heads/") && !is_commit(chosen.id) {
            let hint = format!("`veyra fetch {from} tag {}` fetches it as a tag", shorten(&chosen.name));
            let is_tag = chosen.name.starts_with("refs/tags/");
            return Err(reject("a branch has to be at a commit, and that isn't one".into(), is_tag.then_some(hint)));
        }
        let Some(old) = here.plain.get(name).copied() else {
            if let Some(other) = other_case {
                let reason =
                    format!("its name only differs in case from '{}', and here that is the same", shorten(other));
                return Err(reject(reason, None));
            }
            return match in_the_way(&here.plain, name) {
                None => Ok("new"),
                Some(other) => {
                    let hint = format!("`veyra fetch --prune {from}` deletes it if it is gone there");
                    let is_tracking = other.starts_with("refs/remotes/");
                    Err(reject(format!("'{}' is in the way", shorten(other)), is_tracking.then_some(hint)))
                }
            };
        };
        let is_tag = name.starts_with("refs/tags/");
        if !is_tag && is_commit(old) && is_commit(chosen.id) && self.is_ancestor(old, chosen.id).unwrap_or(false) {
            return Ok("fast-forward");
        }
        if chosen.force {
            return Ok("forced-update");
        }
        let short = |full: &str| full.strip_prefix("refs/heads/").map(str::to_owned);
        let (source, destination) = match (short(&chosen.name), short(name)) {
            (Some(source), Some(destination)) => (source, destination),
            _ => (chosen.name.clone(), name.to_owned()),
        };
        let reason =
            if is_tag { "there is another tag with this name here" } else { "it has commits that would get lost" };
        let hint = format!("`veyra fetch {from} +{source}:{destination}` replaces it");
        Err(reject(reason.into(), Some(hint)))
    }

    /// Make the changes, all at once or, if that is impossible, those that are possible. Says for each what is wrong.
    fn make_updates(&self, updates: &[Update]) -> Vec<Option<String>> {
        let edits: Result<Vec<RefEdit>> = updates.iter().map(Update::edit).collect();
        if updates.is_empty() || edits.is_ok_and(|edits| self.git.edit_references(edits).is_ok()) {
            return vec![None; updates.len()];
        }
        let make = |update: &Update| {
            if self.ref_target(&update.name).is_ok_and(|now| now == update.new) {
                return None;
            }
            let made = update.edit().and_then(|edit| Ok(self.git.edit_reference(edit)?));
            made.err().map(|err| format!("{err:#}"))
        };
        updates.iter().map(make).collect()
    }

    /// Let `refs/remotes/<remote>/HEAD` name the default branch there, if nothing says it yet. (A plain ref, as clones by
    /// Veyra before 1.4 have it, would stay where it is forever.)
    fn follow_default_branch(
        &self,
        remote: &str,
        there: &RefsThere,
        wish: &Wish,
        here: &AllRefs,
        summary: &mut FetchSummary,
    ) -> Result<()> {
        let how = self.config_get(&format!("remote.{remote}.followRemoteHEAD")).unwrap_or_else(|| "create".into());
        let preferred = self.preferred_branches();
        let Some(branch) = there.default_branch(&preferred).filter(|_| how != "never") else { return Ok(()) };
        let tracking = wish.configured.iter().find_map(|spec| spec.destination_of(branch, there));
        let above = format!("refs/remotes/{remote}/");
        let name = format!("{above}HEAD");
        let is_usable =
            |tracking: &String| tracking.starts_with(&above) && *tracking != name && here.plain.contains_key(tracking);
        let Some(tracking) = tracking.filter(is_usable) else { return Ok(()) };
        match here.symbolic.get(&name) {
            Some(target) if *target == tracking => return Ok(()),
            Some(_) if how != "always" => {
                let short = shorten(branch);
                if how == "warn" || how.strip_prefix("warn-if-not-").is_some_and(|expected| expected != short) {
                    summary.other_default = Some(short.to_owned());
                }
                return Ok(());
            }
            _ => {}
        }
        if here.plain.contains_key(&name) {
            self.delete_ref(&name, None)?;
        }
        self.set_symbolic_ref(&name, &tracking, "fetch")
    }

    /// Names for the default branch.
    pub(crate) fn preferred_branches(&self) -> Vec<String> {
        self.config_get("init.defaultBranch").into_iter().chain(["main".into(), "master".into()]).collect()
    }

    /// gitoxide notes the default branch of what it clones as a plain ref, which would stay where it is forever.
    pub(crate) fn note_default_branch_of_clone(&self) -> Result<()> {
        let refs = self.all_refs()?;
        let is_one = |name: &&String| name.starts_with("refs/remotes/") && name.ends_with("/HEAD");
        let Some(name) = refs.keys().find(is_one) else { return Ok(()) };
        self.delete_ref(name, None)?;
        let head = self.head_state()?;
        let Some(branch) = head.branch_short() else { return Ok(()) };
        let tracking = format!("{}{branch}", name.trim_end_matches("HEAD"));
        if refs.contains_key(&tracking) {
            self.set_symbolic_ref(name, &tracking, "clone: from origin")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &str = "+refs/heads/*:refs/remotes/o/*";

    fn id(number: u8) -> ObjectId {
        ObjectId::from_bytes_or_panic(&[number; 20])
    }

    /// Another repository, where each ref is at the id made of its number.
    fn there(refs: &[(&str, u8)], head: Option<&str>) -> RefsThere {
        let refs = refs.iter().map(|(name, n)| RefThere { name: (*name).to_owned(), id: id(*n), peeled: None });
        RefsThere { refs: refs.collect(), head: head.map(str::to_owned), unusable: Vec::new() }
    }

    fn wish(given: &[&str], configured: &[&str]) -> Wish {
        let given: Vec<String> = given.iter().map(|text| (*text).to_owned()).collect();
        Wish {
            given: Spec::given(&given).unwrap(),
            configured: configured.iter().map(|text| Spec::parse(text).unwrap()).collect(),
            upstreams: Vec::new(),
            tags: Tags::Follow,
            prune: false,
            prune_tags: false,
        }
    }

    /// `[+]<name there>[ > <name here>]`, and how `FETCH_HEAD` mentions it.
    fn lines(chosen: Result<Vec<Chosen>>) -> Vec<String> {
        let line = |chosen: Chosen| {
            let here = chosen.destination.map(|name| format!(" > {name}")).unwrap_or_default();
            let noted = match chosen.noted {
                Noted::ForMerge => " (for merge)",
                Noted::NotForMerge => "",
                Noted::Not => " (not noted)",
            };
            format!("{}{}{here}{noted}", if chosen.force { "+" } else { "" }, chosen.name)
        };
        chosen.unwrap().into_iter().map(line).collect()
    }

    #[test]
    fn refspecs_say_what_goes_where() {
        let short = |text: &str| -> String {
            let arguments: Vec<String> = text.split(' ').map(str::to_owned).collect();
            match Spec::given(&arguments) {
                Ok(specs) => {
                    let line = |spec: &Spec| {
                        let mark = if spec.exclude { "^" } else { "" };
                        let to = spec.destination.as_ref().map(|to| format!(" > {to}")).unwrap_or_default();
                        format!("{mark}{}{}{to}", if spec.force { "+" } else { "" }, spec.source)
                    };
                    specs.iter().map(line).collect::<Vec<_>>().join(", ")
                }
                Err(_) => "refused".into(),
            }
        };
        for (text, expected) in [
            ("main", "main"),
            ("main:", "main"),
            ("+main", "main"),
            ("main:x", "main > refs/heads/x"),
            ("main:heads/x", "main > refs/heads/x"),
            ("main:tags/x", "main > refs/tags/x"),
            ("main:remotes/o/x", "main > refs/remotes/o/x"),
            ("main:refs/x/y", "main > refs/x/y"),
            (":x", "HEAD > refs/heads/x"),
            ("+main:x side", "+main > refs/heads/x, side"),
            (ALL, "+refs/heads/* > refs/remotes/o/*"),
            ("^refs/heads/x", "^refs/heads/x"),
            ("tag v1 main", "refs/tags/v1 > refs/tags/v1, main"),
            // What can't be.
            ("tag", "refused"),
            ("a..b", "refused"),
            ("main:a..b", "refused"),
            ("main:-x", "refused"),
            ("main:HEAD", "refused"),
            ("main:refs/veyra/x", "refused"),
            ("refs/heads/*:refs/x", "refused"),
            ("^refs/heads/x:y", "refused"),
        ] {
            assert_eq!(short(text), expected, "{text}");
        }
    }

    #[test]
    fn a_star_stands_for_the_rest_of_a_name() {
        for (pattern, name, expected) in [
            ("refs/heads/*", "refs/heads/a/b", Some("a/b")),
            ("refs/heads/*", "refs/tags/a", None),
            ("refs/heads/x*y", "refs/heads/xy", Some("")),
            ("refs/heads/x*y", "refs/heads/x1y", Some("1")),
            ("refs/heads/ab*ba", "refs/heads/aba", None),
            ("refs/heads/a", "refs/heads/a", Some("")),
            ("refs/heads/a", "refs/heads/ab", None),
        ] {
            assert_eq!(star(pattern, name), expected, "{pattern} {name}");
        }
    }

    #[test]
    fn what_is_fetched() {
        let refs =
            [("HEAD", 1), ("refs/heads/main", 1), ("refs/heads/side", 2), ("refs/heads/v", 3), ("refs/tags/v", 4)];
        let there = there(&refs, Some("refs/heads/main"));
        let chosen = |wish: &Wish| lines(wish.choose(&there));
        let [main, side, v] = ["main", "side", "v"].map(|name| format!("+refs/heads/{name} > refs/remotes/o/{name}"));
        let marked = |line: &str, mark: &str| format!("{line} ({mark})");

        // Without names, it is what the settings say. The upstream is for `pull`, also if they leave it out.
        let mut all = wish(&[], &[ALL]);
        assert_eq!(chosen(&all), [&*main, &*side, &*v]);
        all.upstreams = vec!["refs/heads/side".into(), "refs/heads/gone".into()];
        assert_eq!(chosen(&all), [&*main, &*marked(&side, "for merge"), &*v]);
        all.configured = wish(&[], &[ALL, "^refs/heads/side"]).configured;
        assert_eq!(chosen(&all), [&*main, &*v, "refs/heads/side (for merge)"]);
        // Without an upstream, it is the first name that the settings have, or else the default branch.
        assert_eq!(
            chosen(&wish(&[], &["side:refs/remotes/o/side", "main"])),
            ["refs/heads/side > refs/remotes/o/side (for merge)", "refs/heads/main"]
        );
        assert_eq!(chosen(&wish(&[], &[])), ["HEAD (for merge)"]);

        // Names on the command line. What follows them here moves, too.
        assert_eq!(chosen(&wish(&["side"], &[ALL])), ["refs/heads/side (for merge)", &marked(&side, "not noted")]);
        assert_eq!(chosen(&wish(&["side"], &[])), ["refs/heads/side (for merge)"]);
        assert_eq!(chosen(&wish(&["v"], &[ALL])), ["refs/tags/v (for merge)"], "a tag goes before a branch");
        assert_eq!(chosen(&wish(&["HEAD"], &[ALL])), ["HEAD (for merge)"]);
        assert_eq!(
            chosen(&wish(&["main:new", "side:refs/remotes/o/main"], &[ALL])),
            [
                "refs/heads/main > refs/heads/new (for merge)",
                "refs/heads/side > refs/remotes/o/main (for merge)",
                &marked(&side, "not noted")
            ],
            "the command line goes before the settings"
        );
        let hex = id(9).to_string();
        assert_eq!(chosen(&wish(&[&hex], &[ALL])), [format!("{hex} (for merge)")]);

        // All tags, if that is wanted.
        let mut tags = wish(&["side"], &[]);
        tags.tags = Tags::All;
        assert_eq!(chosen(&tags), ["refs/heads/side (for merge)", "refs/tags/v > refs/tags/v"]);

        let wrong = |given: &[&str]| format!("{:#}", wish(given, &[ALL]).choose(&there).unwrap_err());
        assert_eq!(wrong(&["main", "gone"]), "there is no 'gone'");
        assert_eq!(
            wrong(&["main:x", "side:x"]),
            "both 'refs/heads/main' and 'refs/heads/side' would become 'refs/heads/x' here"
        );
    }

    #[test]
    fn what_is_gone_there() {
        let there = there(&[("refs/heads/main", 1), ("refs/tags/v", 2)], None);
        let here = [
            "refs/heads/main",
            "refs/heads/old",
            "refs/remotes/o/HEAD",
            "refs/remotes/o/main",
            "refs/remotes/o/old",
            "refs/remotes/other/old",
            "refs/tags/old",
            "refs/tags/v",
        ]
        .map(str::to_owned);
        let stale = |wish: &Wish| wish.stale(&there, &here);
        assert_eq!(stale(&wish(&[], &[ALL])), ["refs/remotes/o/old"]);
        assert!(stale(&wish(&[], &[ALL, "^refs/heads/old"])).is_empty(), "it can still be there");
        assert!(stale(&wish(&["main"], &[ALL])).is_empty(), "nobody asked for the others");
        assert!(stale(&wish(&["main:old"], &[ALL])).is_empty(), "this is where it goes");
        assert_eq!(stale(&wish(&["refs/heads/*:refs/heads/*"], &[ALL])), ["refs/heads/old"]);
        let mut tags = wish(&[], &[ALL]);
        tags.prune_tags = true;
        assert_eq!(stale(&tags), ["refs/remotes/o/old", "refs/tags/old"]);
    }

    #[test]
    fn the_default_branch_there() {
        let refs = [("HEAD", 1), ("refs/heads/a", 1), ("refs/heads/main", 1), ("refs/heads/trunk", 2)];
        let preferred = ["trunk", "main"].map(str::to_owned);
        assert_eq!(there(&refs, Some("refs/heads/b")).default_branch(&preferred), Some("refs/heads/b"));
        // Old servers only say at which commit it is.
        assert_eq!(there(&refs, None).default_branch(&preferred), Some("refs/heads/main"));
        assert_eq!(there(&refs, None).default_branch(&[]), Some("refs/heads/a"));
        assert_eq!(there(&refs[1..], None).default_branch(&preferred), None);
    }
}
