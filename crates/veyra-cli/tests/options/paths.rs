//! Committing, stashing and adding chosen paths.

use super::*;

/// `a`, `b`, `k`, `d/x` and `d/y` are tracked, and `side` has one more. In `main`, some of them are edited, but not staged.
fn paths_env() -> Env {
    let env = Env::new();
    env.steps(&["config gc.auto 0", "config maintenance.auto false"]);
    env.steps(&[
        "a=base",
        "b=base",
        "k=base",
        "d/x=base",
        "d/y=base",
        ".gitignore=ignored",
        "add .",
        "commit -qm base",
    ]);
    env.steps(&[
        "switch -qc side",
        "s=side",
        "add s",
        "commit -qm side",
        "switch -q main",
        "a=main",
        "commit -qam main",
    ]);
    env.steps(&["a=edited", "b=edited", "d/x=edited", "untracked=new", "d/untracked=new", "ignored=ignored"]);
    without_examples(env)
}

/// `commit <paths>` commits what the files hold now, and nothing else that is staged.
#[test]
fn commit_with_paths_is_what_git_commits() {
    require_git!();
    let template = paths_env();
    const B_STAGED: &[&str] = &["add b"];
    const STAGED_AND_EDITED: &[&str] = &["add a b", "a=again"];
    const NEW: &[&str] = &["n=new", "add n b"];
    const INTENDED: &[&str] = &["add -N untracked", "add b"];
    const DELETED: &[&str] = &["!k", "add b"];
    const MOVED: &[&str] = &["mv k k2", "add b"];
    let cases: &[(&[&str], &str)] = &[
        (&[], "commit -m x a"),
        (B_STAGED, "commit -m x a"),
        (B_STAGED, "commit -m x -- a"),
        (B_STAGED, "commit --only -m x a"),
        (B_STAGED, "commit -q -o -m x a"),
        (B_STAGED, "commit -m x b"),
        (B_STAGED, "commit -m x a b"),
        (B_STAGED, "commit -m x d"),
        (B_STAGED, "commit -m x d/"),
        (B_STAGED, "commit -m x ."),
        (B_STAGED, "commit -m x :!a"),
        (B_STAGED, "commit -m x a :!d"),
        (B_STAGED, "commit -m x *"),
        (B_STAGED, "commit -m x -- d/* k"),
        (B_STAGED, "@d commit -m x x"),
        (B_STAGED, "@d commit -m x ../a"),
        (B_STAGED, "@d commit -m x ."),
        (B_STAGED, "commit --amend -m y a"),
        (B_STAGED, "commit --amend --no-edit a"),
        (B_STAGED, "commit --amend --only -m y"),
        (B_STAGED, "commit --amend --only --no-edit d"),
        (B_STAGED, "commit --amend -o --no-edit"),
        (STAGED_AND_EDITED, "commit -m x a"),
        (STAGED_AND_EDITED, "commit -m x d"),
        (NEW, "commit -m x n"),
        (NEW, "commit -m x a"),
        (NEW, "commit -m x ."),
        (&["n=new", "add n", "!n"], "commit -m x a"),
        (&["n=new", "add n", "!n"], "commit -m x n"),
        (&["n=new", "add n", "!n"], "commit -m x n a"),
        (&["n=new", "add n", "n=edited"], "commit -m x n"),
        (INTENDED, "commit -m x untracked"),
        (INTENDED, "commit -m x a"),
        (INTENDED, "commit -m x ."),
        (DELETED, "commit -m x k"),
        (DELETED, "commit -m x a"),
        (&["rm -q k", "add b"], "commit -m x k"),
        (&["rm -q k", "add b"], "commit -m x a"),
        (&["rm -q --cached k", "add b"], "commit -m x k"),
        (MOVED, "commit -m x k2"),
        (MOVED, "commit -m x k"),
        (MOVED, "commit -m x k k2"),
        (&["update-index --chmod=+x a k"], "commit -m x a"),
        (&["update-index --chmod=+x a k"], "commit -m x k"),
        (&["update-index --assume-unchanged a"], "commit -m x a"),
        (&["update-index --skip-worktree a"], "commit -m x a"),
        (&["update-index --skip-worktree k"], "commit -m x a"),
        // With `-i`, together with what is staged.
        (B_STAGED, "commit -i -m x a"),
        (B_STAGED, "commit --include -m x d"),
        (STAGED_AND_EDITED, "commit -i -m x a"),
        (STAGED_AND_EDITED, "commit -i -m x d"),
        (NEW, "commit -i -m x k"),
        (INTENDED, "commit -i -m x untracked"),
        (DELETED, "commit -i -m x k"),
        (B_STAGED, "commit -i --amend -m y a"),
        // These don't work, and change nothing.
        (B_STAGED, "commit -m x nothing"),
        (B_STAGED, "commit -m x a nothing"),
        (B_STAGED, "commit -m x untracked"),
        (B_STAGED, "commit -m x a untracked"),
        (B_STAGED, "commit -m x ignored"),
        (B_STAGED, "commit -m x k"),
        (B_STAGED, "commit -m x a ../nothing"),
        (B_STAGED, "commit -m x \"\""),
        (B_STAGED, "commit -a -m x a"),
        (B_STAGED, "commit -i -o -m x a"),
        (B_STAGED, "commit --only -m x"),
        (B_STAGED, "commit -i -m x"),
        (B_STAGED, "commit -i -m x nothing"),
        (B_STAGED, "commit -i -m x a untracked"),
        (B_STAGED, "@d commit -m x a"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // Before the first commit.
    let env = Env::new();
    env.steps(&["config gc.auto 0", "a=a", "b=b", "add a b", "a=edited"]);
    let env = without_examples(env);
    in_parallel(&["commit -m x a", "commit -m x -i a", "commit -m x nothing"], |line| wrong(&env, &[], line));
}

/// A merge or cherry-pick is concluded with everything that belongs to it, so `commit <paths>` refuses. `-i` is fine.
#[test]
fn commit_with_paths_while_something_is_in_progress() {
    require_git!();
    let template = without_examples(progress_env());
    let mut cases: Vec<(Vec<&str>, &str)> = Vec::new();
    for (_, steps) in UNFINISHED {
        let steps = [*steps, &["k=edited"]].concat();
        cases.extend(["commit -m x k", "commit -i -m x k"].map(|line| (steps.clone(), line)));
    }
    // With files in conflict, here and elsewhere.
    for line in ["commit -m x k", "commit -m x a", "commit -i -m x k", "commit -i -m x a"] {
        for merge in
            ["g merge other", "g merge --squash other", "g cherry-pick other", "g revert HEAD~1", "g rebase other"]
        {
            cases.push((vec![merge, "k=edited"], line));
        }
    }
    in_parallel(&cases, |(before, line)| wrong(&template, before, line));

    // What is over is said.
    let env = template.copy_all();
    env.go(&["g revert -n HEAD~1", "k=edited"]);
    let out = run_line(&env, true, "commit -m x k");
    assert!(out.status.success() && said(&out).contains("revert is over"), "{}", said(&out));
    let env = template.copy_all();
    env.go(&["g merge other", "fix", "k=edited"]);
    let out = run_line(&env, true, "commit -m x k");
    assert!(!out.status.success() && said(&out).contains("during a merge"), "{}", said(&out));
}

/// Hooks and checks look at what is committed. What a hook changes there is committed, as in Git.
#[test]
fn hooks_see_only_what_is_committed() {
    require_git!();
    let template = paths_env();
    template.steps(&["add b"]);
    let hooks = [
        ("pre-commit", "git diff --cached --name-only > .git/hook-says"),
        ("pre-commit", "echo hook > h; git add h"),
        ("pre-commit", "echo formatted > a; git add a"),
        ("pre-commit", "echo formatted > a"),
        ("pre-commit", "exit 1"),
        ("commit-msg", "exit 1"),
        ("post-commit", "git diff --cached --name-only > .git/hook-says"),
    ];
    let mut cases = Vec::new();
    for hook in hooks {
        cases.extend(["commit -m x a", "commit -i -m x a", "commit --amend -m x a"].map(|line| (hook, line)));
    }
    in_parallel(&cases, |((name, body), line)| {
        let start = template.copy_all();
        install_hook(&start, name, body);
        let before = format!("{name}: {body}, ");
        let (env, mut found) = differs_from_git(&start, &before, line);
        // (`undo` leaves files alone that a hook wrote.)
        if !body.contains("> h") && !body.contains("> a") {
            found.extend(wrong_after_undo(&start, &env, &before, line));
        }
        let said = [true, false].map(|veyra| {
            let env = start.copy_all();
            run_line(&env, veyra, line);
            let left = std::fs::read_dir(env.repo.join(".git")).unwrap().map(|e| e.unwrap().file_name());
            let left: Vec<_> = left.filter(|file| file.to_string_lossy().contains("lock")).collect();
            format!("{:?} {left:?}", env.read(".git/hook-says"))
        });
        found.extend(different(format!("{before}{line}"), &said[0], &said[1]));
        found
    });

    // A secret that isn't committed is in nobody's way, and one that is committed is found, though it isn't staged.
    let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    let env = template.copy_all();
    env.write("b", &token);
    env.steps(&["add b"]);
    env.ok(&["commit", "-m", "x", "a"]);
    env.write("d/x", &token);
    let before = env.left_behind();
    let out = run_line(&env, true, "commit -m x d/x");
    assert!(!out.status.success() && said(&out).contains("d/x"), "{}", said(&out));
    assert_eq!(env.left_behind(), before);
    env.ok(&["commit", "-m", "x", "--allow-secrets", "d/x"]);
}

/// `--dry-run` lists what would be committed, and changes nothing.
#[test]
fn commit_dry_run_with_paths() {
    require_git!();
    let env = paths_env();
    env.steps(&["add b", "n=new", "add n"]);
    let before = env.left_behind();
    let out = run_line(&env, true, "commit --dry-run a");
    assert!(out.status.success(), "{}", said(&out));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let [_, committed] = text.split("Changes to be committed").collect::<Vec<_>>()[..] else { panic!("{text}") };
    let (committed, rest) = committed.split_once("Changes not staged").unwrap();
    let files = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|line| line.strip_prefix('\t'))
            .map(|line| line.rsplit(' ').next().unwrap().to_owned())
            .collect()
    };
    assert_eq!(files(committed), ["a"]);
    assert_eq!(files(rest), ["b", "d/x", "d/untracked", "n", "untracked"]);
    for (line, succeeds) in [
        ("commit --dry-run -i a", true),
        ("commit --dry-run k", false),
        ("commit --dry-run nothing", false),
        ("commit --dry-run --amend a", true),
    ] {
        assert_eq!(run_line(&env, true, line).status.success(), succeeds, "{line}");
    }
    assert_eq!(env.left_behind(), before);
    let left = std::fs::read_dir(env.repo.join(".git")).unwrap().map(|e| e.unwrap().file_name());
    assert_eq!(left.filter(|file| file.to_string_lossy().contains("lock")).count(), 0);
}

/// `add -N` only says that a file is going to be added.
#[test]
fn intent_to_add_is_what_it_is_in_git() {
    require_git!();
    let template = paths_env();
    const INTENDED: &[&str] = &["add -N untracked"];
    const ALONE: &[&str] = &["g checkout -q -- .", "add -N untracked"];
    let cases: &[(&[&str], &str)] = &[
        (&[], "add -N untracked"),
        (&[], "add --intent-to-add untracked"),
        (&[], "add -N -- untracked a"),
        (&[], "add -N ."),
        (&["!k"], "add -N ."),
        (&[], "add -N d"),
        (&[], "@d add -N untracked ../untracked"),
        (&[], "add -N a"),
        (&[], "add -N -A"),
        (&[], "add -N -u"),
        (&[], "add -N :!d"),
        (&[], "add -N -f ignored"),
        (&[], "add -N ignored"),
        (&[], "add -N nothing"),
        (&[], "add -N untracked nothing"),
        (INTENDED, "add -N untracked"),
        (INTENDED, "add untracked"),
        (INTENDED, "add -A"),
        (INTENDED, "add -u"),
        // What becomes of it.
        (INTENDED, "commit -m x"),
        (&["add -N untracked", "add a"], "commit -m x"),
        (INTENDED, "commit -a -m x"),
        (INTENDED, "reset -q"),
        (INTENDED, "reset -q -- untracked"),
        (INTENDED, "restore --staged untracked"),
        (INTENDED, "rm -q --cached untracked"),
        (INTENDED, "rm -q -f untracked"),
        (INTENDED, "mv untracked moved"),
        (INTENDED, "clean -q -f"),
        (ALONE, "switch -q side"),
        (ALONE, "switch -q -c new"),
        (ALONE, "rebase -q side"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // Git can't stash, merge or cherry-pick as long as there is such a file. Veyra can, and leaves the file as it is.
    let cases: &[(&[&str], &str)] = &[
        (INTENDED, "stash push -q"),
        (INTENDED, "stash push -q a"),
        (ALONE, "merge -q side"),
        (ALONE, "cherry-pick side"),
    ];
    in_parallel(cases, |(before, line)| {
        let env = template.copy_all();
        env.go(before);
        let out = run_line(&env, true, line);
        let status = env.git(&["status", "--short", "--", "a", "untracked"]);
        let is_right =
            out.status.success() && status == " A untracked\n" && env.read("untracked").as_deref() == Some("new\n");
        (!is_right).then(|| format!("{line}: {status}{}", said(&out))).into_iter().collect()
    });

    let env = template.copy_all();
    env.steps(&["add -N untracked"]);
    let lines = [
        "status --short",
        "status --porcelain",
        "diff",
        "diff --stat",
        "diff --name-only",
        "diff --name-status",
        "diff HEAD",
        "diff --name-status side",
        "diff -- untracked",
        "diff --staged",
    ];
    in_parallel(&lines, |line| prints_something_else(&env, line));
    // If the file is gone, Git takes it for an empty one that was deleted.
    env.steps(&["!untracked"]);
    let lines = ["status --short", "diff", "diff --stat", "diff --name-status", "diff HEAD", "diff --staged"];
    in_parallel(&lines, |line| prints_something_else(&env, line));
}

/// `stash push <paths>` puts away what changed in these files, and leaves everything else where it is.
#[test]
fn stash_with_paths_puts_only_those_away() {
    require_git!();
    let template = paths_env();
    const STAGED: &[&str] = &["add b", "n=new", "add n"];
    const BOTH: &[&str] = &["add a", "a=again", "add b"];
    let cases: &[(&[&str], &str)] = &[
        (STAGED, "stash push a"),
        (STAGED, "stash push -- a"),
        (STAGED, "stash -- a"),
        (STAGED, "stash -m mine -- a"),
        (STAGED, "stash push -m mine a"),
        (STAGED, "stash push -q a b"),
        (STAGED, "stash push b"),
        (STAGED, "stash push n"),
        (STAGED, "stash push d"),
        (STAGED, "stash push ."),
        (STAGED, "stash push :!a"),
        (STAGED, "stash push d/*"),
        (STAGED, "@d stash push x"),
        (STAGED, "@d stash push ../a"),
        (STAGED, "stash push -k a"),
        (STAGED, "stash push -k b"),
        (STAGED, "stash push --keep-index n"),
        (STAGED, "stash -k -- a b"),
        (STAGED, "stash push -u untracked"),
        (STAGED, "stash push -u a"),
        (STAGED, "stash push -u ."),
        (STAGED, "stash push -u d"),
        (STAGED, "stash push -u -k d b"),
        (BOTH, "stash push a"),
        (BOTH, "stash push -k a"),
        (BOTH, "stash push d"),
        (&["!k", "add b"], "stash push k"),
        (&["rm -q k", "add b"], "stash push k"),
        (&["mv k k2"], "stash push k2"),
        (&["mv k k2"], "stash push k k2"),
        (&["update-index --skip-worktree a"], "stash push a"),
        // Nothing there has changed.
        (STAGED, "stash push k"),
        (STAGED, "stash push -u ignored"),
        // Nothing there is known.
        (STAGED, "stash push nothing"),
        (STAGED, "stash push a nothing"),
        (STAGED, "stash push untracked"),
        (STAGED, "stash push ../nothing"),
        (STAGED, "stash push \"\""),
        // A word that isn't one of its commands can be a mistake.
        (STAGED, "stash a"),
        // And back again.
        (&["add b", "v stash push a"], "stash pop -q"),
        (&["add b", "v stash push a b"], "stash pop -q --index"),
        (&["add b", "v stash push -u untracked d"], "stash pop -q"),
        (&["add b", "v stash push -k b"], "stash apply -q"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // Git saves an entry here, and then fails, with some of the changes still there.
    for (before, line, named) in
        [(&[][..], "stash push -u ignored a", "ignored"), (&["n=new", "add n", "!n"], "stash push n", "")]
    {
        let env = template.copy_all();
        env.steps(before);
        let was = env.left_behind();
        let out = run_line(&env, true, line);
        match named {
            "" => assert!(
                out.status.success() && !env.git(&["status", "--short"]).contains(" n"),
                "{line}: {}",
                said(&out)
            ),
            _ => assert!(!out.status.success() && said(&out).contains(named), "{line}: {}", said(&out)),
        }
        let stashes = env.git(&["stash", "list"]).lines().count();
        assert_eq!(
            (stashes, env.left_behind() == was),
            if named.is_empty() { (1, false) } else { (0, true) },
            "{line}"
        );
    }
}

/// A merge goes on after `stash push <paths>`, even without some of its changes. Those are named, because the next commit would
/// count them as merged.
#[test]
fn stash_with_paths_during_a_merge() {
    require_git!();
    let template = without_examples(progress_env());
    let mut cases: Vec<(Vec<&str>, &str)> = Vec::new();
    for (_, steps) in UNFINISHED {
        cases.push(([*steps, &["k=edited"]].concat(), "stash push -q k"));
        cases.push(([*steps, &["k=edited"]].concat(), "stash push -q ."));
    }
    cases.push((vec!["g merge other", "k=edited"], "stash push -q k"));
    in_parallel(&cases, |(before, line)| wrong(&template, before, line));

    let env = template.copy_all();
    env.go(&["g merge --no-ff --no-commit side~2", "k=edited"]);
    let out = run_line(&env, true, "stash push k");
    assert!(out.status.success() && !said(&out).contains("merge"), "{}", said(&out));
    let out = run_line(&env, true, "stash push s");
    let words = said(&out);
    assert!(
        out.status.success() && words.contains("merge") && words.contains("stash pop") && words.contains("s"),
        "{words}"
    );
}
