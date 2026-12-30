//! `merge --squash`, `--quit`, `--autostash` and `merge.ff`, what merges are called, and `cherry-pick` and `revert` without
//! commits and in a series.

use super::*;

/// `main` (checked out), `side`, `third`, `conf` and `x/y` start at `base`. `side` changed `b` twice, `third` has a file of
/// its own, `conf` and `main` changed `a`, each in another way, and `ahead` is a commit further than `main`.
/// `../o.git` is the remote `origin`, whose default branch is `side`.
fn merge_env() -> Env {
    let env = Env::new();
    env.steps(&["config gc.auto 0", "config maintenance.auto false"]);
    env.steps(&["a=base", "b=base", "k=base", "add .", "commit -qm base", "branch base"]);
    env.steps(&["switch -qc side", "b=1", "commit -qam one", "b=2", "commit -qam two", "tag light"]);
    env.git(&["tag", "-a", "v1", "-m", "The first\n\nwith more\n"]);
    env.steps(&["switch -qc third base", "c=c", "add c", "commit -qm third", "tag -a v3 -m Third"]);
    env.steps(&["switch -qc conf base", "a=conf", "commit -qam conf"]);
    env.steps(&["switch -qc x/y base", "d=d", "add d", "commit -qm xy"]);
    env.steps(&["switch -q main", "a=main", "commit -qam main"]);
    env.steps(&["switch -qc ahead", "a=ahead", "commit -qam ahead", "tag -a va -m Ahead", "switch -q main"]);
    env.steps(&["init -q --bare ../o.git", "remote add origin ../o.git"]);
    env.steps(&["push -q origin main side third ahead v1 v3 va", "remote set-head origin side"]);
    without_examples(env)
}

/// Steps, and the command that is compared after them.
type Case = (Vec<String>, String);

fn case(steps: &[&str], line: &str) -> Case {
    (steps.iter().map(|step| step.to_string()).collect(), line.to_owned())
}

/// A case in which each step that begins with `*` is done by Veyra once, and once by Git.
fn by_both(steps: &[&str], line: &str) -> [Case; 2] {
    ["v", "g"].map(|tool| (steps.iter().map(|step| step.replace('*', tool)).collect(), line.to_owned()))
}

/// [`wrong`] finds nothing in any of the cases.
fn assert_same(template: &Env, cases: &[Case]) {
    in_parallel(cases, |(before, line)| {
        let before: Vec<&str> = before.iter().map(String::as_str).collect();
        wrong(template, &before, line)
    });
}

/// `merge --squash` takes over the changes and leaves a message for the commit, but notes no merge.
#[test]
fn merge_squash_as_in_git() {
    require_git!();
    let template = merge_env();
    const NONE: &[&str] = &["checkout -q --orphan empty", "rm -rfq ."];
    let cases: &[(&[&str], &str)] = &[
        (&[], "merge --squash side"),
        (&[], "merge -q --squash side"),
        (&[], "merge --squash side third"),
        (&[], "merge --squash side side~1 third"),
        (&[], "merge --squash ahead"),
        (&[], "merge --squash main~1"),
        (&[], "merge --squash conf"),
        (&[], "merge --squash -m own side"),
        (&[], "merge --squash --no-edit side"),
        (&[], "merge --squash --no-squash side"),
        (&[], "merge --no-squash --squash side"),
        (&[], "merge --squash -s ours side"),
        (&[], "merge --squash -X theirs conf"),
        (&[], "merge --squash -s ours ahead"),
        // It makes no merge commit, so it can't be told to make one.
        (&[], "merge --squash --no-ff side"),
        (&[], "merge --no-ff --squash side"),
        (&[], "-c merge.ff=false merge --squash side"),
        (&[], "-c merge.ff=false merge --squash --ff side"),
        (&[], "-c merge.ff=only merge --squash side"),
        (&[], "-c merge.ff=only merge --squash ahead"),
        (&[], "merge --squash --ff-only side"),
        (&[], "merge --squash nothing"),
        // Other changes.
        (&["b=edited"], "merge --squash side"),
        (&["k=edited"], "merge --squash side"),
        (&["k=edited", "add k"], "merge --squash side"),
        (&["k=edited", "add k"], "merge --squash ahead"),
        (&["c=untracked"], "merge --squash third"),
        (&["checkout -q --detach"], "merge --squash side"),
        (NONE, "merge --squash side"),
        // What is in progress.
        (&["g merge conf"], "merge --squash side"),
        (&["g merge conf", "fix"], "merge --squash side"),
        (&["g cherry-pick conf", "fix"], "merge --squash side"),
        (&["g merge --squash side"], "merge ahead"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // A merge that is refused leaves the message for the commit that is still to come. (Git deletes it.)
    let env = template.copy_all();
    env.go(&["v merge --squash side"]);
    let before = env.left_behind();
    for line in ["merge third", "merge --squash third", "merge --squash --no-ff third"] {
        assert!(!run_line(&env, true, line).status.success(), "{line}");
        assert_eq!(env.left_behind(), before, "{line}");
    }
    let env = template.copy_all();
    env.go(&["g rebase conf", "fix"]);
    let before = without_notes(&env.left_behind());
    assert!(!run_line(&env, true, "merge --squash side").status.success());
    assert_eq!(without_notes(&env.left_behind()), before);
    // Several branches that conflict are refused as without `--squash`.
    let env = template.copy_all();
    let before = env.left_behind();
    let out = run_line(&env, true, "merge --squash side conf");
    assert!(!out.status.success() && said(&out).contains("nothing was changed"), "{}", said(&out));
    assert_eq!(without_notes(&env.left_behind()), without_notes(&before));
}

/// The commit after `merge --squash` takes the message that was prepared, unless it is given another one.
#[test]
fn the_commit_after_a_squash_merge() {
    require_git!();
    let template = merge_env();
    let mut cases = Vec::new();
    for line in ["commit", "commit --no-edit", "commit -q -m own", "commit --amend --no-edit", "commit --amend -m own"]
    {
        cases.extend(by_both(&["* merge --squash side"], line));
        cases.extend(by_both(&["* merge --squash conf", "fix"], line));
    }
    let more: &[(&[&str], &str)] = &[
        (&["* merge --squash ahead"], "commit --no-edit"),
        (&["* merge --squash side third"], "commit --no-edit"),
        (&["* merge --squash side", "k=edited"], "commit -a --no-edit"),
        (&["* merge --squash side", "k=edited"], "commit --no-edit -- k"),
        (&["* merge --squash side", "k=edited"], "commit -m own -- k"),
        (&["* merge --squash conf"], "commit --no-edit"),
        (&["* merge --squash side", "* cherry-pick -n third"], "commit --no-edit"),
        (&["* merge --squash side", "reset -q --hard"], "commit --allow-empty --no-edit"),
        (&["* merge --squash side"], "merge --abort"),
        (&["* merge --squash conf"], "merge --abort"),
        (&["* merge --squash side"], "reset --hard"),
        (&["* merge --squash side"], "stash"),
        (&["* merge --squash side"], "switch third"),
    ];
    cases.extend(more.iter().flat_map(|(steps, line)| by_both(steps, line)));
    assert_same(&template, &cases);
}

/// The message lists what was merged, as `git log` does.
#[test]
fn the_message_of_a_squash_merge() {
    require_git!();
    let env = Env::new();
    let commit = |time: &str, author: &str, message: &str| {
        let author = format!("--author={author}");
        let args = ["commit", "-qa", "--allow-empty-message", "--cleanup=verbatim", &author, "-m", message];
        let mut cmd = tool(&env, false, &args);
        let out = cmd.env("GIT_AUTHOR_DATE", time).env("GIT_COMMITTER_DATE", time).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    env.steps(&["a=base", "b=base", "add ."]);
    commit("1700000000 +0000", "T <t@example.com>", "base");
    env.steps(&["branch third", "switch -qc side", "b=1"]);
    commit("1700000100 +0530", "Jürgen Müller <j@example.com>", "one\n");
    env.steps(&["b=2"]);
    commit("1700000200 -0800", "T <t@example.com>", "two\non two lines\n\nIts body:\n\n\n    indented\n\ttab  \n\n\n");
    env.steps(&["b=3"]);
    commit("1700000300 +0000", "T <t@example.com>", "");
    env.steps(&["switch -q third", "a=third"]);
    commit("1700000150 +0000", "T <t@example.com>", "third");
    env.steps(&["switch -q side", "merge -q --no-edit third", "b=4"]);
    commit("1800000000 +0000", "T <t@example.com>", "\n\nafter empty lines");
    env.steps(&["switch -q main", "k=k", "add k"]);
    commit("1700000050 +0000", "T <t@example.com>", "main");
    let template = without_examples(env);
    let cases: &[(&[&str], &str)] = &[
        (&[], "merge --squash side"),
        (&[], "merge --squash side~2 third"),
        (&[], "merge --squash third side~2"),
        (&[], "-c core.abbrev=12 -c log.date=iso -c format.pretty=oneline merge --squash side"),
        (&["config log.showSignature true", "config merge.log true"], "merge --squash side"),
        (&[".mailmap=Proper <p@example.com> <j@example.com>"], "merge --squash side"),
        (&["g merge --squash side"], "commit --no-edit"),
        (&["g merge --squash side"], "commit"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
}

/// `merge.ff` counts if there is no option, and of several options the last one.
#[test]
fn merge_ff_settings() {
    require_git!();
    let template = merge_env();
    let mut lines = Vec::new();
    for setting in ["", "-c merge.ff=true ", "-c merge.ff=false ", "-c merge.ff=only "] {
        for option in ["", " --ff", " --no-ff", " --ff-only"] {
            lines.extend(["ahead", "side"].map(|branch| format!("{setting}merge{option} {branch}")));
        }
    }
    for setting in ["merge.ff", "merge.ff=", "merge.ff=no", "merge.ff=1", "merge.ff=xyz", "merge.ff=Only"] {
        lines.extend(["ahead", "side"].map(|branch| format!("-c {setting} merge {branch}")));
    }
    lines.extend(["--no-ff --ff", "--ff --no-ff", "--ff-only --no-ff", "--no-ff --ff-only"].map(|options| {
        format!("merge {options} ahead") //
    }));
    lines
        .extend(["--ff-only side third", "--ff-only main~1 ahead", "--no-ff main"].map(|args| format!("merge {args}")));
    // These strategies don't take the other files as they are, so they need a merge commit.
    lines.extend(
        ["-s ours ahead", "-s subtree ahead", "-s ours --ff ahead", "-X theirs ahead", "-s ours main~1"]
            .map(|args| format!("merge {args}")),
    );
    in_parallel(&lines, |line| wrong(&template, &[], line));
    // (Git makes a merge commit here.)
    let out = run_line(&template, true, "merge --ff-only -s ours ahead");
    assert!(!out.status.success() && said(&out).contains("can't be a fast-forward"), "{}", said(&out));

    // A branch without commits begins with what is merged, if that is all there is to do.
    const NONE: &[&str] = &["checkout -q --orphan empty", "rm -rfq ."];
    let lines = "side|--no-ff side|--ff-only side|-s ours side|side third|side side~1|v1|--squash side";
    let mut lines: Vec<_> = lines.split('|').map(|args| format!("merge {args}")).collect();
    lines.push("-c merge.ff=false merge side".into());
    in_parallel(&lines, |line| wrong(&template, NONE, line));
}

/// What a merge is called if nobody says so, and which commits are its parents.
#[test]
fn messages_name_what_was_merged() {
    require_git!();
    let template = merge_env();
    template.steps(&["branch same side", "branch both side", "tag both third", "branch -q -u origin/side side"]);
    let id = template.git(&["rev-parse", "side"]).trim().to_owned();
    let mut cases = Vec::new();
    let names = "side side~0 side~1 side^ side^0 side@{0} side^{commit} side~0~0 heads/side refs/heads/side x/y \
                 origin/side origin/side~1 remotes/origin/side refs/remotes/origin/side origin origin/HEAD \
                 light tags/light light~0 v1 tags/v1 refs/tags/v1 v1^{} v1~0 v1^0 va :/two \
                 side^^ side~~ side~ side~01 side~1^ side~1~1 side^1 side^~1 v1~1 origin/side^ both both~1 v1^{tag} \
                 side^2 main..side side@{u}";
    cases.extend(names.split_whitespace().chain([&id[..], &id[..8]]).map(|name| case(&[], name)));
    // Several, some of which are part of others.
    for names in [
        "side third",
        "third side",
        "third~0 side~0",
        "side third x/y",
        "side origin/third",
        "origin/side origin/third",
        "origin/third side",
        "third^0 side",
        "third^0 side^0",
        "third v1",
        "v1 v3",
        "v3 v1",
        "light third",
        "side same",
        "light v1",
        "side side~1",
        "side~1 side",
        "main~0 third",
        "main third",
        "ahead side",
        "refs/heads/side third",
        "side~1 third",
        "side third^0 x/y",
        "side side third",
        "both side",
        "tags/v1 refs/tags/v3",
    ] {
        cases.push(case(&[], names));
    }
    // Where to.
    cases.extend([
        case(&["switch -qc feature"], "side"),
        case(&["switch -qc feat/one"], "side third"),
        case(&["checkout -q --detach"], "side"),
        case(&["checkout -q --detach"], "v1"),
        case(&["branch -m master"], "side"),
        case(&["config init.defaultBranch trunk", "branch -m trunk"], "side"),
        case(&["config merge.suppressDest x"], "side"),
        case(&["config merge.suppressDest x", "config --add merge.suppressDest m*n"], "side"),
        case(&["config merge.suppressDest *", "switch -qc feat/one"], "side"),
        case(&["config merge.suppressDest feat/**", "switch -qc feat/one/two"], "side"),
        case(&["config merge.suppressDest HEAD", "checkout -q --detach"], "side"),
        case(&["config merge.suppressDest x", "config --add merge.suppressDest \"\"", "switch -qc feature"], "side"),
        case(&["config core.commentChar ;"], "v1 v3"),
        // What was checked out before, and what the branch follows.
        case(&["switch -q side", "switch -q main"], "@{-1}"),
        case(&["switch -q side", "switch -q main"], "@{-1}~1"),
        case(&["branch -q -u origin/side"], "@{u}"),
        case(&["branch -q -u side"], "@{u}"),
    ]);
    // What was fetched.
    for fetch in [
        "side",
        "side third",
        "third side",
        "main side",
        "HEAD",
        "HEAD third",
        "tag v1",
        "tag v1 third",
        "refs/heads/side",
        "refs/remotes/none/*:refs/remotes/none/* side",
    ] {
        cases.push(case(&[&format!("fetch -q origin {fetch}")], "FETCH_HEAD"));
    }
    cases.extend([
        case(&["fetch -q . side"], "FETCH_HEAD"),
        case(&["fetch -q ../o.git side"], "FETCH_HEAD"),
        case(&["fetch -q ../o.git"], "FETCH_HEAD"),
        case(&["fetch -q origin side", "switch -qc feature"], "FETCH_HEAD"),
        case(&["fetch -q origin side"], "FETCH_HEAD third"),
        case(&["fetch -q origin side"], "third FETCH_HEAD"),
        // A tag that isn't here gets a merge commit.
        case(&["tag -d va", "fetch -q origin refs/tags/va"], "FETCH_HEAD"),
        case(&["tag -d va", "fetch -q origin refs/tags/va"], "--ff-only FETCH_HEAD"),
        case(&["tag other va", "tag -d va"], "other"),
        // Other refs, and lines that aren't for a merge.
        case(&["update-ref refs/pull/1/head side", "update-ref refs/pull/2/head third"], "refs/pull/1/head"),
        case(&["update-ref refs/pull/1/head side", "update-ref refs/pull/2/head third"], "side refs/pull/2/head"),
        case(
            &[
                "update-ref refs/pull/1/head side",
                "update-ref refs/pull/2/head third",
                "fetch -q . refs/pull/1/head refs/pull/2/head",
            ],
            "FETCH_HEAD",
        ),
        case(&["fetch -q origin", "config branch.main.remote origin", "fetch -q --all"], "FETCH_HEAD"),
    ]);
    in_parallel(&cases, |(before, names)| {
        let start = template.copy_all();
        start.go(&before.iter().map(String::as_str).collect::<Vec<_>>());
        let [veyra, git] = [true, false].map(|veyra| {
            let env = start.copy_all();
            let out = run_line(&env, veyra, &format!("merge --no-edit {names}"));
            let commit = env.git(&["log", "-1", "--format=parents: %P%n%B"]);
            format!("succeeds: {}\n{commit}", out.status.success())
        });
        different(format!("{before:?}, merge {names}"), &veyra, &git).into_iter().collect()
    });
}

/// `--quit` forgets what is in progress, and leaves the index and the files as they are.
#[test]
fn quit_leaves_the_files() {
    require_git!();
    let template = progress_env();
    let mut cases: Vec<(&[&str], &str)> = vec![(&[], "merge --quit"), (&[], "cherry-pick --quit")];
    for (_, steps) in UNFINISHED {
        cases.extend([(*steps, "merge --quit"), (*steps, "cherry-pick --quit")]);
    }
    cases.extend(UNFINISHED[2..7].iter().map(|(_, steps)| (*steps, "revert --quit")));
    in_parallel(&cases, |(steps, command)| {
        let start = template.copy_all();
        start.go(steps);
        let mut found = wrong_from(&start, &format!("{steps:?}, "), command);
        // The next commit has nothing to do with it.
        if *command != "revert --quit" {
            start.go(&[&format!("v {command}"), "add -u"]);
            found.extend(wrong_from(&start, &format!("{steps:?}, {command}, "), "commit --allow-empty -m next"));
        }
        found
    });
    // It says what is over, and that there was nothing.
    let env = template.copy_all();
    env.go(&["v cherry-pick side~2 side~1 side"]);
    let out = run_line(&env, true, "cherry-pick --quit");
    assert!(said(&out).contains("cherry-pick") && said(&out).contains("veyra undo"), "{}", said(&out));
    let out = run_line(&env, true, "merge --quit");
    assert!(out.status.success() && said(&out).contains("no merge"), "{}", said(&out));
    // Not together with something else.
    for line in ["merge --quit side", "merge --quit --abort", "merge --quit --continue", "cherry-pick --quit side"] {
        assert_eq!(run_line(&env, true, line).status.code(), Some(2), "{line}");
    }
}

/// `--autostash` puts changes away for the time of the merge.
#[test]
fn merge_autostash_as_in_git() {
    require_git!();
    let template = merge_env();
    const K: &str = "k=edited";
    let cases: &[(&[&str], &str)] = &[
        (&[K], "merge --autostash side"),
        (&[K], "merge -q --autostash side"),
        (&[K], "-c merge.autoStash=true merge side"),
        (&[K], "-c merge.autoStash=true merge --no-autostash side"),
        (&[K], "merge --autostash --no-autostash side"),
        (&[], "merge --autostash side"),
        (&[K], "merge --autostash side third"),
        (&[K], "merge --autostash -s ours side"),
        (&[K], "merge --autostash ahead"),
        (&[K], "merge --autostash main~1"),
        (&[K], "merge --autostash conf"),
        (&[K], "merge --autostash --squash side"),
        (&[K], "merge --autostash --squash ahead"),
        (&[K], "merge --autostash --squash conf"),
        (&[K], "merge --autostash --squash main~1"),
        // What was staged comes back unstaged, except new files.
        (&[K, "add k"], "merge --autostash side"),
        (&[K, "add k", "k=again"], "merge --autostash side"),
        (&["n=new", "add n"], "merge --autostash side"),
        (&["rm -q k"], "merge --autostash side"),
        (&["!k"], "merge --autostash side"),
        (&["mv k moved"], "merge --autostash side"),
        // Only new files, or nothing that a stash could hold.
        (&["n=new"], "merge --autostash side"),
        (&["checkout -q --orphan empty", "rm -rfq .", "n=new", "add n"], "merge --autostash side"),
        // The changes don't fit there.
        (&["b=edited"], "merge --autostash side"),
        (&["a=edited"], "merge --autostash ahead"),
        (&["b=edited", K], "merge --autostash side"),
        (&["b=edited"], "merge --autostash --squash side"),
        (&["checkout -q --detach", K], "merge --autostash side"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
    // A file that `add -N` noted isn't in the way, and stays noted. (Git refuses.)
    let env = template.copy_all();
    env.steps(&["k=edited", "n=new", "add -N n"]);
    env.ok(&["merge", "--autostash", "side"]);
    assert_eq!(env.git(&["status", "--porcelain"]), " M k\n A n\n");
    assert_eq!((env.read("k"), env.git(&["stash", "list"])), (Some("edited\n".to_owned()), String::new()));
}

/// While a merge waits for its commit, so do the changes that `--autostash` put away.
#[test]
fn an_autostash_waits_for_the_end_of_the_merge() {
    require_git!();
    let template = merge_env();
    const STOPPED: &[&str] = &["k=edited", "* merge --autostash conf", "fix"];
    const SQUASHED: &[&str] = &["k=edited", "* merge --autostash --squash side"];
    let mut cases = Vec::new();
    for line in ["commit -m own", "merge --continue", "merge --abort", "merge --quit", "reset -q --hard", "stash"] {
        cases.extend(by_both(STOPPED, line));
    }
    for line in
        ["commit -m own", "commit --amend --no-edit", "merge --quit", "reset -q --hard", "stash", "switch -q x/y"]
    {
        cases.extend(by_both(SQUASHED, line));
    }
    cases.extend(by_both(&["k=edited", "* merge --autostash conf"], "merge --abort"));
    cases.extend(by_both(&["k=edited", "* merge --autostash conf", "k=again"], "merge --abort"));
    cases.extend(by_both(&["b=edited", "* merge --autostash --squash side"], "commit -m own"));
    cases.extend(by_both(SQUASHED, "cherry-pick third"));
    cases.extend(by_both(SQUASHED, "reset -q"));
    assert_same(&template, &cases);
}

/// A merge that is refused, or that fails, gives back what `--autostash` put away.
#[test]
fn a_refused_merge_gives_the_changes_back() {
    require_git!();
    let template = merge_env();
    let cases: &[(&[&str], &str)] = &[
        (&["c=untracked", "k=edited", "n=new", "add n"], "merge --autostash third"),
        (&["c=untracked", "k=edited"], "merge --autostash --squash third"),
        (&["k=edited"], "merge --autostash --ff-only side"),
        (&["k=edited"], "merge --autostash nothing"),
        (&["k=edited"], "merge --autostash -s nothing side"),
        (&["k=edited"], "merge --autostash -X nothing side"),
        (&["k=edited"], "merge --autostash side conf"),
        (&["k=edited"], "merge --autostash --squash --no-ff side"),
        (&["k=edited"], "-c core.commentChar=ab -c core.commentString= merge --autostash conf"),
    ];
    in_parallel(cases, |(before, line)| {
        let env = template.copy_all();
        env.go(before);
        let was = without_notes(&env.left_behind());
        let out = run_line(&env, true, line);
        let mut wrong: Vec<_> =
            different(format!("{before:?}, {line}: now, and before"), &without_notes(&env.left_behind()), &was)
                .into_iter()
                .collect();
        if out.status.success() {
            wrong.push(format!("{before:?}, {line}: succeeds\n    {}", said(&out)));
        }
        wrong
    });
    // Where a merge was squashed before, its changes and its message wait on, and so do those that it put away.
    let env = template.copy_all();
    env.go(&["k=edited", "v merge --autostash --squash side"]);
    let before = env.left_behind();
    for line in ["merge third", "merge --autostash third", "merge --squash third", "cherry-pick third", "rebase third"]
    {
        assert!(!run_line(&env, true, line).status.success(), "{line}");
        assert_eq!(env.left_behind(), before, "{line}");
    }
}

/// Hooks are told what kind of commit it is.
#[test]
fn hooks_know_about_squash_merges() {
    require_git!();
    let template = merge_env();
    for hook in ["prepare-commit-msg", "post-merge"] {
        install_hook(&template, hook, &format!("shift $(($# > 1)); echo \"{hook} $*\" >> .git/hook-says"));
    }
    let cases: &[(&[&str], &str)] = &[
        (&[], "merge --squash side"),
        (&[], "merge --squash ahead"),
        (&[], "merge --squash main"),
        (&[], "merge ahead"),
        (&["g merge --squash side"], "commit --no-edit"),
        (&["g merge --squash side"], "commit"),
        (&["g merge --squash side"], "commit -m own"),
        (&["g cherry-pick -n side"], "commit --no-edit"),
        (&["g revert -n HEAD"], "commit --no-edit"),
        (&["g merge --squash side", "g cherry-pick -n third"], "commit --no-edit"),
        (&["g merge conf", "fix"], "commit --no-edit"),
    ];
    in_parallel(cases, |(before, line)| {
        let start = template.copy_all();
        start.go(before);
        let [veyra, git] = [true, false].map(|veyra| {
            let env = start.copy_all();
            _ = std::fs::remove_file(env.repo.join(".git/hook-says"));
            run_line(&env, veyra, line);
            env.read(".git/hook-says").unwrap_or_default()
        });
        different(format!("{before:?}, {line}"), &veyra, &git).into_iter().collect()
    });
}

/// `cherry-pick -n` and `revert -n` add their changes to what is staged, and leave a message for the commit.
#[test]
fn what_no_commit_leaves() {
    require_git!();
    let template = merge_env();
    template.steps(&["a=more", "commit -qam more", "a=main", "commit -qam back", "b=0", "commit -qam zero"]);
    let cases: &[(&[&str], &str)] = &[
        (&[], "cherry-pick -n third"),
        (&[], "cherry-pick -n third x/y"),
        (&[], "cherry-pick -n -x third"),
        (&[], "cherry-pick -n conf"),
        (&[], "cherry-pick -n third conf x/y"),
        (&[], "revert -n HEAD"),
        (&[], "revert -n HEAD HEAD~1"),
        (&[], "revert -n HEAD~2 HEAD~3"),
        (&[], "revert -n --no-edit HEAD~2 HEAD"),
        (&["cherry-pick third"], "cherry-pick -n third"),
        // On top of what is there.
        (&["* cherry-pick -n third"], "cherry-pick -n x/y"),
        (&["* cherry-pick -n third"], "cherry-pick x/y"),
        (&["* cherry-pick -n third"], "revert -n HEAD"),
        (&["* revert -n HEAD"], "revert -n HEAD~1"),
        (&["* revert -n HEAD"], "cherry-pick -n third"),
        (&["* revert -n HEAD"], "revert HEAD~1"),
        (&["* merge --squash third"], "cherry-pick -n x/y"),
        (&["g merge --no-commit third"], "cherry-pick -n x/y"),
        (&["g cherry-pick conf", "fix"], "cherry-pick -n x/y"),
        (&["g cherry-pick conf"], "cherry-pick -n x/y"),
        (&["k=edited"], "cherry-pick -n third"),
        (&["k=edited", "add k"], "cherry-pick -n third"),
        (&["a=edited"], "cherry-pick -n conf"),
        (&["a=edited", "add a"], "cherry-pick -n conf"),
        (&["c=untracked"], "cherry-pick -n third"),
        // The next commit takes the message.
        (&["* cherry-pick -n third"], "commit --no-edit"),
        (&["* cherry-pick -n third"], "commit"),
        (&["* cherry-pick -n third"], "commit -m own"),
        (&["* cherry-pick -n third"], "commit --amend --no-edit"),
        (&["* cherry-pick -n third x/y"], "commit --no-edit"),
        (&["* cherry-pick -n conf", "fix"], "commit --no-edit"),
        (&["* revert -n HEAD"], "commit --no-edit"),
        (&["* revert -n HEAD"], "commit"),
        (&["* revert -n HEAD"], "commit --amend --no-edit"),
        (&["* revert -n HEAD"], "revert --continue"),
        (&["* revert -n HEAD"], "revert --abort"),
        (&["* revert -n HEAD", "* cherry-pick -n third"], "commit --no-edit"),
        (&["* cherry-pick -n conf", "fix"], "cherry-pick --continue"),
        (&["* cherry-pick -n conf"], "cherry-pick --abort"),
        (&["* cherry-pick -n conf"], "cherry-pick --skip"),
        (&["* revert -n HEAD", "restore --staged --worktree ."], "commit --no-edit"),
        (&["* revert -n HEAD", "restore --staged --worktree ."], "revert --continue"),
        (&["* revert -n HEAD"], "switch side"),
        (&["* revert -n HEAD"], "revert --skip"),
        (&["* revert -n HEAD"], "revert --quit"),
    ];
    let cases: Vec<_> = cases.iter().flat_map(|(steps, line)| by_both(steps, line)).collect();
    assert_same(&template, &cases);
}

/// If a series of commits stops, `--continue` and `--skip` do the rest as the first ones, whoever began it.
#[test]
fn a_series_keeps_its_options() {
    require_git!();
    let template = merge_env();
    template.steps(&["switch -qc merged base", "merge -q --no-ff --no-edit third", "switch -q main"]);
    template.steps(&["a=more", "commit -qam more", "a=last", "commit -qam last"]);
    let mut cases = vec![
        case(&[], "cherry-pick -x conf third"),
        case(&[], "cherry-pick -m 1 merged conf"),
        case(&[], "cherry-pick -x -m 1 conf merged"),
        case(&[], "cherry-pick conf third"),
        case(&[], "revert --no-edit HEAD~1 HEAD"),
        case(&[], "revert HEAD~1 HEAD"),
        // The first commit is what comes next, so it isn't made again.
        case(&["g cherry-pick --ff conf third", "fix"], "cherry-pick --continue"),
    ];
    cases.extend(by_both(&["* cherry-pick -x conf third"], "commit --no-edit"));
    cases.extend(by_both(&["* cherry-pick -x conf third", "fix", "commit -q --no-edit"], "cherry-pick --continue"));
    cases.extend(by_both(&["* cherry-pick -x -m 1 conf merged"], "cherry-pick --skip"));
    const SERIES: &[&[&str]] = &[
        &["* cherry-pick -x conf third x/y", "fix"],
        &["* cherry-pick -n conf third x/y", "fix"],
        &["* cherry-pick -n third conf x/y", "fix"],
        &["* revert -n HEAD~1 HEAD", "fix"],
        &["* revert --no-edit HEAD~1 HEAD", "fix"],
    ];
    for steps in SERIES {
        let command = steps[0].split(' ').nth(1).unwrap();
        for how in ["--continue", "--skip", "--abort", "--quit"] {
            cases.extend(by_both(steps, &format!("{command} {how}")));
        }
        cases.extend(by_both(steps, "commit --no-edit"));
    }
    for how in ["--continue", "--skip", "--abort"] {
        let steps = &["* cherry-pick -n conf third x/y", "fix", "commit -qm by-hand"];
        cases.extend(by_both(steps, &format!("cherry-pick {how}")));
    }
    // The last one stops: then nothing is left to be done after it.
    for line in ["cherry-pick --continue", "commit --no-edit", "commit -m own", "cherry-pick --skip"] {
        cases.extend(by_both(&["* cherry-pick -x third conf", "fix"], line));
    }
    cases.extend(by_both(&["* cherry-pick third conf", "fix", "commit -qm by-hand"], "cherry-pick --continue"));
    // Giving up after a commit by hand leaves everything as it is.
    let moved = &["* cherry-pick conf third x/y", "fix", "commit -qm by-hand", "k=edited"];
    cases.extend(by_both(moved, "cherry-pick --abort"));
    // One series at a time. A single commit is none.
    let stopped = &["* cherry-pick conf third x/y", "fix", "commit -qm by-hand"];
    for line in ["cherry-pick third x/y", "cherry-pick -n third x/y", "revert HEAD HEAD~1", "cherry-pick third"] {
        cases.extend(by_both(stopped, line));
    }
    assert_same(&template, &cases);

    // What Veyra can't do for the rest is refused, not left out.
    for option in
        ["signoff = true", "edit = true", "strategy-option = ours", "strategy = resolve", "gpg-sign = x", "new = 1"]
    {
        for command in ["cherry-pick --continue", "cherry-pick --skip"] {
            let env = template.copy_all();
            env.go(&["g cherry-pick -x conf third", "fix"]);
            let opts = env.read(".git/sequencer/opts").unwrap();
            env.write(".git/sequencer/opts", &format!("{opts}\t{option}\n"));
            let before = env.left_behind();
            let out = run_line(&env, true, command);
            let said = said(&out);
            assert!(!out.status.success() && said.contains(&format!("git {command}")), "{option}: {said}");
            assert!(said.contains(option.split(' ').next().unwrap()), "{option}: {said}");
            assert_eq!(env.left_behind(), before, "{option}, {command}");
        }
        // It can still be ended.
        let env = template.copy_all();
        env.go(&["g cherry-pick -x conf third", "fix"]);
        env.write(".git/sequencer/opts", &format!("[options]\n\t{option}\n"));
        env.ok(&["cherry-pick", "--abort"]);
        assert!(!env.repo.join(".git/sequencer").exists());
    }
}
