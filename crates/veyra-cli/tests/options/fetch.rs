//! Fetching chosen branches, deleting those that are gone, and `FETCH_HEAD`.

use super::*;

/// A repository with the remote `../o.git`, in which much has happened since the last fetch: `main` and `side` have a new
/// commit, `rewritten` has another one instead, `gone` was deleted and `new` was made. There are new tags on new commits (`v2`,
/// `onside`) and on known ones (`old`, `oldnote`), `moved` is somewhere else, and `light` was deleted.
fn fetch_env() -> Env {
    let env = Env::new();
    env.steps(&["config gc.auto 0", "config maintenance.auto false"]);
    env.steps(&["a=one", "add a", "commit -qm one", "a=two", "commit -qam two"]);
    env.steps(&["tag -a v1 -m v1", "tag light", "tag moved", "branch side", "branch gone", "branch x"]);
    env.steps(&["switch -qc rewritten", "r=r", "add r", "commit -qm r", "switch -q main"]);
    env.steps(&["clone -q --bare . ../o.git", "remote add origin ../o.git", "fetch -q"]);
    env.steps(&[
        "symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main",
        "branch -q -D gone x",
        "branch other",
    ]);
    env.steps(&["branch -q -u origin/main main", "branch -q -u origin/side side"]);

    let there = env.copy_all();
    there.steps(&["branch -q -D other", "a=three", "commit -qam three", "branch new", "tag -a v2 -m v2"]);
    there.steps(&["tag old main~2", "tag -a oldnote -m oldnote main~2", "tag -f moved", "tag -d light"]);
    there.steps(&["switch -q side", "s=s", "add s", "commit -qm s", "tag onside"]);
    there.steps(&["switch -q rewritten", "reset -q --hard HEAD~1", "r=other", "add r", "commit -qm other"]);
    there.steps(&["push -q --force ../o.git refs/heads/*:refs/heads/* refs/tags/*:refs/tags/* :gone :refs/tags/light"]);
    let remote = env.repo.join("../o.git");
    std::fs::remove_dir_all(&remote).unwrap();
    copy_dir(&there.repo.join("../o.git"), &remote);
    without_examples(env)
}

/// The other repository gets another commit on `side`, with the tag `late`.
const OLDER: &[&str] = &[
    "clone -q ../o.git ../t",
    "-C ../t switch -q side",
    "-C ../t commit -q --allow-empty -m s2",
    "-C ../t tag late",
    "-C ../t push -q origin side late",
];

/// Every case leaves the same branches, tags, settings and `FETCH_HEAD` behind as with Git, and `undo` takes that back.
fn assert_fetches(cases: &[(&[&str], &str)]) {
    let template = fetch_env();
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
}

#[test]
fn fetch_gets_what_git_gets() {
    require_git!();
    const ON_SIDE: &[&str] = &["switch -q side"];
    const ON_OTHER: &[&str] = &["switch -q other"];
    const PULLS: &[&str] = &["-C ../o.git update-ref refs/pull/1/head side"];
    assert_fetches(&[
        (&[], "fetch"),
        (&[], "fetch -q"),
        (&[], "fetch origin"),
        (ON_SIDE, "fetch"),
        (ON_OTHER, "fetch"),
        (&["checkout -q --detach"], "fetch"),
        // Chosen branches and tags.
        (&[], "fetch origin main"),
        (&[], "fetch origin main side"),
        (&[], "fetch origin side side"),
        (&[], "fetch origin refs/heads/main"),
        (&[], "fetch origin heads/side"),
        (&[], "fetch origin +main"),
        (&[], "fetch origin side: main"),
        (&[], "fetch origin HEAD"),
        (&[], "fetch origin moved"),
        (&[], "fetch origin refs/tags/v2"),
        (&[], "fetch origin tag v2"),
        (&[], "fetch origin tag v2 side"),
        (&["-C ../o.git branch v2 main~1"], "fetch origin v2"),
        (&["-C ../o.git branch v2 main~1"], "fetch origin"),
        (&[], "fetch . refs/remotes/origin/main"),
        (PULLS, "fetch origin refs/pull/1/head"),
        (PULLS, "fetch origin refs/pull/1/head:pr"),
        (PULLS, "fetch origin refs/pull/*:refs/remotes/origin/pr/*"),
        (&[], "fetch origin refs/pull/*:refs/remotes/origin/pr/*"),
        (&["-C ../o.git update-ref refs/notes/commits side"], "fetch origin refs/notes/commits"),
        // Where they are to go.
        (&[], "fetch origin main:new2"),
        (&[], "fetch origin side:other"),
        (&[], "fetch origin +side:refs/x/y"),
        (&[], "fetch origin +rewritten:rewritten"),
        (&[], "fetch origin side:tags/t"),
        (&[], "fetch origin side:remotes/z/y"),
        (&[], "fetch origin side:heads/z"),
        (&[], "fetch origin main:refs/tags/t"),
        (&[], "fetch origin main:refs/remotes/origin/main"),
        (&[], "fetch origin main side:refs/remotes/origin/main"),
        (&[], "fetch origin side:refs/x/a side:refs/x/b"),
        (&[], "fetch origin v1:refs/x/y"),
        (&[], "fetch origin HEAD:z"),
        (&[], "fetch origin :x"),
        (&[], "fetch origin refs/heads/*:refs/remotes/y/*"),
        (&[], "fetch origin ^refs/heads/new refs/heads/*:refs/x/*"),
        (ON_OTHER, "fetch origin main:main"),
        (&["checkout -q --detach"], "fetch origin main:main"),
        (OLDER, "fetch"),
        // Tags of commits that are here already.
        (&["fetch -q", "-C ../o.git tag later main", "-C ../o.git tag -a -m later later2 main~1"], "fetch"),
        (&["fetch -q", "-C ../o.git tag -a -m later later main"], "fetch origin main"),
        (&["config remote.origin.tagOpt --no-tags"], "fetch"),
        (&["config remote.origin.tagOpt --no-tags"], "fetch origin main:new2"),
        (&["tag -d moved", "config remote.origin.tagOpt --tags"], "fetch"),
        (&["tag -d moved", "config remote.origin.tagOpt --tags"], "fetch origin main"),
        (&["fetch -q"], "fetch"),
        (&["d/x=x"], "@d fetch"),
    ]);
}

/// A commit can be asked for by its id, but not by an abbreviation.
#[test]
fn fetch_takes_ids() {
    require_git!();
    let template = fetch_env();
    let id = |name: &str| git_in(&template, &template.repo.join("../o.git"), &["rev-parse", name]).trim().to_owned();
    let (main, old, tag) = (id("main"), id("side~1"), id("v2"));
    let lines = [
        format!("fetch origin {main}"),
        format!("fetch origin {main}:new2"),
        format!("fetch origin {main} side"),
        format!("fetch ../o.git {main}"),
        format!("fetch origin {old}"),
        format!("fetch origin {tag}"),
        format!("fetch origin {}", &main[..12]),
        format!("fetch origin {}", "1".repeat(40)),
    ];
    in_parallel(&lines, |line| wrong(&template, &[], line));
}

#[test]
fn fetch_follows_the_settings() {
    require_git!();
    const NO_HEAD: &str = "symbolic-ref -d refs/remotes/origin/HEAD";
    const UNSET: &[&str] = &["config --unset remote.origin.fetch"];
    const ONLY_SIDE: &[&str] = &["config remote.origin.fetch +refs/heads/side:refs/remotes/origin/side"];
    assert_fetches(&[
        // Which branches.
        (UNSET, "fetch"),
        (UNSET, "fetch origin"),
        (UNSET, "fetch origin main"),
        (&[UNSET[0], "switch -q other"], "fetch"),
        (&[UNSET[0], "config branch.main.merge refs/heads/gone"], "fetch"),
        (ONLY_SIDE, "fetch"),
        (ONLY_SIDE, "fetch origin main"),
        (&[ONLY_SIDE[0], "switch -q other"], "fetch"),
        (&["config --add remote.origin.fetch refs/heads/zzz:refs/heads/zzz"], "fetch"),
        (&["config --add remote.origin.fetch ^refs/heads/new"], "fetch"),
        (&["config --add remote.origin.fetch ^refs/heads/side"], "fetch origin side"),
        (&["config --add remote.origin.fetch ^refs/heads/side"], "fetch -p"),
        // (The tags of a branch that is left out are fetched.)
        (&[OLDER, &["config --add remote.origin.fetch ^refs/heads/side"]].concat(), "fetch"),
        (&["config remote.origin.fetch refs/heads/main"], "fetch"),
        (&["config remote.origin.fetch refs/nothing/*:refs/x/*"], "fetch"),
        (&["config remote.origin.fetch refs/nothing/*:refs/x/*"], "fetch origin main"),
        (&["config --add remote.origin.fetch refs/heads/main:refs/heads/copy"], "fetch origin main"),
        (&["config --add branch.main.merge refs/heads/side"], "fetch"),
        (&["config branch.main.merge refs/heads/gone"], "fetch"),
        (&["config branch.other.merge refs/heads/side", "switch -q other"], "fetch"),
        // Which remote.
        (&["remote rename origin up"], "fetch"),
        (&["remote rename origin up", "switch -q other"], "fetch"),
        (&["remote add b ../o.git", "switch -q other"], "fetch"),
        (&["remote add b ../o.git"], "fetch b"),
        (&["config branch.main.remote .", "config branch.main.merge refs/heads/side"], "fetch"),
        (
            &["config branch.other.remote ../o.git", "config branch.other.merge refs/heads/side", "switch -q other"],
            "fetch",
        ),
        (&["config remote.origin.url ../o.git/"], "fetch origin main"),
        (&["config remote.origin.url ../o"], "fetch origin main"),
        (&["config remote.origin.url ./../o.git"], "fetch origin main"),
        (&["config remote.origin.url ../o.git/."], "fetch origin main"),
        (&["config remote.origin.url short:.git", "config url.../o.insteadOf short:"], "fetch origin main"),
        (&[], "fetch ../o.git"),
        (&[], "fetch ../o.git main"),
        (&[], "fetch . side"),
        (&["init -q --bare ../empty.git", "remote add e ../empty.git"], "fetch e"),
        // What the remote's default branch is.
        (&[NO_HEAD], "fetch"),
        (&[NO_HEAD], "fetch origin main"),
        (&[NO_HEAD, "config remote.origin.followRemoteHEAD never"], "fetch"),
        (&[NO_HEAD, "-C ../o.git update-ref --no-deref HEAD side"], "fetch"),
        (&[NO_HEAD, "-C ../o.git symbolic-ref HEAD refs/heads/nothing"], "fetch"),
        (&["-C ../o.git symbolic-ref HEAD refs/heads/side"], "fetch"),
        (&["-C ../o.git symbolic-ref HEAD refs/heads/side", "config remote.origin.followRemoteHEAD always"], "fetch"),
    ]);

    // Earlier clones by Veyra have the default branch as a commit, which stays there forever. Git only makes a name of it again
    // with `--prune`.
    let env = fetch_env();
    env.steps(&[NO_HEAD, "update-ref refs/remotes/origin/HEAD main~1"]);
    let start = env.copy_all();
    env.ok(&["fetch"]);
    assert_eq!(env.git(&["symbolic-ref", "refs/remotes/origin/HEAD"]).trim(), "refs/remotes/origin/main");
    env.ok(&["undo"]);
    assert_eq!(refs(&env.repo.join(".git")), refs(&start.repo.join(".git")));

    // A folder here can be fetched from without `./`.
    env.steps(&["clone -q --bare ../o.git inside.git"]);
    let there = env.git(&["-C", "inside.git", "rev-parse", "main"]);
    for name in ["inside", "inside.git"] {
        for veyra in [true, false] {
            std::fs::remove_file(env.repo.join(".git/FETCH_HEAD")).ok();
            let out = run_line(&env, veyra, &format!("fetch {name} main"));
            assert!(out.status.success(), "{name}: {}", said(&out));
            assert_eq!(env.git(&["rev-parse", "FETCH_HEAD"]), there, "{name}");
        }
    }
}

#[test]
fn fetch_deletes_what_is_gone_there() {
    require_git!();
    const PRUNE: &str = "config fetch.prune true";
    const TAGS: &str = "config fetch.pruneTags true";
    // Without it, all tags would be given up because of this one.
    const NOT_MOVED: &str = "tag -d moved";
    const FOLDER: [&str; 2] = ["-C ../o.git branch -D x", "-C ../o.git branch x/y main"];
    assert_fetches(&[
        (&[], "fetch -p"),
        (&[], "fetch --prune origin"),
        (&[], "fetch -q --prune"),
        (&[], "fetch -p origin main"),
        (&[], "fetch -p origin +refs/heads/*:refs/remotes/origin/*"),
        (&[PRUNE], "fetch"),
        (&[PRUNE], "fetch --no-prune"),
        (&[PRUNE], "fetch origin side"),
        (&["config remote.origin.prune true", "config fetch.prune false"], "fetch"),
        (&["config remote.origin.prune false", PRUNE], "fetch"),
        (&[TAGS, NOT_MOVED, "tag mine"], "fetch -p"),
        (&["config remote.origin.pruneTags true", NOT_MOVED, "tag mine"], "fetch -p"),
        (&[TAGS, NOT_MOVED, "tag mine"], "fetch -p origin main"),
        (&FOLDER, "fetch -p"),
        (&["pack-refs --all", FOLDER[0], FOLDER[1]], "fetch -p"),
        (&[FOLDER[0], FOLDER[1], "fetch -q -p", "-C ../o.git branch -D x/y", "-C ../o.git branch x main"], "fetch -p"),
        (&["symbolic-ref -d refs/remotes/origin/HEAD", "update-ref refs/remotes/origin/HEAD main~1"], "fetch -p"),
        // The default branch.
        (&["-C ../o.git symbolic-ref HEAD refs/heads/side", "-C ../o.git branch -D main"], "fetch -p"),
        (&["-C ../o.git branch -D main side x rewritten new"], "fetch -p"),
    ]);
}

/// If Git refuses, nothing is fetched or changed, but an old `FETCH_HEAD` is gone.
#[test]
fn fetch_refuses_what_git_refuses() {
    require_git!();
    const BOTH: &str = "config --add remote.origin.fetch refs/heads/main:refs/heads/main";
    assert_fetches(&[
        (&[], "fetch origin main:main"),
        (&[], "fetch origin refs/heads/*:refs/heads/*"),
        (&["switch -q other", "worktree add -q ../w side"], "fetch origin side:side"),
        (
            &["switch -q side", "o=o", "add o", "commit -qm o", "g rebase -q rewritten --exec false"],
            "fetch origin +side:side",
        ),
        (&["switch -q side", "bisect start HEAD HEAD~1", "checkout -q --detach"], "fetch origin side:side"),
        (&["init -q ../n"], "-C ../n fetch ../o.git main:main"),
        (&[], "fetch . main~1"),
        (&[BOTH], "fetch"),
        (&[BOTH], "fetch origin main"),
        (&[], "fetch origin zzz"),
        (&["fetch -q"], "fetch origin zzz"),
        (&[], "fetch origin main zzz"),
        (&[], "fetch nothing"),
        (&["fetch -q"], "fetch nothing main"),
        (&[], "fetch origin main:new2 side:new2"),
        (&[], "fetch origin refs/heads/*"),
        (&[], "fetch origin main~1"),
        (&[], "fetch origin main:a..b"),
        (&[], "fetch origin tag"),
        (&["init -q --bare ../empty.git", "remote add e ../empty.git"], "fetch e main"),
        (&["init -q --bare ../empty.git"], "fetch ../empty.git"),
    ]);
}

/// Steps, a command, and the refs that stay and that change.
type Partly = (&'static [&'static str], &'static str, &'static [&'static str], &'static [&'static str]);

/// Where only some branches can't be updated, the exit code says so, and the others are updated. (Git 2.52 says that it
/// updated them, too, but it doesn't.)
#[test]
fn fetch_updates_what_it_can() {
    require_git!();
    let template = fetch_env();
    let mut cases: Vec<Partly> = vec![
        (&[], "fetch origin rewritten:rewritten side:new2", &["refs/heads/rewritten"], &["refs/heads/new2"]),
        (
            &["update-ref refs/x/y rewritten"],
            "fetch origin side:refs/x/y main",
            &["refs/x/y"],
            &["refs/remotes/origin/main"],
        ),
        (
            &["switch -q other"],
            "fetch origin side:rewritten main:main",
            &["refs/heads/rewritten"],
            &["refs/heads/main"],
        ),
        (&[], "fetch origin tag moved side", &["refs/tags/moved"], &["refs/remotes/origin/side"]),
        (&[], "fetch origin v1:newtag side", &[], &["refs/remotes/origin/side"]),
        (
            &["-C ../o.git branch -D x", "-C ../o.git branch x/y main"],
            "fetch",
            &["refs/remotes/origin/x"],
            &["refs/remotes/origin/main", "refs/remotes/origin/new"],
        ),
        (
            &["config remote.origin.fetch refs/heads/*:refs/remotes/origin/*"],
            "fetch",
            &["refs/remotes/origin/rewritten"],
            &["refs/remotes/origin/main", "refs/remotes/origin/new", "refs/tags/v2"],
        ),
    ];
    // Names that only differ in case would be the same file.
    if cfg!(any(windows, target_os = "macos")) {
        const PACK: &str = "-C ../o.git pack-refs --all";
        const BOTH: &[&str] =
            &["-C ../o.git update-ref refs/heads/Foo side", PACK, "-C ../o.git update-ref refs/heads/foo main", PACK];
        cases.push((
            BOTH,
            "fetch",
            &["refs/remotes/origin/foo"],
            &["refs/remotes/origin/Foo", "refs/remotes/origin/main", "refs/tags/v2"],
        ));
    }
    in_parallel(&cases, |(before, line, stay, change)| {
        let start = template.copy_all();
        start.go(before);
        let [git, veyra] = [false, true].map(|veyra| {
            let env = start.copy_all();
            let out = run_line(&env, veyra, line);
            let noted = std::fs::read_to_string(env.repo.join(".git/FETCH_HEAD")).unwrap_or_default();
            (env, out, noted)
        });
        let mut wrong = Vec::new();
        if git.1.status.success() || veyra.1.status.success() {
            wrong.push(format!("{before:?}, {line}: succeeds\n    {}", said(&veyra.1)));
        }
        wrong.extend(different(format!("{before:?}, {line}: FETCH_HEAD"), &veyra.2, &git.2));
        let [was, now] = [&start, &veyra.0].map(|env| refs(&env.repo.join(".git")));
        for name in *stay {
            if was.get(*name) != now.get(*name) {
                wrong.push(format!("{before:?}, {line}: {name} changed\n    {}", said(&veyra.1)));
            }
        }
        for name in *change {
            if was.get(*name) == now.get(*name) || !now.contains_key(*name) {
                wrong.push(format!("{before:?}, {line}: {name} is still the same\n    {}", said(&veyra.1)));
            }
        }
        wrong
    });
}

/// What a command prints about it.
#[test]
fn fetch_says_what_it_did() {
    require_git!();
    let env = fetch_env();
    let out = env.ok(&["fetch", "--prune"]);
    for part in ["From origin", "deleted", "origin/gone", "forced", "origin/rewritten", "origin/new", "v2"] {
        assert!(out.contains(part), "{part} in\n{out}");
    }
    assert!(!out.contains("origin/x"), "it didn't change:\n{out}");
    assert!(env.ok(&["fetch"]).contains("already up to date"));
    // What no ref here follows is only in `FETCH_HEAD`.
    assert!(env.ok(&["fetch", "../o.git", "side"]).contains("branch 'side' of ../o"));
    // A branch that wasn't updated is named, with what to do.
    let refused = |line: &str| {
        let out = run_line(&env, true, line);
        assert!(!out.status.success(), "{line}");
        String::from_utf8(out.stderr).unwrap()
    };
    let said = refused("fetch origin rewritten:rewritten");
    assert!(said.contains("rewritten") && said.contains("+rewritten:rewritten"), "{said}");
    let said = refused("fetch origin tag moved");
    assert!(said.contains("moved") && said.contains("+refs/tags/moved:refs/tags/moved"), "{said}");
    let said = refused("fetch origin main:main");
    assert!(said.contains("main") && said.contains("checked out"), "{said}");
    let said = refused("fetch origin zzz");
    assert!(said.contains("zzz") && said.contains("origin"), "{said}");
    env.steps(&["-C ../o.git branch -D x", "-C ../o.git branch x/y main"]);
    let said = refused("fetch");
    assert!(said.contains("origin/x/y") && said.contains("--prune"), "{said}");
}

/// A fetch can delete branches and tags of one's own, or take commits from them. In agent mode, that needs `--yes`.
#[test]
fn fetch_asks_agents_before_it_discards() {
    require_git!();
    let template = fetch_env();
    let agent = |env: &Env, line: &str| {
        let mut cmd = env.veyra(&line.split(' ').collect::<Vec<_>>());
        cmd.env("VEYRA_AGENT", "1").output().unwrap()
    };
    // What only follows the remote is no loss.
    let env = template.copy_all();
    assert!(agent(&env, "fetch -p").status.success());

    let cases: &[(&[&str], &str, &str)] = &[
        (&[], "fetch origin +rewritten:rewritten side:new2", "rewritten"),
        (&["checkout -q --detach"], "fetch -p origin +refs/heads/*:refs/heads/*", "other"),
        (&["config fetch.pruneTags true", "tag -d moved"], "fetch -p", "light"),
    ];
    in_parallel(cases, |(before, line, name)| {
        let start = template.copy_all();
        start.go(before);
        let was = refs(&start.repo.join(".git"));
        let env = start.copy_all();
        let mut wrong = Vec::new();
        let out = agent(&env, line);
        if out.status.success() || !said(&out).contains(name) || refs(&env.repo.join(".git")) != was {
            wrong.push(format!("{line}: isn't refused: {}", said(&out)));
        }
        let out = agent(&env, &format!("{line} --yes"));
        if !out.status.success() || refs(&env.repo.join(".git")) == was {
            wrong.push(format!("{line} --yes: {}", said(&out)));
        }
        env.ok(&["undo"]);
        if refs(&env.repo.join(".git")) != was {
            wrong.push(format!("{line}: undo doesn't bring everything back"));
        }
        wrong
    });
}

/// Objects can be left over from a fetch that was interrupted: a commit without its files doesn't count as fetched.
#[test]
fn fetch_completes_what_an_interrupted_one_left() {
    require_git!();
    let env = fetch_env();
    let remote = env.repo.join("../o.git");
    // Only the commit itself is here.
    let commit = git_in(&env, &remote, &["rev-parse", "main"]).trim().to_owned();
    let content = git_in(&env, &remote, &["cat-file", "commit", &commit]);
    run_with_stdin(&env, false, &["hash-object", "-w", "-t", "commit", "--stdin"], &content).success();
    env.ok(&["fetch"]);
    assert_eq!(env.git(&["rev-parse", "origin/main"]).trim(), commit);
    env.git(&["fsck", "--strict"]);
    env.git(&["checkout", "-q", "origin/main"]);
    assert_eq!(env.read("a").as_deref(), Some("three\n"));
}

/// In a partial clone, the same branches are fetched, and what the filter leaves out isn't.
#[test]
fn a_partial_clone_fetches_the_same() {
    require_git!();
    let template = fetch_env();
    template.steps(&["-C ../o.git config uploadpack.allowFilter true"]);
    template.steps(&["-C ../o.git config uploadpack.allowAnySHA1InWant true"]);
    template.steps(&[
        "config core.repositoryFormatVersion 1",
        "config extensions.partialClone origin",
        "config remote.origin.promisor true",
        "config remote.origin.partialCloneFilter blob:none",
    ]);
    let cases: &[(&[&str], &str)] = &[
        (&[], "fetch"),
        (&[], "fetch -p"),
        (&[], "fetch origin side"),
        (&[], "fetch origin side:new2 tag v2"),
        (&["fetch -q", "-C ../o.git tag -a -m later later main"], "fetch"),
        (&["config remote.origin.fetch +refs/heads/side:refs/remotes/origin/side"], "fetch"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
    let env = template.copy_all();
    env.ok(&["fetch"]);
    let blob = git_in(&env, &env.repo.join("../o.git"), &["rev-parse", "main:a"]).trim().to_owned();
    let missing = env.git(&["rev-list", "--objects", "--all", "--missing=print"]);
    assert!(missing.contains(&format!("?{blob}")), "the filter was not used:\n{missing}");
    assert_eq!(env.ok(&["show", "origin/main:a"]), "three\n");
}

/// `clone`, and a `pull` that only moves forward.
#[test]
fn clone_and_pull_leave_what_git_leaves() {
    require_git!();
    assert_fetches(&[
        (&[], "clone -q ../o.git ../c"),
        (&[], "clone ../o.git ../c"),
        (&["-C ../o.git symbolic-ref HEAD refs/heads/side"], "clone ../o.git ../c"),
        (&["-C ../o.git branch -f new side", "-C ../o.git symbolic-ref HEAD refs/heads/side"], "clone ../o.git ../c"),
        (&[], "pull"),
        (&[], "pull -q"),
        (&[], "pull --ff-only"),
        (&["switch -q side"], "pull"),
    ]);
}
