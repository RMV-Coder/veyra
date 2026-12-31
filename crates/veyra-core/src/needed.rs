//! Which objects are still in use, so that `maintenance prune` doesn't delete them.
//!
//! As in Git, that is what the refs, reflogs and indexes of all worktrees name, with everything behind it, and what an
//! object needs that is too young to be deleted. Veyra also keeps what the other files in there name, such as `ORIG_HEAD` or
//! the list of a rebase, and what its journal needs for `undo`, `redo` and checkpoints.
//!
//! If an object is missing or a file can't be read, nobody knows what else is needed. That is an error then, and nothing
//! may be deleted. As in Git, some things may be missing: where a ref was once, contents of files (nothing is behind them),
//! and what shallow and partial clones leave out.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::objs::Kind;

use crate::Repo;
use crate::maintenance::{Pack, loose_objects};

/// The objects that are in use, and whether what is behind them was looked at.
pub struct Needed(HashMap<ObjectId, bool>);

impl Needed {
    pub fn contains(&self, id: &ObjectId) -> bool {
        self.0.contains_key(id)
    }
}

/// The directories below a Git directory whose files name objects.
const DIRECTORIES: &[&str] = &["refs", "logs", "rebase-merge", "rebase-apply", "sequencer", "veyra"];

/// Lists of commits, which can have short names there.
const LISTS: &[&str] = &["git-rebase-todo", "git-rebase-todo.backup", "done", "todo", "rebase-todo"];

/// What needs an object.
#[derive(Clone)]
enum By {
    File(Rc<str>),
    Object(ObjectId),
}

impl std::fmt::Display for By {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            By::File(name) => write!(f, "{name}"),
            By::Object(id) => write!(f, "object {id}"),
        }
    }
}

/// Which objects may be missing.
#[derive(Clone, Copy, PartialEq)]
enum MayMiss {
    Nothing,
    /// Those that are named, but not what is behind them.
    Named,
    Everything,
}

/// An object that another one names.
struct Link {
    id: ObjectId,
    is_blob: bool,
    is_parent: bool,
}

struct Search<'r> {
    repo: &'r Repo,
    odb: gix::OdbHandle,
    needed: HashMap<ObjectId, bool>,
    /// These have to be there.
    named: Vec<(ObjectId, By)>,
    /// From reflogs.
    past: HashMap<ObjectId, By>,
    /// Kept as far as they are there.
    noted: HashSet<ObjectId>,
    /// Commits whose parents may be missing, because the clone is shallow.
    cut: HashSet<ObjectId>,
    /// What the objects from the promisor remote name, once that matters.
    promised: Option<HashSet<ObjectId>>,
    /// The files in the journal that were read.
    read: HashSet<(ObjectId, String)>,
    /// These files are from the journal, so they may name what is gone.
    is_saved: bool,
}

impl Repo {
    /// The objects that are in use in any worktree, or by an object that was made after `young`.
    pub fn needed_objects(&self, young: SystemTime) -> Result<Needed> {
        let mut odb = self.git.objects.clone();
        // An object that is replaced still has to stay, with what it needs itself.
        odb.ignore_replacements = true;
        let mut search = Search {
            repo: self,
            odb,
            needed: HashMap::new(),
            named: Vec::new(),
            past: HashMap::new(),
            noted: HashSet::new(),
            cut: HashSet::new(),
            promised: None,
            read: HashSet::new(),
            is_saved: false,
        };
        search.read_everything()?;
        search.walk_all(young)?;
        Ok(Needed(search.needed))
    }
}

impl Search<'_> {
    fn read_everything(&mut self) -> Result<()> {
        let common = self.repo.common_dir().to_owned();
        self.read_git_dir(&common, "")?;
        // All that there are notes about, also if the worktree is locked or its folder is gone.
        for (id, dir) in entries(&common.join("worktrees"))? {
            if std::fs::metadata(&dir).with_context(|| format!("could not read {}", dir.display()))?.is_dir() {
                self.read_git_dir(&dir, &format!("worktrees/{id}/"))?;
            }
        }
        // (`GIT_INDEX_FILE`)
        let index = self.repo.index_path();
        if let Some(data) = read(&index)? {
            self.read_index(&data, &index, &index.display().to_string().into())?;
        }
        // Last, because Git puts a ref there before it deletes its own file.
        let packed = common.join("packed-refs");
        for line in read(&packed)?.unwrap_or_default().lines() {
            let hex = line.strip_prefix(b"^").unwrap_or(line).split(|b| *b == b' ').next().unwrap_or_default();
            match ObjectId::from_hex(hex) {
                Ok(id) => self.name(id, &line.to_str_lossy().split(' ').next_back().unwrap_or_default().into()),
                Err(_) if line.is_empty() || line.starts_with(b"#") => {}
                Err(_) => bail!("{} is damaged: it has the line {:?}", packed.display(), line.as_bstr()),
            }
        }
        Ok(())
    }

    /// All files in the Git directory of a worktree that name objects.
    fn read_git_dir(&mut self, dir: &Path, label: &str) -> Result<()> {
        let is_note = |name: &str| name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        let mut files = entries(dir)?;
        files.retain(|(name, path)| (is_note(name) || matches!(name.as_str(), "index" | "shallow")) && !path.is_dir());
        files.push(("info/grafts".into(), dir.join("info/grafts")));
        for name in DIRECTORIES {
            files_below(&dir.join(name), name, &mut files)?;
        }
        for (name, path) in files.iter().filter(|(name, _)| name != "veyra/lock") {
            if let Some(data) = read(path)? {
                self.read_file(name, &data, path, &format!("{label}{name}").into())?;
            }
        }
        Ok(())
    }

    /// Note what the file `name` (below a Git directory) names. `path` is where it is, and `by` how to call it.
    fn read_file(&mut self, name: &str, data: &[u8], path: &Path, by: &Rc<str>) -> Result<()> {
        let last = name.rsplit('/').next().unwrap_or_default();
        if name == "HEAD" || name.starts_with("refs/") {
            return self.read_ref(last, data, path, by);
        } else if name == "index" || name.starts_with("sharedindex.") {
            return self.read_index(data, path, by);
        } else if name.starts_with("logs/") {
            let words = data.lines().flat_map(|line| line.split(|b| *b == b' ').take(2));
            for id in words.filter_map(|hex| ObjectId::from_hex(hex).ok()).filter(|id| !id.is_null()) {
                if self.is_saved {
                    self.noted.insert(id);
                } else {
                    self.past.entry(id).or_insert_with(|| By::File(by.clone()));
                }
            }
            return Ok(());
        }
        let hex_len = self.repo.object_hash().len_in_hex();
        if matches!(name, "shallow" | "info/grafts") {
            self.cut.extend(data.lines().filter_map(|line| ObjectId::from_hex(line.get(..hex_len)?).ok()));
        }
        for id in ids_in(data, hex_len) {
            if matches!(last, "autostash" | "orig-head" | "MERGE_AUTOSTASH") {
                self.name(id, by);
            } else {
                self.noted.insert(id);
            }
        }
        if LISTS.contains(&last) {
            self.read_short_names(data, hex_len)?;
        } else if name == "veyra/oplog.jsonl" {
            self.read_journal(data)?;
        }
        Ok(())
    }

    /// The object `id` has to be there, because `by` needs it.
    fn name(&mut self, id: ObjectId, by: &Rc<str>) {
        if self.is_saved {
            self.noted.insert(id);
        } else {
            self.named.push((id, By::File(by.clone())));
        }
    }

    fn read_ref(&mut self, last: &str, data: &[u8], path: &Path, by: &Rc<str>) -> Result<()> {
        let id = data.get(..self.repo.object_hash().len_in_hex()).and_then(|hex| ObjectId::from_hex(hex).ok());
        // Git doesn't take these as refs.
        let is_other = last.starts_with('.') || last.ends_with(".lock");
        match id.filter(|id| !id.is_null()) {
            Some(id) if is_other => {
                self.noted.insert(id);
            }
            Some(id) => self.name(id, by),
            // (The ref that it stands for is read, too.)
            None if is_other || self.is_saved || data.starts_with(b"ref:") => {}
            None => bail!("{} is damaged: it names neither an object nor a ref", path.display()),
        }
        Ok(())
    }

    fn read_index(&mut self, data: &[u8], path: &Path, by: &Rc<str>) -> Result<()> {
        let index = match InIndex::read(data, self.repo.object_hash()) {
            Ok(index) => index,
            Err(_) if self.is_saved => return Ok(()),
            Err(err) => return Err(err.context(format!("could not read the index {}", path.display()))),
        };
        for id in index.files {
            self.needed.entry(id).or_insert(false);
        }
        for id in index.trees {
            self.name(id, by);
        }
        if let Some(shared) = index.shared.filter(|_| !self.is_saved) {
            let path = path.with_file_name(format!("sharedindex.{shared}"));
            let data =
                read(&path)?.with_context(|| format!("{} is missing, but the index {by} needs it", path.display()))?;
            self.read_index(&data, &path, by)?;
        }
        Ok(())
    }

    /// Keep all objects that a word in `data` can be a short name of.
    fn read_short_names(&mut self, data: &[u8], hex_len: usize) -> Result<()> {
        let is_short = |word: &&[u8]| (4..hex_len).contains(&word.len()) && word.iter().all(u8::is_ascii_hexdigit);
        let words: HashSet<&[u8]> = data.fields().filter(is_short).collect();
        for word in words {
            let prefix = gix::hash::Prefix::from_hex(word.to_str()?).map_err(|e| anyhow!("{e}"))?;
            let found = self.odb.lookup_prefix(prefix, Some(&mut self.noted));
            found.map_err(|e| anyhow!("could not look for objects: {e}"))?;
        }
        Ok(())
    }

    /// Whatever an operation in Veyra's journal names, `undo`, `redo` or `checkpoint restore` can need. That includes what
    /// is named in files that it saved: an index with conflicts, what was in progress, and the notes about a worktree.
    fn read_journal(&mut self, data: &[u8]) -> Result<()> {
        let hex_len = self.repo.object_hash().len_in_hex();
        let was_saved = std::mem::replace(&mut self.is_saved, true);
        for (key, name) in
            [("index_blob", Some("index")), ("stash_log", Some("stash")), ("in_progress", None), ("notes", None)]
        {
            let start = format!("\"{key}\":\"");
            for at in data.find_iter(&start) {
                let hex = data.get(at + start.len()..at + start.len() + hex_len);
                let Some(id) = hex.and_then(|hex| ObjectId::from_hex(hex).ok()) else { continue };
                match name {
                    Some(name) => self.read_saved_file(id, name)?,
                    None => self.read_saved_files(id, "")?,
                }
            }
        }
        self.is_saved = was_saved;
        Ok(())
    }

    fn read_saved_files(&mut self, tree: ObjectId, prefix: &str) -> Result<()> {
        if !self.read.insert((tree, prefix.to_owned())) {
            return Ok(());
        }
        let Some((Kind::Tree, data)) = self.object(tree)? else { return Ok(()) };
        for entry in
            gix::objs::TreeRef::from_bytes(&data, self.repo.object_hash()).map_err(|e| damaged(tree, e))?.entries
        {
            let name = format!("{prefix}{}", entry.filename.to_str_lossy());
            if entry.mode.is_tree() {
                self.read_saved_files(entry.oid.to_owned(), &format!("{name}/"))?;
            } else {
                self.read_saved_file(entry.oid.to_owned(), &name)?;
            }
        }
        Ok(())
    }

    fn read_saved_file(&mut self, id: ObjectId, name: &str) -> Result<()> {
        if self.read.insert((id, name.to_owned()))
            && let Some((_, data)) = self.object(id)?
        {
            self.read_file(name, &data, Path::new(name), &name.into())?;
        }
        Ok(())
    }

    /// `None` if it is missing.
    fn object(&self, id: ObjectId) -> Result<Option<(Kind, Vec<u8>)>> {
        let mut buf = Vec::new();
        let found = gix::prelude::Find::try_find(&self.odb, &id, &mut buf).map_err(|e| damaged(id, e))?;
        let kind = found.map(|data| data.kind);
        Ok(kind.map(|kind| (kind, buf)))
    }

    /// What the object names. `None` if it is missing.
    fn links(&self, id: ObjectId, can_be_blob: bool) -> Result<Option<Vec<Link>>> {
        // (Nothing is behind the content of a file, and that can be large.)
        if can_be_blob {
            match gix::prelude::Header::try_header(&self.odb, &id).map_err(|e| damaged(id, e))? {
                None => return Ok(None),
                Some(header) if header.kind() == Kind::Blob => return Ok(Some(Vec::new())),
                Some(_) => {}
            }
        }
        let Some((kind, data)) = self.object(id)? else { return Ok(None) };
        let hash = self.repo.object_hash();
        let link = |id: ObjectId, is_blob| Link { id, is_blob, is_parent: false };
        Ok(Some(match kind {
            Kind::Commit => {
                let commit = gix::objs::CommitRef::from_bytes(&data, hash).map_err(|e| damaged(id, e))?;
                let parents = commit.parents().map(|id| Link { id, is_blob: false, is_parent: true });
                std::iter::once(link(commit.tree(), false)).chain(parents).collect()
            }
            Kind::Tree => {
                let tree = gix::objs::TreeRef::from_bytes(&data, hash).map_err(|e| damaged(id, e))?;
                // (The commit of a submodule is in another repository.)
                let entries = tree.entries.iter().filter(|e| !e.mode.is_commit());
                entries.map(|e| link(e.oid.to_owned(), !e.mode.is_tree())).collect()
            }
            Kind::Tag => {
                let tag = gix::objs::TagRef::from_bytes(&data, hash).map_err(|e| damaged(id, e))?;
                vec![link(tag.target(), tag.target_kind == Kind::Blob)]
            }
            Kind::Blob => Vec::new(),
        }))
    }

    fn walk_all(&mut self, young: SystemTime) -> Result<()> {
        // (In this order: what is behind an object is only looked at once, so first where nothing may be missing.)
        let named = std::mem::take(&mut self.named);
        self.walk(named, MayMiss::Nothing)?;
        let past = std::mem::take(&mut self.past).into_iter().collect();
        self.walk(past, MayMiss::Named)?;
        for (id, _, _, modified) in loose_objects(self.repo)? {
            if modified > young && !self.needed.contains_key(&id) {
                self.noted.insert(id);
            }
        }
        for pack in Pack::all(self.repo)?.iter().filter(|pack| pack.modified > young) {
            self.noted.extend(pack.objects(self.repo)?.into_iter().filter(|id| !self.needed.contains_key(id)));
        }
        let by = By::File("a note".into());
        let noted = std::mem::take(&mut self.noted).into_iter().map(|id| (id, by.clone())).collect();
        self.walk(noted, MayMiss::Everything)
    }

    /// Note these objects and everything behind them as needed.
    fn walk(&mut self, named: Vec<(ObjectId, By)>, may_miss: MayMiss) -> Result<()> {
        let mut todo: Vec<(ObjectId, By, bool)> = named.into_iter().map(|(id, by)| (id, by, true)).collect();
        while let Some((id, by, is_named)) = todo.pop() {
            if self.needed.get(&id) == Some(&true) {
                continue;
            }
            let Some(links) = self.links(id, is_named)? else {
                let is_fine = match may_miss {
                    MayMiss::Nothing => false,
                    MayMiss::Named => is_named,
                    MayMiss::Everything => true,
                };
                if is_fine || self.is_promised(id)? {
                    continue;
                }
                bail!("object {id} is missing, but {by} needs it");
            };
            self.needed.insert(id, true);
            for link in links {
                if link.is_blob {
                    self.needed.entry(link.id).or_insert(false);
                } else if link.is_parent && self.cut.contains(&id) {
                    self.noted.insert(link.id);
                } else {
                    todo.push((link.id, By::Object(id), false));
                }
            }
        }
        Ok(())
    }

    /// Is this a partial clone, and does an object from its remote name this one? Then that can send it. An object that only
    /// one from here names is really missing.
    fn is_promised(&mut self, id: ObjectId) -> Result<bool> {
        if !self.repo.is_partial() {
            return Ok(false);
        }
        if self.promised.is_none() {
            let mut promised = HashSet::new();
            for pack in Pack::all(self.repo)?.iter().filter(|pack| pack.path.with_extension("promisor").exists()) {
                for id in pack.objects(self.repo)? {
                    promised.insert(id);
                    promised.extend(self.links(id, true)?.into_iter().flatten().map(|link| link.id));
                }
            }
            self.promised = Some(promised);
        }
        Ok(self.promised.as_ref().is_some_and(|promised| promised.contains(&id)))
    }
}

fn damaged(id: ObjectId, err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("object {id} can't be read: {err}")
}

/// `None` if there is no such file.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("could not read {}", path.display())),
    }
}

/// What is in a directory, with the names. Nothing if there is no such directory.
fn entries(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let failed = || format!("could not read {}", dir.display());
    let found = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        found => found.with_context(failed)?,
    };
    found
        .map(|entry| entry.map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).with_context(failed))
        .collect()
}

/// All files in `dir` and below, with their paths from there, which start with `name`.
fn files_below(dir: &Path, name: &str, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for (entry, path) in entries(dir)? {
        let name = format!("{name}/{entry}");
        match std::fs::metadata(&path) {
            Ok(md) if md.is_dir() => files_below(&path, &name, out)?,
            Ok(_) => out.push((name, path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
        }
    }
    Ok(())
}

/// The full object names in a text: hexadecimal numbers of exactly that length.
fn ids_in(text: &[u8], hex_len: usize) -> impl Iterator<Item = ObjectId> {
    let numbers = text.split(|b| !b.is_ascii_hexdigit()).filter(move |number| number.len() == hex_len);
    numbers.filter_map(|hex| ObjectId::from_hex(hex).ok()).filter(|id| !id.is_null())
}

/// The objects that an index file names. (gitoxide doesn't say which ones the resolved conflicts name, and drops what else a
/// shared index has.)
#[derive(Debug, Default, PartialEq)]
struct InIndex {
    /// The contents of files, with those of conflicts that were resolved.
    files: Vec<ObjectId>,
    /// The folders of a sparse index, and the trees that Git knows to be the same as the entries.
    trees: Vec<ObjectId>,
    /// The index that has the rest of the entries.
    shared: Option<ObjectId>,
}

const SUBMODULE: u32 = 0o160000;
const FOLDER: u32 = 0o040000;

impl InIndex {
    fn read(data: &[u8], hash: gix::hash::Kind) -> Result<InIndex> {
        let end = data.len().checked_sub(hash.len_in_bytes()).context("it is too short")?;
        let (content, checksum) = data.split_at(end);
        let checksum = ObjectId::try_from(checksum).map_err(|e| anyhow!("{e}"))?;
        // (With `index.skipHash`, there is none.)
        if !checksum.is_null() {
            let mut hasher = gix::hash::hasher(hash);
            hasher.update(content);
            if hasher.try_finalize()? != checksum {
                bail!("its checksum is wrong");
            }
        }
        let mut out = InIndex::default();
        let mut rest = Bytes { rest: content, hash };
        if rest.take(4)? != b"DIRC" {
            bail!("it isn't an index");
        }
        let version = rest.number()?;
        if !(2..=4).contains(&version) {
            bail!("it has the unknown version {version}");
        }
        for _ in 0..rest.number()? {
            let before = rest.rest.len();
            rest.take(24)?;
            let mode = rest.number()?;
            rest.take(12)?;
            let id = rest.id()?;
            let has_more_flags = rest.take(2)?[0] & 0x40 != 0;
            rest.take(if has_more_flags { 2 } else { 0 })?;
            if version == 4 {
                // How much of the path before this one to leave out.
                while rest.take(1)?[0] & 0x80 != 0 {}
            }
            rest.until(0)?;
            if version < 4 {
                rest.take((before - rest.rest.len()).wrapping_neg() % 8)?;
            }
            match mode {
                SUBMODULE => {}
                FOLDER => out.trees.push(id),
                _ => out.files.push(id),
            }
        }
        while !rest.rest.is_empty() {
            let name = rest.take(4)?;
            let size = rest.number()? as usize;
            let mut part = Bytes { rest: rest.take(size)?, hash };
            match name {
                b"TREE" => {
                    while !part.rest.is_empty() {
                        part.until(0)?;
                        let is_valid = !part.until(b' ')?.starts_with(b"-");
                        part.until(b'\n')?;
                        if is_valid {
                            out.trees.push(part.id()?);
                        }
                    }
                }
                b"REUC" => {
                    while !part.rest.is_empty() {
                        part.until(0)?;
                        let mut modes = [0; 3];
                        for mode in &mut modes {
                            *mode = u32::from_str_radix(part.until(0)?.to_str()?, 8)?;
                        }
                        for mode in modes.into_iter().filter(|mode| *mode != 0) {
                            let id = part.id()?;
                            if mode != SUBMODULE {
                                out.files.push(id);
                            }
                        }
                    }
                }
                b"link" => out.shared = Some(part.id()?).filter(|id| !id.is_null()),
                b"sdir" => {}
                // Without knowing these, an index can't be understood. The others are optional.
                _ if name[0].is_ascii_lowercase() => bail!("it has the unknown extension {:?}", name.as_bstr()),
                _ => {}
            }
        }
        Ok(out)
    }
}

/// Bytes that are read from the start.
struct Bytes<'a> {
    rest: &'a [u8],
    hash: gix::hash::Kind,
}

impl<'a> Bytes<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.rest.split_at_checked(len).context("it ends too early")?;
        self.rest = rest;
        Ok(taken)
    }

    /// What is before the next byte `end`, which is skipped.
    fn until(&mut self, end: u8) -> Result<&'a [u8]> {
        let len = self.rest.find_byte(end).context("it ends too early")?;
        let taken = self.take(len)?;
        self.take(1)?;
        Ok(taken)
    }

    fn number(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }

    fn id(&mut self) -> Result<ObjectId> {
        ObjectId::try_from(self.take(self.hash.len_in_bytes())?).map_err(|e| anyhow!("{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stash::tests::Fixture;

    const SHA1: gix::hash::Kind = gix::hash::Kind::Sha1;

    fn id(digit: char) -> ObjectId {
        ObjectId::from_hex(digit.to_string().repeat(40).as_bytes()).unwrap()
    }

    #[test]
    fn only_numbers_of_the_right_length_are_ids() {
        let (a, b) = (id('a'), id('b'));
        let text = format!("# bad: [{a}] x\n{b}\r\n{a}{b} {a}0 {} g{b}g {}", &b.to_string()[1..], "0".repeat(40));
        assert_eq!(ids_in(text.as_bytes(), 40).collect::<Vec<_>>(), [a, b, b]);
        assert_eq!(ids_in(text.as_bytes(), 64).count(), 0);
        assert_eq!(ids_in(b"J\xf6rg \xff", 40).count(), 0);
    }

    /// An index file with these entries and extensions, but without a checksum.
    fn index(version: u32, entries: &[(u32, ObjectId, &str)], extensions: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut out = [&b"DIRC"[..], &version.to_be_bytes(), &(entries.len() as u32).to_be_bytes()].concat();
        for (mode, id, path) in entries {
            let start = out.len();
            out.extend([0; 24]);
            out.extend(mode.to_be_bytes());
            out.extend([0; 12]);
            out.extend(id.as_bytes());
            // (This one is marked as skip-worktree.)
            let has_more_flags = path.ends_with('+') && version > 2;
            out.extend(if has_more_flags { &[0x40, 0, 0x40, 0][..] } else { &[0, 0] });
            out.extend(if version == 4 { &[0x80, 1][..] } else { &[] });
            out.extend(path.as_bytes());
            out.push(0);
            while version < 4 && (out.len() - start) % 8 != 0 {
                out.push(0);
            }
        }
        for (name, data) in extensions {
            out.extend(*name);
            out.extend((data.len() as u32).to_be_bytes());
            out.extend(data);
        }
        out.extend([0; 20]);
        out
    }

    #[test]
    fn an_index_names_files_folders_and_more() {
        let entries = [
            (0o100644, id('1'), "a"),
            (0o100755, id('2'), "folder/file+"),
            (SUBMODULE, id('3'), "module"),
            (FOLDER, id('4'), "sparse/"),
            (0o120000, id('5'), "1234567"),
        ];
        let tree =
            [&b"\x003 1\n"[..], id('6').as_bytes(), b"folder\x00-1 1\n", b"deep\x001 0\n", id('7').as_bytes()].concat();
        let resolved = [
            &b"a\x00100644\x000\x00160000\x00"[..],
            id('8').as_bytes(),
            id('9').as_bytes(),
            b"b\x000\x00100644\x000\x00",
            id('a').as_bytes(),
        ]
        .concat();
        let link = [id('b').as_bytes(), b"whatever"].concat();
        for version in 2..=4 {
            let data = index(
                version,
                &entries,
                &[
                    (b"TREE", tree.clone()),
                    (b"REUC", resolved.clone()),
                    (b"link", link.clone()),
                    (b"sdir", vec![]),
                    (b"XYZW", vec![1]),
                ],
            );
            let found = InIndex::read(&data, SHA1).unwrap();
            assert_eq!(found.files, ['1', '2', '5', '8', 'a'].map(id), "version {version}");
            assert_eq!(found.trees, ['4', '6', '7'].map(id), "version {version}");
            assert_eq!(found.shared, Some(id('b')));
            // Cut off anywhere, it isn't taken for a shorter one.
            for len in 0..data.len() - 20 {
                let cut = [&data[..len], &[0; 20]].concat();
                let whole = |found: InIndex| found.files.len() >= 3 && found.trees.contains(&id('4'));
                assert!(InIndex::read(&cut, SHA1).ok().is_none_or(whole), "version {version}, {len} bytes");
            }
        }
        assert!(InIndex::read(&index(2, &[], &[(b"abcd", vec![])]), SHA1).is_err(), "an unknown extension");
        assert!(InIndex::read(&index(5, &[], &[]), SHA1).is_err());
        let mut wrong = index(2, &entries, &[]);
        *wrong.last_mut().unwrap() = 1;
        assert!(InIndex::read(&wrong, SHA1).is_err(), "a wrong checksum");
    }

    #[test]
    fn the_index_that_veyra_writes_is_understood() {
        let fx = Fixture::new();
        fx.commit(&[("b", "b\n")]);
        let data = std::fs::read(fx.repo.index_path()).unwrap();
        let expected: Vec<ObjectId> = fx.repo.load_index().unwrap().entries().iter().map(|e| e.id).collect();
        assert_eq!(InIndex::read(&data, SHA1).unwrap().files, expected);
        assert_eq!(expected.len(), 3);
    }

    /// What the journal saved can name objects itself.
    #[test]
    fn what_the_journal_saved_is_read() {
        let fx = Fixture::new();
        let blob = |text: &str| fx.repo.write_blob(text.as_bytes()).unwrap();
        let [side, stashed, picked, was] = ["side", "stashed", "picked", "was"].map(blob);
        let conflict = fx.repo.write_blob(&index(2, &[(0o100644, side, "a")], &[])).unwrap();
        let stashes = blob(&format!("{0} {stashed} T <t@e> 1 +0000\tx\n", ObjectId::null(SHA1)));
        let tree = |files: &[(&str, ObjectId)]| {
            let mut editor = fx.repo.git().edit_tree(fx.repo.empty_tree_id()).unwrap();
            for (path, id) in files {
                editor.upsert(*path, gix::objs::tree::EntryKind::Blob, *id).unwrap();
            }
            editor.write().unwrap().detach()
        };
        let todo = blob(&format!("pick {} x\n", &picked.to_string()[..12]));
        let progress = tree(&[("sequencer/todo", todo)]);
        let journal = blob(&format!("{{\"x\":\"{was}\"}}\n"));
        let notes = tree(&[("veyra/oplog.jsonl", journal), ("index", blob("nonsense"))]);
        let line = format!(
            "{{\"index_blob\":\"{conflict}\",\"stash_log\":\"{stashes}\",\"in_progress\":\"{progress}\",\"notes\":\"{notes}\",\
             \"gone\":\"{}\"}}\n",
            id('e')
        );
        let later = SystemTime::now() + std::time::Duration::from_secs(60);
        for (written, is_kept) in [(false, false), (true, true)] {
            if written {
                std::fs::create_dir_all(fx.repo.veyra_dir()).unwrap();
                std::fs::write(fx.repo.veyra_dir().join("oplog.jsonl"), &line).unwrap();
            }
            let needed = fx.repo.needed_objects(later).unwrap();
            for id in [side, stashed, picked, was, conflict, stashes, progress, todo, journal, notes] {
                assert_eq!(needed.contains(&id), is_kept, "{id}");
            }
            assert!(!needed.contains(&id('e')));
        }
    }
}
