//! What people use every day.

use super::*;

/// `main` changed `a` after `base`, `side` changed `b` (merges cleanly), `conf` changed `a` in another way. `ahead` is one
/// commit further than `main`. In `../o.git`, `main` is one commit (`k`) further than was fetched, and `gone` doesn't exist.
fn daily_env() -> Env {
    let env = Env::new();
    env.steps(&["a=base", "b=base", "k=base", "d/x=base", "d/y=base", ".gitignore=ignored"]);
    env.steps(&["add .", "commit -qm base", "switch -qc side", "b=side", "commit -qam side"]);
    env.steps(&["switch -qc conf main", "a=conf", "commit -qam conf"]);
    env.steps(&["switch -q main", "a=main", "commit -qam main"]);
    env.steps(&["switch -qc ahead", "b=ahead", "commit -qam ahead", "switch -q main"]);
    env.steps(&["init -q --bare ../o.git", "remote add origin ../o.git", "push -q -u origin main side"]);
    env.steps(&["remote set-head origin main", "switch -qc up main", "k=up", "commit -qam up"]);
    env.steps(&["push -q origin up:main", "switch -q main", "branch -qD up"]);
    env.steps(&["update-ref refs/remotes/origin/main main", "update-ref refs/remotes/origin/gone side"]);
    without_examples(env)
}

/// `-q` prints nothing if all went well, and does the same as Git.
#[test]
fn quiet_commands_print_nothing() {
    require_git!();
    let template = daily_env();
    let cases: &[(&[&str], &str)] = &[
        (&["a=edited"], "reset -q"),
        (&["a=edited", "add a"], "reset -q"),
        (&["a=edited", "add a"], "reset -q -- a"),
        (&["a=edited"], "reset -q --hard"),
        (&[], "reset -q HEAD~1"),
        (&[], "reset -q --soft HEAD~1"),
        (&[], "checkout -q side"),
        (&[], "checkout -q HEAD~1"),
        (&[], "checkout -q -b new"),
        (&["a=edited"], "checkout -q -- a"),
        (&["a=edited"], "checkout -q HEAD~1 -- a"),
        (&["k=edited"], "checkout -q side"),
        (&[], "switch -q side"),
        (&[], "switch -q main"),
        (&[], "switch -q -c new side"),
        (&[], "switch -q --detach side"),
        (&["n=new", "new/n=new"], "clean -q -f"),
        (&["n=new", "new/n=new"], "clean -f -d -q"),
        (&[], "merge -q ahead"),
        (&[], "rebase -q side"),
        (&[], "rebase -q main"),
        (&["n=new", "add n"], "stash push -q"),
        (&["a=edited"], "stash -q"),
        (&["a=edited", "g stash push -q"], "stash pop -q"),
        (&["a=edited", "g stash push -q"], "stash drop -q"),
        (&["a=edited", "g stash push -q"], "stash apply -q"),
        (&[], "branch -q new"),
        (&["branch old"], "branch -q -D old"),
        (&[], "worktree add -q ../w side"),
        (&[], "init -q ../n"),
        (&[], "init -q"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));
    let prints = |(before, line): &(&[&str], &str)| {
        let env = template.copy_all();
        env.go(before);
        let out = run_line(&env, true, line);
        let is_quiet = out.status.success() && said(&out).is_empty();
        (!is_quiet).then(|| format!("{before:?}, {line}: {}", said(&out))).into_iter().collect()
    };
    in_parallel(cases, prints);
    let more: &[(&[&str], &str)] =
        &[(&[], "fetch -q"), (&[], "pull -q"), (&[], "pull -q --ff-only"), (&[], "clone -q ../o.git ../c")];
    in_parallel(more, prints);
}

/// `-q` leaves out nothing that is needed to go on.
#[test]
fn quiet_still_says_what_went_wrong() {
    require_git!();
    let template = daily_env();
    let cases: &[(&[&str], &str, bool, &str)] = &[
        (&[], "merge -q conf", false, "in a"),
        (&[], "rebase -q conf", false, "in a"),
        (&[], "switch -q nothing", false, "nothing"),
        (&["a=edited"], "checkout -q side", false, "local changes"),
        (&["g merge --no-commit side"], "checkout -q ahead~1", true, "the merge is over"),
        (&["g merge --no-commit side"], "reset -q --hard", true, ""),
        (&[], "fetch -q nowhere", false, "nowhere"),
    ];
    in_parallel(cases, |(before, line, succeeds, words)| {
        let env = template.copy_all();
        env.go(before);
        let out = run_line(&env, true, line);
        let is_fine = out.status.success() == *succeeds
            && said(&out).contains(words)
            && said(&out).is_empty() == words.is_empty();
        (!is_fine).then(|| format!("{before:?}, {line}: {:?} {}", out.status.code(), said(&out))).into_iter().collect()
    });
}

/// `-c <key>=<value>` before the command counts like a setting, for Veyra and for the hooks it runs.
#[test]
fn settings_before_the_command_count() {
    require_git!();
    let template = daily_env();
    let hook =
        "(git config --get x.y; git config --type=bool --get x.flag; git config --get x.other) > .git/hook-says; true";
    install_hook(&template, "pre-commit", hook);
    let run = |line: &str| {
        let env = template.copy_all();
        env.steps(&["a=edited"]);
        let out = run_line(&env, true, line);
        (env, out)
    };
    let log = |env: &Env| env.git(&["log", "-1", "--format=%an <%ae> %s"]);

    let (env, out) = run("-c user.name=Else -c user.email=else@example.com commit -a -m x");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(log(&env), "Else <else@example.com> x\n");
    let (env, out) = run("-c x.y=1 -c x.y=2=3 -c x.flag commit -a -m x");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(env.read(".git/hook-says").as_deref(), Some("2=3\ntrue\n"));
    // The file keeps its settings, and the next command doesn't know the one from before.
    assert!(!env.read(".git/config").unwrap().contains("flag"));

    // After those that are in the environment.
    let env = template.copy_all();
    env.steps(&["a=edited"]);
    let mut cmd = env.veyra(&["-c", "x.y=mine", "commit", "-a", "-m", "x"]);
    cmd.env("GIT_CONFIG_COUNT", "2").env("GIT_CONFIG_KEY_0", "x.other").env("GIT_CONFIG_VALUE_0", "theirs");
    cmd.env("GIT_CONFIG_KEY_1", "x.y").env("GIT_CONFIG_VALUE_1", "theirs");
    cmd.assert().success();
    assert_eq!(env.read(".git/hook-says").as_deref(), Some("mine\ntheirs\n"));

    let same = |line: &str| {
        let [veyra, git] = [true, false].map(|veyra| run_line(&template.copy_all(), veyra, line));
        let is_same = veyra.status.success() == git.status.success() && veyra.stdout == git.stdout;
        (!is_same).then(|| format!("{line}: {}\n  git: {}", said(&veyra), said(&git))).into_iter().collect()
    };
    let lines = [
        "-c x.y=1 config x.y",
        "-c x.y=1 -c x.y=2 config x.y",
        "-c X.Y=1 config x.y",
        "-c x.Sub.y=1 config x.Sub.y",
        "-c x.y= config x.y",
        "-c core.abbrev=12 rev-parse --short HEAD",
        "-c foo status",
        "-c .y=1 status",
        "-c =1 status",
        "-c x.=1 status",
        "-c x.1=1 status",
        "-c x.a_b=1 status",
        "-c x_y.a=1 status",
        "-c x.y=1 -c",
        "-c",
    ];
    in_parallel(&lines, |line| same(line));
    in_parallel(&["-c init.defaultBranch=trunk init -q ../n"], |line| wrong(&template, &[], line));
    // What stands before the command doesn't change what comes after it.
    let count = |line: &str| {
        let (_, out) = run(line);
        assert!(out.status.success(), "{line}: {}", said(&out));
        String::from_utf8_lossy(&out.stdout).matches("commit ").count()
    };
    for line in
        ["-c a.b=c log -1", "--no-pager log -1", "-C . -c a.b=log --no-pager -y log -1", "-c log.x=1 -C . log -1"]
    {
        assert_eq!(count(line), 1, "{line}");
    }
    // After the command, `-c` is what it was.
    let (env, out) = run("switch -c new");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(env.git(&["branch", "--show-current"]), "new\n");
}

/// Settings on the command line can be secrets, such as `http.extraHeader`. The journal stays on the disk, so they don't go there.
#[test]
fn settings_on_the_command_line_stay_out_of_the_journal() {
    require_git!();
    let env = daily_env();
    env.steps(&["a=edited"]);
    env.ok(&["-c", "http.extraHeader=Authorization: TOKEN123", "-c", "x.y=TOKEN123", "commit", "-a", "-m", "x"]);
    env.ok(&["-chttp.extraHeader=TOKEN123", "reset", "-q", "HEAD~1"]);
    let log = env.ok(&["op", "log", "--json"]);
    assert!(log.contains("http.extraHeader") && log.contains("commit"), "{log}");
    assert!(!log.contains("TOKEN123"), "{log}");
    let packed = env.git(&["cat-file", "--batch-all-objects", "--batch"]);
    assert!(!packed.contains("TOKEN123"));
    assert!(!format!("{:?}", all_files(&env.repo.join(".git/veyra"))).contains("TOKEN123"));
}

/// Neither do the logins in URLs, wherever they are on the command line.
#[test]
fn logins_in_urls_stay_out_of_the_journal() {
    require_git!();
    let env = daily_env();
    // (Nothing is fetched from a network: the URL stands for a repository next to this one.)
    env.steps(&["config url.../o.git.insteadOf https://me:TOKEN123@host.invalid/o.git"]);
    env.ok(&["fetch", "https://me:TOKEN123@host.invalid/o.git", "side:new"]);
    env.ok(&["pull", "--no-rebase", "https://me:TOKEN123@host.invalid/o.git", "side"]);
    env.ok(&["remote", "add", "other", "https://TOKEN123@host.invalid/o.git"]);
    let base = "url.https://TOKEN123@host.invalid/.insteadOf=https://host.invalid/";
    env.ok(&["-c", base, "commit", "--allow-empty", "-m", "x"]);
    let log = env.ok(&["op", "log", "--json"]);
    for shown in [
        "veyra fetch https://host.invalid/o.git side:new",
        "veyra pull --no-rebase https://host.invalid/o.git side",
        "veyra remote add other https://host.invalid/o.git",
        "veyra -c url.https://host.invalid/.insteadOf=… commit",
    ] {
        assert!(log.contains(shown), "{shown}: {log}");
    }
    assert!(!format!("{:?}", all_files(&env.repo.join(".git/veyra"))).contains("TOKEN123"));
    assert!(!env.read(".git/FETCH_HEAD").unwrap().contains("TOKEN123"));
}

/// All files below `dir`, as text.
fn all_files(dir: &std::path::Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => out.extend(all_files(&path)),
            false => out.push((path.clone(), String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned())),
        }
    }
    out
}

/// `-` is what was checked out before.
#[test]
fn a_dash_is_what_was_checked_out_before() {
    require_git!();
    let template = daily_env();
    const SIDE: &[&str] = &["switch -q side", "switch -q main"];
    const DETACHED: &[&str] = &["checkout -q ahead~0", "switch -q main"];
    let cases: &[(&[&str], &str)] = &[
        (SIDE, "checkout -"),
        (SIDE, "checkout -q -"),
        (SIDE, "switch -"),
        (SIDE, "merge -"),
        (SIDE, "rebase -"),
        (SIDE, "cherry-pick -"),
        (&["switch -q ahead", "switch -q main", "merge -q ahead"], "revert -"),
        (SIDE, "checkout -b new -"),
        (SIDE, "switch -c new -"),
        (SIDE, "worktree add -q ../w -"),
        (&["switch -q side", "switch -q main", "branch -qD side"], "checkout -"),
        (&["switch -q side", "switch -q main", "branch -m side other"], "checkout -"),
        // The last one counts, also if it is the branch that is checked out.
        (&["switch -q side", "switch -q conf", "switch -q ahead"], "switch -"),
        (&["switch -q side", "switch -q main", "switch -q conf", "switch -q main"], "checkout -"),
        (&["switch -q side", "checkout -q side"], "checkout -"),
        (&["switch -q side", "switch -q main", "checkout -q --detach"], "checkout -"),
        (DETACHED, "checkout -"),
        (&["v checkout side~0", "v switch main"], "checkout -"),
        // (A commit isn't a branch, so `switch` wants `--detach`.)
        (DETACHED, "switch -"),
        (DETACHED, "switch -q --detach -"),
        (SIDE, "switch -q --detach -"),
        (SIDE, "checkout - -- b"),
        (SIDE, "checkout - b"),
        (SIDE, "checkout -- -"),
        (&["switch -q side", "switch -q main", "switch -q side", "switch -q main"], "checkout -"),
        // The branch that is checked out has a new name since.
        (&["switch -q side", "switch -q main", "branch -m main trunk"], "checkout -"),
        (&["config core.logAllRefUpdates false"], "checkout -"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    let env = Env::new();
    env.steps(&["a=a", "add a", "commit -qm a"]);
    for line in ["checkout -", "merge -", "rebase -", "switch -"] {
        let out = run_line(&env, true, line);
        assert!(!out.status.success() && said(&out).contains("no previous branch"), "{line}: {}", said(&out));
    }
}

/// `ORIG_HEAD` is where HEAD was before a command that moves it far, as people know it from Git: `reset --hard ORIG_HEAD`.
#[test]
fn orig_head_is_where_head_was() {
    require_git!();
    let template = daily_env();
    template.steps(&["update-ref ORIG_HEAD side"]);
    let cases: &[(&[&str], &str)] = &[
        (&[], "merge ahead"),
        (&[], "merge main~1"),
        (&[], "merge --ff-only side"),
        (&[], "merge nothing"),
        (&["b=untracked"], "merge side"),
        (&[], "merge conf"),
        (&[], "reset -q"),
        (&[], "reset -q HEAD~1"),
        (&[], "reset -q --soft HEAD"),
        (&[], "reset -q --hard side"),
        (&["a=edited", "add a"], "reset -q -- a"),
        (&[], "reset -q nothing"),
        (&[], "rebase side"),
        (&[], "rebase main~1"),
        (&[], "rebase conf"),
        (&[], "cherry-pick side"),
        (&[], "checkout -q side"),
        (&["a=edited"], "stash push -q --keep-index"),
        (&["g merge --no-commit side"], "merge --abort"),
        (&["g merge conf"], "merge --abort"),
        (&["g cherry-pick conf"], "cherry-pick --abort"),
        (&["g cherry-pick side conf"], "cherry-pick --abort"),
        (&["g cherry-pick conf"], "cherry-pick --skip"),
        (&["g cherry-pick conf side"], "cherry-pick --skip"),
    ];
    in_parallel(cases, |(before, line)| wrong(&template, before, line));

    // In a repository without commits, there is nothing to note.
    let env = Env::new();
    env.steps(&["a=a", "add a", "a=edited", "b=b", "add b", "n=new"]);
    let lines = "reset|reset -q|reset --mixed|reset --soft|reset --hard|reset HEAD|reset -- a|reset -q --hard HEAD";
    in_parallel(&lines.split('|').collect::<Vec<_>>(), |line| wrong(&env, &[], line));

    // Each worktree has its own.
    let env = daily_env();
    env.steps(&["worktree add -q ../w side"]);
    env.ok(&["-C", "../w", "reset", "-q", "HEAD~1"]);
    assert_eq!(env.read(".git/ORIG_HEAD"), None);
    assert_eq!(env.git(&["-C", "../w", "rev-parse", "ORIG_HEAD"]), env.git(&["rev-parse", "side@{1}"]));
}

/// What the standard for patterns leaves open. On macOS, Git uses the library of the system, which reads these in its own way.
/// Veyra reads them on every system as Git does on the others.
const OPEN_PATTERNS: [&str; 7] = [r"\(ab\) \1", r"(ab) \1", r"\<foo\>", r"\bfoo", r"\d", "main() {", r"^\w$"];

/// Git's basic patterns are the default. Options and settings choose another kind.
#[test]
fn grep_reads_patterns_as_git_does() {
    require_git!();
    let env = Env::new();
    let text = "one\ntwo\none|two\na+b\naab\nab ab\n(x)\nfoo\nfoobar\na foo b\nFoo\n7\nxa\nfn main() {\na{2}\n";
    env.commit_file("t", text, "t");
    env.commit_file("u", "one more\n", "u");
    let mut lines: Vec<String> = Vec::new();
    let patterns = [
        "one|two",
        r"one\|two",
        "a+b",
        r"a\+b",
        "(x)",
        r"\(x\)",
        r"\(ab\) \1",
        "(ab) \\1",
        "a{2}",
        r"a\{2\}",
        "^a",
        "b$",
        r"\<foo\>",
        r"\bfoo",
        "[[:digit:]]",
        r"\d",
        "fo*b",
        "*a",
        "[a",
        "a\\",
        "nothing",
        "main() {",
        "main()",
        "^(one|two)$",
        "f(?=o)",
        "(?<=x)a",
        r"^\w$",
    ];
    assert!(OPEN_PATTERNS.iter().all(|pattern| patterns.contains(pattern)));
    for pattern in patterns {
        if cfg!(target_os = "macos") && OPEN_PATTERNS.contains(&pattern) {
            continue;
        }
        lines.extend(["", "-E", "-F", "-P", "-w", "-w -E", "-i", "-i -P"].map(|kind| format!("{kind}\t{pattern}")));
    }
    // The last one wins.
    lines.extend(["-G", "-E -G", "-G -E", "-F -E", "-E -F", "-P -E", "-E -P"].map(|kind| format!("{kind}\tone|two")));
    lines.extend(["basic", "extended", "perl"].map(|kind| format!("--{kind}-regexp\tone|two")));
    lines.push("--fixed-strings\tone|two".to_owned());
    lines.extend(["", "-E", "-F", "-P", "-w"].map(|kind| format!("{kind}\tone\ntwo")));
    for setting in
        ["patternType=basic", "patternType=extended", "patternType=fixed", "patternType=perl", "patternType=default"]
    {
        for more in ["", " -c grep.extendedRegexp=true"] {
            lines.extend(["", " -G", " -E", " -F"].map(|kind| format!("-c grep.{setting}{more} grep{kind}\tone|two")));
        }
    }
    lines.extend(["true", "false"].map(|value| format!("-c grep.extendedRegexp={value} grep\tone|two")));
    lines.extend(["", " -E"].map(|kind| format!("-c grep.patternType=Extended grep{kind}\tone|two")));

    let run = |line: &String, veyra: bool| {
        let (options, pattern) = line.split_once('\t').unwrap();
        let mut args: Vec<&str> = options.split_whitespace().collect();
        if args.first() != Some(&"-c") {
            args.insert(0, "grep");
        }
        // (Veyra takes the pattern without `-e`.)
        args.extend(["-n", pattern]);
        let out = tool(&env, veyra, &args).output().unwrap();
        let is_refused = out.status.code() != Some(1) || String::from_utf8_lossy(&out.stderr).contains("error:");
        (out.status.success(), is_refused, String::from_utf8_lossy(&out.stdout).into_owned())
    };
    in_parallel(&lines, |line| {
        let [veyra, git] = [true, false].map(|veyra| run(line, veyra));
        (veyra != git).then(|| format!("{line}\n  veyra: {veyra:?}\n  git:   {git:?}")).into_iter().collect()
    });

    // What isn't found may have worked before 1.4.
    let out = env.veyra(&["grep", "three|two"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code() == Some(1) && said.contains("grep -E"), "{said}");
    for args in
        [&["grep", "-G", "three|two"] as &[&str], &["grep", "three"], &["-c", "grep.patternType=basic", "grep", "3|2"]]
    {
        let out = env.veyra(args).output().unwrap();
        assert!(out.status.code() == Some(1) && out.stderr.is_empty(), "{args:?}");
    }
}
