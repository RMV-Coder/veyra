//! `maintenance prune` deletes nothing that is still in use: not in another worktree, not in what is in progress there, and not
//! by `undo`. Veyra may keep more than `git prune`, but never less.

use std::collections::BTreeSet;
use std::path::Path;

use super::*;

/// A commit that nothing refers to yet, with a tree and a file of its own.
struct Loose {
    commit: String,
    tree: String,
    blob: String,
}

impl Loose {
    fn all(&self) -> [&str; 3] {
        [&self.commit, &self.tree, &self.blob]
    }
}

impl Env {
    /// With one commit on `main`. (Its objects are loose, too.)
    fn with_commit() -> Env {
        let env = Env::new();
        env.steps(&["base=base", "add .", "commit -qm base"]);
        env
    }

    fn git_dir(&self) -> PathBuf {
        self.repo.join(".git")
    }

    fn one(&self, args: &[&str]) -> String {
        self.git(args).trim().to_owned()
    }

    fn loose_blob(&self, content: &str) -> String {
        let file = self.home.join("content");
        std::fs::write(&file, content).unwrap();
        self.one(&["hash-object", "-w", "--no-filters", file.to_str().unwrap()])
    }

    /// A tree with the file `f`, made with an index of its own.
    fn loose_tree(&self, blob: &str) -> String {
        let index = self.home.join("scratch-index");
        let _ = std::fs::remove_file(&index);
        let run = |args: &[&str]| {
            let out = git_cmd(self, args).env("GIT_INDEX_FILE", &index).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run(&["update-index", "--add", "--cacheinfo", &format!("100644,{blob},f")]);
        run(&["write-tree"])
    }

    fn loose_commit(&self, name: &str, parent: Option<&str>) -> Loose {
        let blob = self.loose_blob(name);
        let tree = self.loose_tree(&blob);
        let mut args = vec!["commit-tree", "-m", name, &tree];
        args.extend(parent.iter().flat_map(|p| ["-p", *p]));
        Loose { commit: self.one(&args), tree, blob }
    }

    fn object_file(&self, id: &str) -> PathBuf {
        self.git_dir().join("objects").join(&id[..2]).join(&id[2..])
    }

    fn has(&self, id: &str) -> bool {
        git_cmd(self, &["cat-file", "-e", id]).output().unwrap().status.success()
    }

    fn assert_has(&self, name: &str, commit: &Loose) {
        for (what, id) in ["commit", "tree", "file"].iter().zip(commit.all()) {
            assert!(self.has(id), "the {what} of {name} was deleted");
        }
    }

    /// Make the object writable, and delete it, overwrite it or make it look 30 days old.
    fn spoil(&self, id: &str, how: &str) {
        let file = self.object_file(id);
        writable(&file);
        match how {
            "delete" => std::fs::remove_file(&file).unwrap(),
            "damage" => std::fs::write(&file, "damaged").unwrap(),
            _ => make_old(&file),
        }
    }

    fn loose_objects(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for dir in std::fs::read_dir(self.git_dir().join("objects")).unwrap() {
            let dir = dir.unwrap();
            let name = dir.file_name().into_string().unwrap();
            if name.len() == 2 {
                let files = std::fs::read_dir(dir.path()).unwrap();
                out.extend(files.map(|f| format!("{name}{}", f.unwrap().file_name().into_string().unwrap())));
            }
        }
        out
    }

    /// `prune` in the worktree `dir`. Gives what it deleted.
    fn prune_in(&self, dir: &Path, expire: &str) -> BTreeSet<String> {
        let before = self.loose_objects();
        let out = self.veyra(&["maintenance", "prune", "--expire", expire]).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "prune in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
        before.difference(&self.loose_objects()).cloned().collect()
    }

    fn prune(&self) -> BTreeSet<String> {
        self.prune_in(&self.repo.clone(), "0s")
    }

    /// What `git prune` would delete.
    fn git_prunes(&self) -> BTreeSet<String> {
        let out = self.git(&["prune", "--expire=now", "--dry-run"]);
        out.lines().map(|line| line.split(' ').next().unwrap().to_owned()).collect()
    }

    /// A linked worktree next to the repository, detached at `HEAD`.
    fn linked(&self, name: &str) -> PathBuf {
        let path = self.home.join(name);
        self.git(&["worktree", "add", "-q", "--detach", path.to_str().unwrap()]);
        path
    }

    /// `main` with a linked worktree that is there, one that is locked, and one whose folder is gone: their names, and
    /// where Git keeps notes about them.
    fn worktrees(&self) -> Vec<(&'static str, PathBuf)> {
        let mut out = vec![("main", self.git_dir())];
        for name in ["there", "locked", "gone"] {
            let path = self.linked(name);
            match name {
                "locked" => drop(self.git(&["worktree", "lock", path.to_str().unwrap()])),
                "gone" => std::fs::remove_dir_all(path).unwrap(),
                _ => {}
            }
            out.push((name, self.git_dir().join("worktrees").join(name)));
        }
        out
    }

    fn fsck_everywhere(&self) {
        for dir in [self.repo.clone(), self.home.join("there"), self.home.join("locked")] {
            if dir.exists() {
                git_in(self, &dir, &["fsck", "--strict", "--no-dangling"]);
            }
        }
    }
}

fn writable(file: &Path) {
    let mut permissions = std::fs::metadata(file).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(file, permissions).unwrap();
}

fn make_old(file: &Path) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
    std::fs::OpenOptions::new().write(true).open(file).unwrap().set_modified(then).unwrap();
}

fn put(file: PathBuf, content: impl AsRef<[u8]>) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

fn append(file: &Path, content: &[u8]) {
    let mut all = std::fs::read(file).unwrap_or_default();
    all.extend_from_slice(content);
    put(file.to_owned(), all);
}

/// The files that can name a commit, with `@` in its place, or `~` for a short form of its name.
const NOTES: &[(&str, &str)] = &[
    ("ORIG_HEAD", "@"),
    ("MERGE_HEAD", "@"),
    ("CHERRY_PICK_HEAD", "@"),
    ("REVERT_HEAD", "@"),
    ("REBASE_HEAD", "@"),
    ("AUTO_MERGE", "@"),
    ("FETCH_HEAD", "@\tnot-for-merge\tbranch 'x' of /somewhere"),
    ("SQUASH_MSG", "Squashed commit of the following:\n\ncommit @\nAuthor: x"),
    ("MERGE_AUTOSTASH", "@"),
    ("BISECT_HEAD", "@"),
    ("BISECT_EXPECTED_REV", "@"),
    ("BISECT_LOG", "# bad: [@] x"),
    ("rebase-merge/autostash", "@"),
    ("rebase-merge/orig-head", "@"),
    ("rebase-merge/onto", "@"),
    ("rebase-merge/stopped-sha", "@"),
    ("rebase-merge/git-rebase-todo", "pick @ # x\nexec true"),
    ("rebase-merge/git-rebase-todo.backup", "noop\npick ~ x"),
    ("rebase-merge/done", "fixup -C ~ # x"),
    ("rebase-merge/rewritten-list", "@ @"),
    ("rebase-apply/autostash", "@"),
    ("rebase-apply/orig-head", "@"),
    ("rebase-apply/0001", "From @ Mon Sep 17 00:00:00 2001"),
    ("sequencer/head", "@"),
    ("sequencer/todo", "pick ~ x\nrevert ~ x"),
    ("sequencer/abort-safety", "@"),
    ("veyra/rebase-todo", "pick ~ x"),
    ("refs/bisect/good-1", "@"),
    ("refs/worktree/mine", "@"),
    ("refs/rewritten/label", "@"),
];

/// The list is complete, and nothing is deleted yet.
#[test]
fn a_dry_run_lists_what_would_be_deleted() {
    require_git!();
    let env = Env::with_commit();
    for i in 0..25 {
        env.loose_blob(&format!("garbage {i}\n"));
    }
    let before = env.loose_objects();
    let dry = env.ok(&["maintenance", "prune", "--expire", "0s", "--dry-run"]);
    assert_eq!(env.loose_objects(), before);
    let announced: BTreeSet<String> =
        dry.lines().filter_map(|line| line.strip_prefix("would prune ").map(str::to_owned)).collect();
    let deleted = env.prune();
    assert!(deleted.len() == 25 && deleted == announced, "{dry}");
}

/// Whatever a worktree names stays, wherever `prune` runs.
#[test]
fn prune_keeps_what_every_worktree_names() {
    require_git!();
    for from in ["main", "there"] {
        let env = Env::with_commit();
        let worktrees = env.worktrees();
        let mut named = Vec::new();
        for (worktree, dir) in &worktrees {
            for (file, content) in NOTES {
                let name = format!("{file} of {worktree}");
                let commit = env.loose_commit(&name, None);
                let content = content.replace('@', &commit.commit).replace('~', &commit.commit[..10]);
                put(dir.join(file), format!("{content}\n"));
                named.push((name, commit));
            }
            // HEAD itself, and where it was.
            let (head, before) = (format!("HEAD of {worktree}"), format!("the reflog of {worktree}"));
            let (at, was) = (env.loose_commit(&head, None), env.loose_commit(&before, None));
            put(dir.join("HEAD"), format!("{}\n", at.commit));
            append(
                &dir.join("logs/HEAD"),
                format!("{} {} T <t@e> 1700000000 +0000\tx\n", was.commit, at.commit).as_bytes(),
            );
            named.extend([(head, at), (before, was)]);
        }
        let garbage = env.loose_commit("garbage", None);
        let dir = if from == "main" { env.repo.clone() } else { env.home.join(from) };
        let deleted = env.prune_in(&dir, "0s");
        for (name, commit) in &named {
            env.assert_has(name, commit);
        }
        assert_eq!(deleted, garbage.all().map(str::to_owned).into(), "from {from}");
        env.fsck_everywhere();
    }
}

/// What is staged is nowhere else, and neither may be what an index notes for later.
#[test]
fn prune_keeps_what_every_index_names() {
    require_git!();
    let env = Env::with_commit();
    env.steps(&["switch -qc side", "base=side", "commit -qam side", "switch -q main", "base=main", "commit -qam main"]);
    let mut dirs = vec![env.repo.clone()];
    let kinds = ["plain", "split", "version4", "sparse", "conflict", "gone"];
    dirs.extend(kinds.map(|name| env.linked(name)));
    let mut kept = Vec::new();
    for dir in &dirs {
        let kind = dir.file_name().unwrap().to_str().unwrap().to_owned();
        let git = |args: &[&str]| git_in(&env, dir, args).trim().to_owned();
        // A conflict that is resolved: `checkout -m` can bring it back.
        let sides = [1, 2, 3].map(|stage| env.loose_blob(&format!("{kind}: side {stage}\n")));
        let entries: Vec<String> =
            sides.iter().enumerate().map(|(i, id)| format!("100644 {id} {}\tboth\n", i + 1)).collect();
        std::fs::write(env.home.join("entries"), entries.concat()).unwrap();
        let input = std::fs::File::open(env.home.join("entries")).unwrap();
        let mut cmd = git_cmd(&env, &["update-index", "--index-info"]);
        assert!(cmd.current_dir(dir).stdin(input).status().unwrap().success());
        if kind != "conflict" {
            std::fs::write(dir.join("both"), format!("{kind}: resolved\n")).unwrap();
            git(&["add", "both"]);
            kept.push((format!("{kind}: resolved"), git(&["rev-parse", ":both"])));
        }
        kept.extend(sides.map(|id| (format!("{kind}: a side of the conflict"), id)));
        std::fs::create_dir_all(dir.join("folder/deep")).unwrap();
        for file in ["staged", "folder/one", "folder/deep/two"] {
            std::fs::write(dir.join(file), format!("{kind}: {file}\n")).unwrap();
            git(&["add", file]);
            kept.push((format!("{kind}: {file}"), git(&["rev-parse", &format!(":{file}")])));
        }
        match kind.as_str() {
            "split" => {
                git(&["update-index", "--split-index"]);
                std::fs::write(dir.join("more"), "more\n").unwrap();
                git(&["add", "more"]);
                kept.push(("split: more".into(), git(&["rev-parse", ":more"])));
            }
            "version4" => drop(git(&["update-index", "--index-version", "4"])),
            "sparse" => {
                // Then the index has only the tree of the folder.
                git(&["commit", "-qm", "sparse"]);
                kept.push(("sparse: folder".into(), git(&["rev-parse", "HEAD:folder"])));
                git(&["sparse-checkout", "set", "--cone", "--sparse-index", "nothing"]);
                assert!(git(&["ls-files", "--sparse"]).contains("folder/\n"));
                let first = git(&["rev-parse", "HEAD~1"]);
                std::fs::write(env.git_dir().join("worktrees/sparse/HEAD"), format!("{first}\n")).unwrap();
                std::fs::remove_file(env.git_dir().join("worktrees/sparse/logs/HEAD")).unwrap();
            }
            _ => {}
        }
        if !["conflict", "sparse"].contains(&kind.as_str()) {
            // (This notes the trees in the index.)
            kept.push((format!("{kind}: the tree"), git(&["write-tree"])));
        }
    }
    std::fs::remove_dir_all(env.home.join("gone")).unwrap();
    let garbage = env.loose_blob("garbage\n");
    let git_prunes = env.git_prunes();
    let deleted = env.prune();
    for (name, id) in &kept {
        assert!(!git_prunes.contains(id) && env.has(id), "{name} was deleted");
    }
    assert!(deleted.contains(&garbage) && deleted.is_subset(&git_prunes));
    for dir in dirs.iter().filter(|dir| dir.exists()) {
        git_in(&env, dir, &["fsck", "--strict", "--no-dangling"]);
    }
}

/// Names are bytes in Git. A reflog with one that isn't UTF-8 was skipped as a whole.
#[test]
fn prune_reads_reflogs_with_any_bytes() {
    require_git!();
    let env = Env::with_commit();
    env.git(&["branch", "other"]);
    env.linked("there");
    let head = env.one(&["rev-parse", "HEAD"]);
    let logs = ["logs/HEAD", "logs/refs/heads/other", "logs/refs/stash", "worktrees/there/logs/HEAD"];
    let commits = logs.map(|log| {
        let (old, new) = (env.loose_commit(&format!("old {log}"), None), env.loose_commit(&format!("new {log}"), None));
        let mut line = format!("{} {} J", old.commit, new.commit).into_bytes();
        line.extend_from_slice(b"\xf6rg <j@e> 1700000000 +0000\tgr\xfc\xdfe\n");
        line.extend_from_slice(format!("{} {head} T <t@e> 1700000000 +0000\tback\n", new.commit).as_bytes());
        append(&env.git_dir().join(log), &line);
        (log, old, new)
    });
    env.prune();
    for (log, old, new) in &commits {
        env.assert_has(log, old);
        env.assert_has(log, new);
    }
    env.fsck_everywhere();
}

/// If something is damaged, what is behind it can't be known. Then nothing is deleted, wherever Git stops, too.
/// The exception is a damaged object that is old and that nothing needs: newer versions of Git (2.56, but not 2.52)
/// stop there, although nothing in use can be behind it.
#[test]
fn prune_stops_if_it_cannot_know_what_is_needed() {
    require_git!();
    // What is prepared, and whether Veyra stops. Where that isn't what Git does, it stops and Git doesn't.
    let cases: &[(&str, bool, bool)] = &[
        // These may be missing.
        ("reflog: delete commit", false, false),
        ("reflog: delete blob", false, false),
        ("ref: delete blob", false, false),
        ("orig: delete commit", false, false),
        ("orig: delete tree", false, false),
        ("orig: delete parent", false, false),
        ("dangling symbolic ref", false, false),
        ("lock file", false, false),
        ("linked: no HEAD", false, false),
        ("old garbage is damaged", false, false),
        // These may not.
        ("reflog: delete tree", true, true),
        ("reflog: delete parent", true, true),
        ("ref: delete commit", true, true),
        ("ref: delete tree", true, true),
        ("ref: delete parent", true, true),
        ("ref: damage tree", true, true),
        ("autostash: delete commit", true, true),
        ("linked: delete commit", true, true),
        ("linked: delete tree", true, true),
        ("nonsense in a ref", true, true),
        ("empty ref", true, true),
        ("nonsense in packed-refs", true, true),
        ("nonsense in the index", true, true),
        ("linked: nonsense in the index", true, true),
        ("linked: nonsense in HEAD", true, false),
    ];
    // All differences from what is expected of Git are shown together, because its versions differ.
    let mut git_differs = Vec::new();
    for (case, stops, git_stops) in cases {
        let env = Env::with_commit();
        env.linked("there");
        let parent = env.loose_commit("parent", None);
        let commit = env.loose_commit("commit", Some(&parent.commit));
        let garbage = env.loose_commit("garbage", None);
        let dir = env.git_dir();
        let linked = dir.join("worktrees/there");
        let mut names = None;
        if let Some((place, (how, what))) =
            case.split_once(": ").and_then(|(place, rest)| Some((place, rest.split_once(' ')?)))
            && ["delete", "damage"].contains(&how)
        {
            let line = format!("{}\n", commit.commit);
            match place {
                "ref" => put(dir.join("refs/heads/x"), line),
                "orig" => put(dir.join("ORIG_HEAD"), line),
                "autostash" => put(dir.join("rebase-merge/autostash"), line),
                "linked" => put(linked.join("HEAD"), line),
                _ => append(
                    &dir.join("logs/HEAD"),
                    format!("{0} {0} T <t@e> 1700000000 +0000\tx\n", commit.commit).as_bytes(),
                ),
            }
            let id = match what {
                "commit" => &commit.commit,
                "tree" => &commit.tree,
                "blob" => &commit.blob,
                _ => &parent.commit,
            };
            env.spoil(id, how);
            names = Some(id.clone());
        } else {
            match *case {
                "dangling symbolic ref" => put(dir.join("refs/remotes/o/HEAD"), "ref: refs/remotes/o/main\n"),
                "lock file" => put(dir.join("refs/heads/x.lock"), ""),
                "linked: no HEAD" => std::fs::remove_file(linked.join("HEAD")).unwrap(),
                "old garbage is damaged" => env.spoil(&garbage.tree, "damage"),
                "nonsense in a ref" => put(dir.join("refs/heads/x"), "nonsense\n"),
                "empty ref" => put(dir.join("refs/heads/x"), ""),
                "nonsense in packed-refs" => put(dir.join("packed-refs"), "nonsense\n"),
                "nonsense in the index" => put(dir.join("index"), "nonsense\n"),
                "linked: nonsense in the index" => put(linked.join("index"), "nonsense\n"),
                "linked: nonsense in HEAD" => put(linked.join("HEAD"), "nonsense\n"),
                other => panic!("{other}"),
            }
        }
        let before = env.loose_objects();
        let git = git_cmd(&env, &["prune", "--expire=now", "--dry-run"]).output().unwrap();
        if !git.status.success() != *git_stops && *case != "old garbage is damaged" {
            git_differs.push(format!("{case}: {:?}, {}", git.status.code(), String::from_utf8_lossy(&git.stderr)));
        }
        // (Where a file that Veyra needs is nonsense, it can't even open the repository.)
        let out = env.veyra(&["maintenance", "prune", "--expire", "0s"]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(!out.status.success(), *stops, "{case}: {said}");
        if *stops {
            assert_eq!(env.loose_objects(), before, "{case}");
            assert!(names.is_none_or(|id| said.contains(&id)), "{case}: {said}");
            assert!(said.contains("nothing was deleted") || case.contains("nonsense in"), "{case}: {said}");
        } else {
            assert!(!env.object_file(&garbage.commit).exists(), "{case}");
            // What is still there of something that is damaged stays.
            if let Some(id) = names.filter(|_| case.starts_with("orig")) {
                let behind = [&commit.commit, &commit.tree, &commit.blob, &parent.commit];
                let behind = if id == commit.commit { &behind[..0] } else { &behind[..2] };
                assert!(behind.iter().all(|other| **other == id || env.has(other)), "{case}");
            }
        }
    }
    assert!(git_differs.is_empty(), "git: {git_differs:#?}");
}

/// As in Git, the grace period of an object is also one for what it needs.
#[test]
fn prune_keeps_old_objects_that_young_ones_need() {
    require_git!();
    let env = Env::with_commit();
    let old = env.loose_commit("old", None);
    let young = env.loose_commit("young", Some(&old.commit));
    let packed = env.loose_commit("in a young pack", None);
    let garbage = env.loose_commit("garbage", None);
    // Only the commit is packed.
    std::fs::write(env.home.join("list"), format!("{}\n", packed.commit)).unwrap();
    let pack = env.git_dir().join("objects/pack/pack");
    let mut cmd = git_cmd(&env, &["pack-objects", "-q", pack.to_str().unwrap()]);
    let list = std::fs::File::open(env.home.join("list")).unwrap();
    assert!(cmd.stdin(list).output().unwrap().status.success());
    env.spoil(&packed.commit, "delete");
    let old_ones = [&old.all()[..], &young.all()[1..], &packed.all()[1..], &garbage.all()[..]].concat();
    old_ones.iter().for_each(|id| env.spoil(id, "age"));

    assert_eq!(env.prune_in(&env.repo.clone(), "2w"), garbage.all().map(str::to_owned).into());
    for (name, commit) in [("old", &old), ("young", &young), ("packed", &packed)] {
        env.assert_has(name, commit);
    }
    // Without a grace period, they go, except for what is in the pack.
    let deleted = env.prune();
    assert!(deleted.contains(&young.commit) && deleted.contains(&old.blob));
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

/// In these clones, some objects are missing on purpose.
#[test]
fn prune_works_in_shallow_and_partial_clones() {
    require_git!();
    let env = Env::with_commit();
    env.steps(&["base=2", "d/x=x", "add .", "commit -qm 2", "base=3", "commit -qam 3"]);
    env.git(&["config", "uploadpack.allowFilter", "true"]);
    env.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let url = format!("file:///{}", env.repo.to_str().unwrap().replace('\\', "/").trim_start_matches('/'));
    for (i, options) in
        [&["--depth=1"][..], &["--filter=blob:none"], &["--filter=tree:0"], &["--depth=2", "--filter=blob:none"]]
            .into_iter()
            .enumerate()
    {
        for tool in ["git", "veyra"] {
            let clone = env.home.join(format!("clone-{tool}-{i}"));
            let mut args = vec!["clone"];
            // (Veyra's options take their values as words of their own, too.)
            args.extend(options);
            args.extend([url.as_str(), clone.to_str().unwrap()]);
            let mut cmd = if tool == "git" { git_cmd(&env, &args) } else { env.veyra(&args) };
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{tool} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            let git = |args: &[&str]| git_in(&env, &clone, args).trim().to_owned();
            std::fs::write(clone.join("mine"), "mine\n").unwrap();
            git(&["add", "mine"]);
            git(&["commit", "-qm", "mine"]);
            std::fs::write(clone.join("staged"), "staged\n").unwrap();
            git(&["add", "staged"]);
            std::fs::write(env.home.join("content"), "garbage").unwrap();
            let garbage = git(&["hash-object", "-w", env.home.join("content").to_str().unwrap()]);
            let mut cmd = env.veyra(&["maintenance", "prune", "--expire", "0s"]);
            let out = cmd.current_dir(&clone).output().unwrap();
            assert!(out.status.success(), "{tool} {options:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(
                !git_cmd(&env, &["cat-file", "-e", &garbage]).current_dir(&clone).output().unwrap().status.success()
            );
            git(&["cat-file", "-e", ":staged"]);
            git(&["fsck", "--no-dangling"]);
            if options.len() == 1 && options[0].starts_with("--filter") {
                // An own tree that is missing was never promised, so that is damage.
                let tree = git(&["rev-parse", "HEAD^{tree}"]);
                let file = clone.join(".git/objects").join(&tree[..2]).join(&tree[2..]);
                writable(&file);
                std::fs::remove_file(&file).unwrap();
                let mut cmd = env.veyra(&["maintenance", "prune", "--expire", "0s"]);
                let out = cmd.current_dir(&clone).output().unwrap();
                assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains(&tree), "{options:?}");
            }
        }
    }
}

/// A replaced object is still there under its name, and Git can stop replacing it at any time.
#[test]
fn prune_keeps_what_is_replaced() {
    require_git!();
    let env = Env::with_commit();
    let (old, new) = (env.loose_commit("old", None), env.loose_commit("new", None));
    env.git(&["update-ref", "refs/heads/x", &old.commit]);
    env.git(&["replace", &old.commit, &new.commit]);
    env.prune();
    env.assert_has("the replaced commit", &old);
    env.assert_has("the one in its place", &new);
}

/// Every step back, and forward again, also after nothing but the journal knows of the objects.
#[test]
fn undo_and_checkpoints_work_after_a_prune() {
    require_git!();
    let env = Env::with_commit();
    let linked = env.linked("there");
    for dir in [env.repo.clone(), linked] {
        let veyra = |args: &[&str]| {
            let out = env.veyra(args).current_dir(&dir).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success() || said.contains("conflict"), "{args:?} in {}: {said}", dir.display());
            String::from_utf8(out.stdout).unwrap()
        };
        let git = |args: &[&str]| git_in(&env, &dir, args);
        let write = |file: &str, content: &str| std::fs::write(dir.join(file), content).unwrap();
        let state = || {
            let files: Vec<_> = exact_files(&dir).into_iter().filter(|f| !format!("{f:?}").contains(".git")).collect();
            format!(
                "{}{}{}{files:?}",
                git(&["log", "--format=%T %s"]),
                git(&["ls-files", "-s"]),
                git(&["stash", "list"])
            )
        };
        let forget = || {
            // What is left is what the journal names.
            git(&["reflog", "expire", "--expire=now", "--expire-unreachable=now", "HEAD", "refs/heads/main"]);
            let _ = std::fs::remove_file(env.git_dir().join("ORIG_HEAD"));
            env.prune_in(&dir, "0s");
        };
        let mut states = vec![state()];
        let run = |states: &mut Vec<String>, args: &[&str]| {
            veyra(args);
            forget();
            states.push(state());
        };
        write("base", "committed\n");
        run(&mut states, &["add", "base"]);
        run(&mut states, &["commit", "-m", "second"]);
        write("new", "staged, and then thrown away\n");
        run(&mut states, &["add", "new"]);
        write("base", "not even staged\n");
        run(&mut states, &["stash", "push"]);
        run(&mut states, &["stash", "drop"]);
        run(&mut states, &["reset", "--hard", "HEAD~1"]);
        git(&["fsck", "--strict", "--no-dangling"]);

        let steps = states.len() - 1;
        for i in (0..steps).rev() {
            veyra(&["undo"]);
            forget();
            // (The files that weren't staged yet stay as they are.)
            let (now, then) = (state(), &states[i]);
            assert_eq!(now.split('[').next(), then.split('[').next(), "undo to {i} in {}", dir.display());
        }
        for (i, then) in states.iter().enumerate().skip(1) {
            veyra(&["redo"]);
            forget();
            assert_eq!(state().split('[').next(), then.split('[').next(), "redo to {i} in {}", dir.display());
        }
        write("draft", "only in a checkpoint\n");
        veyra(&["checkpoint", "-m", "draft"]);
        std::fs::remove_file(dir.join("draft")).unwrap();
        forget();
        let list: serde_json::Value = serde_json::from_str(&veyra(&["checkpoint", "list", "--json"])).unwrap();
        veyra(&["checkpoint", "restore", list[0]["id"].as_str().unwrap()]);
        assert_eq!(std::fs::read_to_string(dir.join("draft")).unwrap(), "only in a checkpoint\n");
        git(&["fsck", "--strict", "--no-dangling"]);
    }
}

/// The sides of a conflict can be nowhere else, if they come from a merge of merges, for example. The journal has them in a
/// copy of the index.
#[test]
fn undo_brings_back_a_conflict_after_a_prune() {
    require_git!();
    let env = Env::with_commit();
    env.steps(&["switch -qc side", "base=side", "commit -qam side", "switch -q main", "base=main", "commit -qam main"]);
    assert!(!env.veyra(&["merge", "side"]).output().unwrap().status.success());
    let sides = [1, 2, 3].map(|stage| env.loose_blob(&format!("made up {stage}\n")));
    let entries = sides.iter().enumerate().map(|(i, id)| format!("100644 {id} {}\tbase\n", i + 1));
    let zero = "0".repeat(40);
    std::fs::write(env.home.join("entries"), format!("0 {zero}\tbase\n{}", entries.collect::<String>())).unwrap();
    let mut cmd = git_cmd(&env, &["update-index", "--index-info"]);
    assert!(cmd.stdin(std::fs::File::open(env.home.join("entries")).unwrap()).status().unwrap().success());
    let staged = env.git(&["ls-files", "-s"]);
    env.ok(&["merge", "--abort"]);
    env.prune();
    env.ok(&["undo"]);
    assert_eq!(env.git(&["ls-files", "-s"]), staged);
    for id in &sides {
        assert!(env.has(id), "a side of the conflict was deleted");
    }
}

/// All of it at once, against Git: what Veyra deletes, Git deletes, too.
#[test]
fn prune_never_deletes_more_than_git() {
    require_git!();
    let env = Env::with_commit();
    // The journal, with a stash, a deleted branch and a linked worktree that was removed.
    env.commit_file("a", "a\n", "a");
    env.steps(&["a=changed"]);
    env.ok(&["stash", "push"]);
    env.ok(&["branch", "short-lived"]);
    env.ok(&["branch", "-D", "short-lived"]);
    let brief = env.home.join("brief");
    env.ok(&["worktree", "add", brief.to_str().unwrap()]);
    std::fs::write(brief.join("a"), "work\n").unwrap();
    env.ok(&["worktree", "remove", "--force", brief.to_str().unwrap()]);
    // Notes in all worktrees, except that these are what they really are where Git reads them.
    for (worktree, dir) in env.worktrees() {
        for (file, content) in NOTES {
            let commit = env.loose_commit(&format!("{file} of {worktree}"), None);
            let content = content.replace('@', &commit.commit).replace('~', &commit.commit[..10]);
            put(dir.join(file), format!("{content}\n"));
        }
        let commit = env.loose_commit(&format!("reflog of {worktree}"), None);
        let mut line = format!("{} {0} J", commit.commit).into_bytes();
        line.extend_from_slice(b"\xf6rg <j@e> 1700000000 +0000\tx\n");
        append(&dir.join("logs/HEAD"), &line);
    }
    for dir in [env.repo.clone(), env.home.join("there"), env.home.join("locked")] {
        std::fs::write(dir.join("staged"), format!("{}\n", dir.display())).unwrap();
        git_in(&env, &dir, &["add", "staged"]);
        git_in(&env, &dir, &["write-tree"]);
    }
    let tag = env.loose_commit("tagged", None);
    env.git(&["tag", "-a", "-m", "x", "v1", &tag.commit]);
    env.git(&["tag", "file", &env.loose_blob("a tagged file")]);
    let garbage = env.loose_commit("garbage", None);

    let git_prunes = env.git_prunes();
    let dry = env.ok(&["maintenance", "prune", "--expire", "0s", "--dry-run"]);
    let deleted = env.prune_in(&env.home.join("there"), "0s");
    let more: Vec<_> = deleted.difference(&git_prunes).collect();
    assert!(more.is_empty(), "Git keeps these: {more:?}");
    assert!(garbage.all().iter().all(|id| deleted.contains(*id)));
    assert!(deleted.iter().all(|id| dry.contains(&format!("would prune {id}\n"))), "{dry}");
    env.fsck_everywhere();
}

/// With what was staged there, the commits that were on no branch, and its own journal.
#[test]
fn undo_brings_back_a_removed_worktree_after_a_prune() {
    require_git!();
    let env = Env::with_commit();
    let there = env.linked("there");
    let git = |args: &[&str]| git_in(&env, &there, args);
    std::fs::write(there.join("a"), "committed\n").unwrap();
    git(&["add", "a"]);
    git(&["commit", "-qm", "on no branch"]);
    std::fs::write(there.join("a"), "thrown away\n").unwrap();
    let veyra = |args: &[&str]| env.veyra(args).current_dir(&there).assert().success();
    veyra(&["reset", "--hard"]);
    std::fs::write(there.join("b"), "staged\n").unwrap();
    git(&["add", "b"]);
    let state = || format!("{}{}{:?}", git(&["log", "--format=%H"]), git(&["ls-files", "-s"]), exact_files(&there));
    let before = state();
    env.ok(&["worktree", "remove", "--force", there.to_str().unwrap()]);
    env.prune();
    env.ok(&["undo"]);
    assert_eq!(state(), before);
    env.prune();
    // The first `undo` takes back `git add`, the second one the reset.
    veyra(&["undo"]);
    veyra(&["undo"]);
    assert_eq!(std::fs::read_to_string(there.join("a")).unwrap(), "thrown away\n");
    env.fsck_everywhere();
}

/// `branch -d` only looked at the worktree where it ran. Without its branch, a worktree has no commits any more.
#[test]
fn a_branch_that_another_worktree_uses_is_not_deleted() {
    require_git!();
    let env = Env::with_commit();
    for name in ["out", "rebased", "bisected", "free"] {
        env.git(&["branch", name]);
    }
    let out = env.home.join("out");
    env.git(&["worktree", "add", "-q", out.to_str().unwrap(), "out"]);
    env.linked("there");
    env.linked("other");
    put(env.git_dir().join("worktrees/there/rebase-merge/head-name"), "refs/heads/rebased\n");
    put(env.git_dir().join("worktrees/other/BISECT_START"), "bisected\n");
    put(env.git_dir().join("worktrees/other/BISECT_LOG"), "");
    for (dir, branch, deleted) in [
        (&env.repo, "out", false),
        (&env.repo, "rebased", false),
        (&env.repo, "bisected", false),
        (&out, "main", false),
        (&env.repo, "free", true),
    ] {
        for flag in ["-d", "-D"] {
            let there = env.git(&["for-each-ref"]);
            let done = env.veyra(&["branch", flag, branch]).current_dir(dir).output().unwrap().status.success();
            assert_eq!(done, deleted, "{flag} {branch}");
            if deleted {
                env.git(&["branch", branch]);
            } else {
                assert_eq!(env.git(&["for-each-ref"]), there, "{flag} {branch}");
            }
            let git = git_cmd(&env, &["branch", flag, branch]).current_dir(dir).output().unwrap();
            assert_eq!(git.status.success(), deleted, "git {flag} {branch}");
            if deleted {
                env.git(&["branch", branch]);
            }
        }
    }
    // All of them are merged into `main`.
    let left = |env: &Env| env.git(&["for-each-ref", "--format=%(refname:short)", "refs/heads"]);
    let all = left(&env);
    env.veyra(&["branch", "cleanup", "--dry-run"]).assert().success().stdout(predicates::str::contains("delete free"));
    assert_eq!(left(&env), all);
    env.veyra(&["branch", "cleanup"]).assert().success();
    assert_eq!(left(&env).split_whitespace().collect::<Vec<_>>(), ["bisected", "main", "out", "rebased"]);
    env.veyra(&["branch", "cleanup"]).assert().success();
}
