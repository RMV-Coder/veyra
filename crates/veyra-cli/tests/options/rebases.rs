//! `rebase` from the fork point, `--autostash` and `--quit`, and `pull`, which merges or rebases.

use super::*;

/// `main` (checked out) has three commits more than `base`, `side` has two in `b`, and `conf` changed `a`, too.
fn rebase_env() -> Env {
    let env = Env::new();
    env.steps(&["a=base", "b=base", "k=base", "add .", "commit -qm base", "branch base"]);
    env.steps(&["switch -qc side", "b=1", "commit -qam one", "b=2", "commit -qam two"]);
    env.steps(&["switch -qc conf base", "a=conf", "commit -qam conf"]);
    env.steps(&[
        "switch -q main",
        "a=main",
        "commit -qam main",
        "n=n",
        "add n",
        "commit -qm n",
        "k=k",
        "commit -qam k",
    ]);
    without_examples(env)
}

/// `topic` (checked out) began at `up`, its upstream, which has dropped `old` since, and got `new`. `mine` is its only commit
/// of its own.
fn forced_env() -> Env {
    let env = Env::new();
    env.steps(&["a=base", "b=base", "k=base", "add .", "commit -qm base", "branch base"]);
    env.steps(&["switch -qc up", "a=old", "commit -qam old", "switch -qc topic", "b=mine", "commit -qam mine"]);
    env.steps(&["switch -q up", "reset -q --hard HEAD~1", "k=new", "commit -qam new", "switch -q topic"]);
    env.steps(&["branch -q -u up"]);
    without_examples(env)
}

/// The same with a remote: `../o.git` was force-pushed, but that isn't fetched yet.
fn forced_remote_env() -> Env {
    let env = Env::new();
    env.steps(&["init -q --bare ../o.git"]);
    env.steps(&["remote add origin ../o.git", "a=base", "b=base", "k=base", "add .", "commit -qm base"]);
    env.steps(&["a=old", "commit -qam old", "push -q -u origin main", "b=mine", "commit -qam mine"]);
    env.steps(&["switch -qc new HEAD~2", "k=new", "commit -qam new", "push -q -f ../o.git new:main"]);
    env.steps(&["switch -q main", "branch -qD new"]);
    without_examples(env)
}

/// Without an upstream on the command line, a rebase leaves out what the upstream has dropped.
#[test]
fn rebase_leaves_out_what_the_upstream_dropped() {
    require_git!();
    let template = forced_env();
    const EXPIRED: &str = "reflog expire --expire=now --all";
    let cases: &[(&[&str], &str)] = &[
        (&[], "rebase"),
        (&[], "rebase up"),
        (&[], "rebase --fork-point up"),
        (&[], "rebase --no-fork-point"),
        (&[], "rebase --fork-point --no-fork-point"),
        (&[], "rebase --no-fork-point --fork-point"),
        (&[], "rebase --fork-point refs/heads/up"),
        (&[], "rebase @{u}"),
        (&[], "rebase -i"),
        (&[], "rebase --onto base"),
        (&[], "rebase --onto base up"),
        (&["config rebase.forkPoint false"], "rebase"),
        (&["config rebase.forkPoint false"], "rebase --fork-point"),
        (&["config rebase.forkPoint true"], "rebase up"),
        // The reflog doesn't say everything.
        (&["reflog delete up@{0}"], "rebase"),
        (&[EXPIRED], "rebase"),
        (&[EXPIRED, "branch -f up topic~1", "branch -f up base"], "rebase"),
        (&["tag new up", "branch -f up topic~1", EXPIRED, "branch -f up new"], "rebase"),
        // Other upstreams.
        (&["branch -f up base"], "rebase"),
        (&["branch -f up topic"], "rebase"),
        (&["branch -f up topic~1"], "rebase"),
        (&["reset -q --hard HEAD~1"], "rebase"),
        (&["merge -q --no-edit up"], "rebase"),
        (&["rebase -q --no-fork-point"], "rebase"),
        (&["checkout -q --detach"], "rebase"),
        (&["branch --unset-upstream"], "rebase"),
        (&["branch -D up"], "rebase"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // It says what is missing afterwards, and how to keep it.
    let env = template.copy_all();
    let out = said(&run_line(&env, true, "rebase"));
    assert!(out.contains(" old") && out.contains("--no-fork-point") && !out.contains(" mine"), "{out}");
    env.ok(&["undo"]);
    let out = said(&run_line(&env, true, "rebase --no-fork-point"));
    assert!(!out.contains("fork-point"), "{out}");
    env.ok(&["undo"]);
    // Also with `-q`, but only that.
    let out = run_line(&env, true, "rebase -q");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let out = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.contains("warning:") && out.contains(" old") && !out.contains("hint:"), "{out}");
    env.ok(&["undo"]);
    // The todo list has it as a comment, so that it can be taken in.
    let out = said(&run_line(&env, true, "rebase -i"));
    assert!(out.contains(" old") && out.contains("--no-fork-point"), "{out}");
    env.ok(&["undo"]);
    let takes_it = awk_editor(&env, "takes-it", r#"/ old$/ { sub(/^# /, ""); print > "kept.tmp" } { print }"#);
    let mut rebase = env.veyra(&["rebase", "-i"]);
    let out = said(&rebase.env("GIT_SEQUENCE_EDITOR", takes_it).output().unwrap());
    assert!(env.read("kept.tmp").unwrap().starts_with("pick "), "{out}");
    assert!(!out.contains("--no-fork-point"), "{out}");
    assert_eq!(env.git(&["log", "--format=%s"]), "old\nmine\nnew\nbase\n", "{out}");

    // With a remote.
    let template = forced_remote_env();
    let cases: &[(&[&str], &str)] = &[
        (&[], "pull --rebase"),
        (&[], "pull --rebase origin main"),
        (&[], "pull --rebase origin"),
        (&[], "pull --rebase ../o.git main"),
        (&["config rebase.forkPoint false"], "pull --rebase"),
        (&[EXPIRED], "pull --rebase"),
        (&[EXPIRED, "config core.logAllRefUpdates false"], "pull --rebase origin main"),
        (&["fetch -q"], "pull --rebase"),
        (&["fetch -q"], "rebase"),
        (&["fetch -q"], "rebase origin/main"),
        (&["reset -q --hard HEAD~1"], "pull --rebase"),
        (&["reset -q --hard HEAD~1"], "pull --ff-only"),
        (&[], "pull --no-rebase"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
    let [veyra, git] = ["v sync", "g pull -q --rebase"].map(|step| {
        let env = template.copy_all();
        env.go(&[step]);
        env.git(&["log", "--format=%s"])
    });
    assert_eq!(veyra, git);
    assert_eq!(veyra, "mine\nnew\nbase\n");
    let env = template.copy_all();
    let out = run_line(&env, true, "pull --rebase -q");
    assert!(String::from_utf8_lossy(&out.stderr).contains(" old"), "{}", said(&out));
    // Whoever has switched the fork point off keeps everything, as in 1.3. (`sync` has no option that could say so.)
    for before in [&["config rebase.forkPoint false"][..], &["fetch -q", "config rebase.forkPoint false"]] {
        let env = template.copy_all();
        env.go(before);
        env.go(&["v sync"]);
        assert_eq!(env.git(&["log", "--format=%s"]), "mine\nold\nnew\nbase\n", "{before:?}");
    }
}

/// Commits often have the same second, after a rebase for example, and a clock can be wrong. What is replayed doesn't depend on
/// that.
#[test]
fn rebase_goes_by_the_history_and_not_by_the_time() {
    require_git!();
    for times in [[0, 0, 0, 0, 0, 0], [5, 4, 6, 7, 8, 9], [9, 1, 2, 3, 4, 5]] {
        let env = Env::new();
        let mut times = times.into_iter();
        let mut commit = |steps: &[&str], file: &str, message: &str| {
            env.steps(steps);
            env.steps(&[file, "add ."]);
            let time = format!("{} +0000", 1_700_000_000 + times.next().unwrap());
            let out = git_cmd(&env, &["commit", "-qm", message]).env("GIT_COMMITTER_DATE", time).output().unwrap();
            assert!(out.status.success(), "{}", said(&out));
        };
        commit(&["a=base"], "b=base", "base");
        commit(&["switch -qc side"], "b=1", "one");
        commit(&[], "b=2", "two");
        commit(&["switch -q main"], "a=main", "main");
        commit(&[], "n=n", "n");
        commit(&[], "k=k", "k");
        let env = without_examples(env);
        let cases: &[(&[&str], &str)] = &[
            (&[], "rebase side"),
            (&["merge -q --no-edit side"], "rebase side"),
            (&["switch -q side"], "rebase main"),
        ];
        in_parallel(cases, |(before, line)| wrong(&env, before, line));
    }
}

/// Which commits are replayed, in which order, and when there is nothing to do.
#[test]
fn rebase_replays_what_git_replays() {
    require_git!();
    let template = rebase_env();
    let cases: &[(&[&str], &str)] = &[
        (&[], "rebase side"),
        (&[], "rebase base"),
        (&[], "rebase HEAD"),
        (&[], "rebase --onto base side"),
        (&[], "rebase --onto side HEAD~1"),
        (&[], "rebase --onto side HEAD"),
        // Commits are dropped.
        (&[], "rebase --onto HEAD~1 HEAD"),
        (&[], "rebase --onto HEAD~3 HEAD~2"),
        (&[], "rebase --onto HEAD~2 HEAD~1"),
        // What can stay as it is does.
        (&[], "rebase -i HEAD~2"),
        (&[], "rebase -i base"),
        (&["checkout -q --detach"], "rebase side"),
        // Merges are left out, and the rest is replayed one branch after the other.
        (&["merge -q --no-edit side"], "rebase base"),
        (&["merge -q --no-edit side"], "rebase side"),
        (&["merge -q --no-edit side", "z=z", "add z", "commit -qm z"], "rebase conf~1"),
        (
            &[
                "switch -qc left base",
                "x=1",
                "add x",
                "commit -qm x1",
                "switch -qc right base",
                "y=1",
                "add y",
                "commit -qm y1",
                "switch -q left",
                "x=2",
                "commit -qam x2",
                "switch -q right",
                "y=2",
                "commit -qam y2",
                "merge -q --no-edit left",
            ],
            "rebase side",
        ),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
}

/// `--autostash` puts changes away for the time of the rebase.
#[test]
fn rebase_autostash_as_in_git() {
    require_git!();
    let template = rebase_env();
    const K: &str = "b=edited";
    let cases: &[(&[&str], &str)] = &[
        (&["n=edited"], "rebase --autostash side"),
        (&["n=edited"], "rebase -q --autostash side"),
        (&["n=edited"], "rebase side"),
        (&["n=edited"], "-c rebase.autoStash=true rebase side"),
        (&["n=edited"], "-c rebase.autoStash=true rebase --no-autostash side"),
        (&["n=edited"], "-c merge.autoStash=true rebase side"),
        (&["n=edited"], "rebase --autostash nothing"),
        (&["n=edited"], "rebase --autostash base"),
        (&["n=edited", "add n", "z=new", "add z"], "rebase --autostash side"),
        (&["rm -q n"], "rebase --autostash side"),
        (&["z=untracked"], "rebase --autostash side"),
        (&["checkout -q --detach", "n=edited"], "rebase --autostash side"),
        (&["merge -q --squash conf~1"], "rebase --autostash side"),
        // The changes don't fit there.
        (&[K], "rebase --autostash side"),
        // It stops.
        (&["n=edited"], "rebase --autostash conf"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    let mut both = Vec::new();
    for line in ["rebase --continue", "rebase --skip", "rebase --abort", "rebase --quit", "reset -q --hard"] {
        for tool in ["v", "g"] {
            both.push((vec!["k=edited".to_owned(), format!("{tool} rebase --autostash conf"), "fix".into()], line));
        }
    }
    in_parallel(&both, |(before, line)| {
        let before: Vec<&str> = before.iter().map(String::as_str).collect();
        wrong(&template, &before, line)
    });

    // If it can't begin, everything is as before.
    let refused: &[(&[&str], &str)] = &[
        (&["switch -q side", "n=untracked", "k=edited"], "rebase --autostash main"),
        (&["g merge conf", "fix"], "rebase --autostash side"),
        (&["g cherry-pick conf", "fix"], "rebase --autostash side"),
        (&["g revert -n HEAD"], "rebase --autostash side"),
        (&["g rebase conf", "fix"], "rebase --autostash side"),
    ];
    in_parallel(refused, |(before, line)| {
        let env = template.copy_all();
        env.go(before);
        let was = without_notes(&env.left_behind());
        let out = run_line(&env, true, line);
        let mut wrong: Vec<_> = different(
            format!("{before:?}, {line}: now, and before\n{}", said(&out)),
            &without_notes(&env.left_behind()),
            &was,
        )
        .into_iter()
        .collect();
        if out.status.success() {
            wrong.push(format!("{before:?}, {line}: succeeds\n    {}", said(&out)));
        }
        wrong
    });
    // What is staged can stay so if there is nothing to do. (Git puts it away and brings it back unstaged.)
    let env = template.copy_all();
    env.steps(&["n=edited", "add n"]);
    let was = env.left_behind();
    env.ok(&["rebase", "--autostash", "base"]);
    assert_eq!(env.left_behind(), was);
}

/// `rebase --quit` forgets the rebase and leaves everything else as it is.
#[test]
fn rebase_quit_leaves_head() {
    require_git!();
    let template = progress_env();
    let cases: Vec<&[&str]> = UNFINISHED.iter().map(|(_, steps)| *steps).chain([&[] as &[&str]]).collect();
    in_parallel(&cases, |steps| {
        let start = template.copy_all();
        start.go(steps);
        if steps.iter().any(|step| step.contains("rebase --apply")) {
            // Only Git can end that one.
            let was = start.left_behind();
            let out = run_line(&start, true, "rebase --quit");
            assert!(!out.status.success() && said(&out).contains("`git rebase --quit`"), "{}", said(&out));
            return different(format!("{steps:?}, rebase --quit"), &start.left_behind(), &was).into_iter().collect();
        }
        let mut found = wrong_from(&start, &format!("{steps:?}, "), "rebase --quit");
        let is_rebase =
            ["rebase-merge", "rebase-apply/rebasing"].iter().any(|f| start.repo.join(".git").join(f).exists());
        if is_rebase {
            start.go(&["v rebase --quit", "add -u"]);
            found.extend(wrong_from(&start, &format!("{steps:?}, rebase --quit, "), "commit --no-edit"));
        }
        found
    });
    let env = template.copy_all();
    env.go(&["v rebase other"]);
    let out = said(&run_line(&env, true, "rebase --quit"));
    assert!(out.contains("detached") && out.contains("work") && out.contains("veyra undo"), "{out}");
}

/// `main` (checked out) and `../o.git` both have a commit that the other one doesn't have. `behind` only lacks that one, `same`
/// lacks nothing, `ahead` has more, `clash` conflicts, and `free` has no upstream. Nothing is fetched yet.
fn pull_env() -> Env {
    let env = Env::new();
    env.steps(&["init -q --bare ../o.git"]);
    env.steps(&["remote add origin ../o.git", "a=base", "b=base", "k=base", "add .", "commit -qm base", "branch base"]);
    env.steps(&["switch -qc side", "b=side", "commit -qam side", "switch -qc third base", "c=c", "add c"]);
    env.steps(&["commit -qm third", "switch -q main", "a=one", "commit -qam one", "push -q origin main"]);
    env.steps(&["d=theirs", "add d", "commit -qm theirs", "push -q ../o.git main side third"]);
    env.steps(&["branch same", "switch -qc ahead", "e=more", "add e", "commit -qm more", "switch -q main"]);
    env.steps(&["reset -q --hard HEAD~1", "branch behind", "switch -qc clash", "d=clash", "add d", "commit -qm clash"]);
    env.steps(&["switch -q main", "e=mine", "add e", "commit -qm mine", "branch free base", "branch -qD side third"]);
    for branch in ["main", "behind", "same", "ahead", "clash"] {
        env.steps(&[&format!("branch -q -u origin/main {branch}")]);
    }
    without_examples(env)
}

/// `pull` merges, rebases, or only moves on, whichever Git does.
#[test]
fn pull_goes_the_way_git_goes() {
    require_git!();
    let template = pull_env();
    let on = |branch: &str| format!("switch -q {branch}");
    let mut cases: Vec<(Vec<String>, String)> = Vec::new();
    // Both sides have commits.
    for args in [
        "pull --rebase",
        "pull -r",
        "pull --no-rebase",
        "pull --rebase=false",
        "pull --rebase=true",
        "pull --ff-only",
        "pull --no-ff",
        "pull --ff",
        "pull --rebase --ff-only",
        "pull --rebase --no-rebase",
        "pull --no-rebase --rebase",
        "-c pull.rebase=true pull",
        "-c pull.rebase pull",
        "-c pull.rebase=false pull",
        "-c pull.rebase= pull",
        "-c pull.rebase=false -c branch.main.rebase=true pull",
        "-c pull.rebase=true -c branch.main.rebase=false pull",
        "-c pull.rebase=true pull --no-ff",
        "-c pull.ff=only pull",
        "-c pull.ff=only pull --rebase",
        "-c pull.ff=only pull --no-rebase",
        "-c pull.ff=only -c pull.rebase=true pull",
        "-c pull.ff=only -c pull.rebase=true pull --ff",
        "-c pull.ff=false pull",
        "-c pull.ff=true pull",
        "-c pull.ff= pull",
        "-c merge.ff=false pull",
        "-c merge.ff=only pull --no-rebase",
    ] {
        cases.push((vec![], args.into()));
    }
    // Only the remote has.
    for args in [
        "pull",
        "pull -q",
        "pull --rebase",
        "pull --no-ff",
        "pull --ff-only",
        "-c pull.rebase=true pull --no-ff",
        "-c pull.ff=false pull",
        "-c merge.ff=false pull",
        "-c merge.ff=false pull --rebase",
    ] {
        cases.push((vec![on("behind")], args.into()));
    }
    // A way to rebase that Veyra doesn't have only matters if there is something to rebase.
    for args in [
        "-c pull.rebase=merges pull",
        "-c pull.rebase=merges pull --ff-only",
        "-c pull.rebase=interactive pull",
        "-c branch.behind.rebase=merges pull",
        "-c pull.rebase=merges -c pull.ff=only pull",
        "pull --rebase=merges",
    ] {
        for branch in ["behind", "same"] {
            cases.push((vec![on(branch)], args.into()));
        }
    }
    cases.push((vec![on("ahead")], "-c pull.rebase=interactive pull".into()));
    cases.push((vec![on("ahead"), "merge -q --no-ff --no-edit free".into()], "pull --rebase=merges".into()));
    cases.push((vec![on("same"), "merge -q --no-ff --no-edit ahead".into()], "pull --rebase=merges".into()));
    cases.push((vec![on("behind"), "k=edited".into()], "pull --rebase=merges".into()));
    cases.push((vec![on("behind"), "k=edited".into()], "pull --rebase=merges --autostash".into()));
    cases.push((vec![], "-c pull.rebase=merges pull --ff-only".into()));
    cases.push((vec![], "-c pull.rebase=merges pull --no-rebase".into()));
    // Neither has, or only this side.
    for branch in ["same", "ahead"] {
        for args in ["pull", "pull --rebase", "pull --ff-only", "pull --no-ff"] {
            cases.push((vec![on(branch)], args.into()));
        }
    }
    // They conflict.
    for args in ["pull", "pull --rebase", "pull --no-rebase"] {
        cases.push((vec![on("clash")], args.into()));
    }
    // Uncommitted changes.
    for branch in ["main", "behind", "same", "clash"] {
        for args in ["pull --rebase", "pull --rebase --autostash", "pull --no-rebase --autostash"] {
            cases.push((vec![on(branch), "k=edited".into()], args.into()));
        }
    }
    for args in [
        "-c rebase.autoStash=true pull --rebase",
        "-c rebase.autoStash=true pull --rebase --no-autostash",
        "-c merge.autoStash=true pull --rebase",
        "-c merge.autoStash=true pull --no-rebase",
        "-c rebase.autoStash=true pull --no-rebase",
    ] {
        cases.push((vec!["k=edited".into()], args.into()));
    }
    cases.push((vec!["k=edited".into(), "add k".into()], "pull --rebase".into()));
    cases.push((vec!["u=untracked".into()], "pull --rebase".into()));
    cases.push((vec![on("behind"), "d=untracked".into()], "pull".into()));
    cases.push((vec![on("behind"), "a=edited".into()], "pull --autostash".into()));
    in_parallel(&cases, |(before, line)| {
        let before: Vec<&str> = before.iter().map(String::as_str).collect();
        wrong(&template, &before, line)
    });

    // Only this side has commits: Git lets ORIG_HEAD name the other side then. In Veyra it is HEAD, as with `pull --rebase`.
    let start = template.copy_all();
    start.go(&["switch -q ahead"]);
    in_parallel(&["pull --rebase=merges", "-c pull.rebase=merges pull"], |line| {
        let (veyra, git) = (start.copy_all(), start.copy_all());
        for (env, is_veyra) in [(&veyra, true), (&git, false)] {
            let out = run_line(env, is_veyra, line);
            assert!(out.status.success(), "{line}: {}", said(&out));
        }
        assert_eq!(veyra.git(&["rev-parse", "ORIG_HEAD"]), start.git(&["rev-parse", "HEAD"]), "{line}");
        let left = |env: &Env| without_notes(&env.left_behind());
        different((*line).to_owned(), &left(&veyra), &left(&git)).into_iter().collect()
    });
}

/// What to pull can be said, too.
#[test]
fn pull_takes_what_is_named() {
    require_git!();
    let template = pull_env();
    const NEW: &[&str] = &["checkout -q --orphan new", "rm -rfq ."];
    let cases: &[(&[&str], &str)] = &[
        (&["switch -q free"], "pull origin side"),
        (&["switch -q free"], "pull origin side third"),
        (&[], "pull --no-rebase origin side"),
        (&[], "pull --no-rebase origin side third"),
        (&[], "pull --rebase origin side"),
        (&[], "pull --rebase origin side third"),
        (&[], "pull --no-rebase origin side:new"),
        (&[], "pull --no-rebase ../o.git side"),
        (&[], "pull --no-rebase . free"),
        (&["config branch.free.remote .", "config branch.free.merge refs/heads/main", "switch -q free"], "pull"),
        (&["checkout -q --detach"], "pull --no-rebase origin side"),
        (&["checkout -q --detach"], "pull --rebase origin side"),
        (&[], "pull --no-rebase origin nothing"),
        (&[], "pull nowhere"),
        (&["push -q ../o.git HEAD~1:refs/tags/t"], "pull --no-rebase origin tag t"),
        (&["push -q ../o.git :side", "update-ref refs/remotes/origin/side main"], "pull --prune --no-rebase"),
        (NEW, "pull origin side"),
        (&["checkout -q --orphan new", "rm -rfq .", "u=u", "add u"], "pull origin side"),
        (&["checkout -q --orphan new", "rm -rfq .", "a=u"], "pull origin side"),
        (&["checkout -q --orphan new", "rm -rfq .", "u=u", "add u"], "pull --rebase origin side"),
        // In the middle of something.
        (&["g merge -q --no-ff --no-commit origin/main~1 free", "g merge -q --no-commit same"], "pull"),
        (&["g merge -q --no-commit same"], "pull --no-rebase"),
        (&["g merge -q --no-commit same"], "pull --rebase"),
        (&["switch -q clash", "g merge -q same"], "pull --no-rebase"),
        (&["switch -q clash", "g cherry-pick same"], "pull --rebase"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // In a new repository, `--rebase` has nothing to rebase. (Git only does this as long as nothing was ever staged there.)
    let env = template.copy_all();
    env.steps(NEW);
    env.ok(&["pull", "--rebase", "origin", "side"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "side\nbase\n");
    assert_eq!(env.git(&["status", "--porcelain"]), "");
    // Without an upstream, the branch of the same name is taken. (Git wants it to be named.)
    let env = template.copy_all();
    env.steps(&["switch -qc side base"]);
    env.ok(&["pull"]);
    assert_eq!(env.git(&["log", "-1", "--format=%s"]), "side\n");
}

/// If both sides have commits and nobody said what to do then, `pull` fetches and says how to go on.
#[test]
fn pull_says_how_to_go_on() {
    require_git!();
    let template = pull_env();
    let found = wrong(&template, &[], "pull");
    assert!(found.is_empty(), "{}", found.join("\n"));
    let env = template.copy_all();
    let out = run_line(&env, true, "pull");
    let text = said(&out);
    assert_eq!(out.status.code(), Some(1));
    for hint in ["--rebase", "--no-rebase", "pull.rebase", "1 commit"] {
        assert!(text.contains(hint), "{hint}: {text}");
    }
    assert_eq!(env.git(&["log", "-1", "--format=%s", "origin/main"]), "theirs\n");
    let text = said(&run_line(&env, true, "pull --ff-only"));
    for hint in ["only a fast-forward", "origin/main", "--rebase", "--no-rebase"] {
        assert!(text.contains(hint), "{hint}: {text}");
    }
    // A conflict doesn't call both sides `main`.
    let env = template.copy_all();
    env.go(&["switch -q clash", "v pull --no-rebase"]);
    assert!(env.read("d").unwrap().contains(">>>>>>> origin/main\n"), "{:?}", env.read("d"));
    // What Veyra can't do is refused, too.
    for (line, from) in [
        ("pull --rebase=merges", "--rebase is 'merges'"),
        ("-c pull.rebase=interactive pull", "pull.rebase is 'interactive'"),
        ("-c branch.main.rebase=merges pull", "branch.main.rebase is 'merges'"),
    ] {
        let env = template.copy_all();
        let was = env.git(&["rev-parse", "HEAD"]);
        let out = run_line(&env, true, line);
        assert_eq!(out.status.code(), Some(1), "{line}: {}", said(&out));
        for hint in [from, "--rebase=true", "--no-rebase", "git pull"] {
            assert!(said(&out).contains(hint), "{line}, {hint}: {}", said(&out));
        }
        assert_eq!(env.git(&["rev-parse", "HEAD"]), was, "{line}");
        assert_eq!(env.git(&["log", "-1", "--format=%s", "origin/main"]), "theirs\n", "{line}");
    }
    // A value that means nothing is refused before anything is fetched.
    for (line, hint) in [
        ("pull --rebase=xyz", "xyz"),
        ("-c pull.rebase=xyz pull", "xyz"),
        ("-c pull.ff=xyz pull", "xyz"),
        ("-c pull.ff=xyz pull --rebase", "xyz"),
    ] {
        let env = template.copy_all();
        let was = env.left_behind();
        let out = run_line(&env, true, line);
        assert!(!out.status.success() && said(&out).contains(hint), "{line}: {}", said(&out));
        assert_eq!(env.left_behind(), was, "{line}");
    }
}
