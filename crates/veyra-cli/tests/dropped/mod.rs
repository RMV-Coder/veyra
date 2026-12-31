//! Whatever is on the command line is used or refused, but never left out without a word.

use super::*;

impl Env {
    /// Merged branches `m1`, `m2` and `m3`, the unmerged `un`, light tags `t1` and `t2`, the annotated `v1`, and a remote.
    fn with_names() -> Env {
        let env = Env::new();
        env.steps(&[
            "f=one",
            "d/g=one",
            "add .",
            "commit -qm c1",
            "tag t1",
            "tag -a v1 -m first",
            "f=two",
            "commit -qam c2",
        ]);
        env.steps(&["branch m1", "branch m2 HEAD~1", "branch m3", "tag t2"]);
        env.steps(&["switch -qc un", "f=three", "commit -qam c3", "switch -q main"]);
        env.steps(&["init -q --bare ../remote.git", "remote add origin ../remote.git"]);
        env
    }

    fn refs(&self) -> String {
        self.git(&["for-each-ref", "--exclude=refs/veyra"])
    }
}

#[test]
fn every_named_branch_and_tag_is_deleted_as_in_git() {
    require_git!();
    let start = Env::with_names();
    let mut wrong = Vec::new();
    for command in [
        "tag -d t1 t2",
        "tag -d t1 v1 t2",
        "tag -d nope t1 nope2 t2",
        "tag -d nope",
        "tag -d nope nope2",
        "tag -d",
        "branch -d m1 m2",
        "branch -d m1",
        "branch -d nope un m1 main m2",
        "branch -d un",
        "branch -d",
        "branch -D un nope m1",
        "branch -D un m1 m2 m3",
        "branch -d -v m1 m2",
        "branch -d -q m1 m2",
    ] {
        let (git, veyra) = (start.copy(), start.copy());
        let before = veyra.refs();
        let operations = veyra.operations().len();
        let [g, v] = [git.run(&format!("g {command}")), veyra.run(&format!("v {command}"))];
        if (g.status.success(), git.refs()) != (v.status.success(), veyra.refs()) {
            wrong.push(format!("{command}: {:?} and {:?}\n{}", g.status, v.status, veyra.refs()));
            continue;
        }
        let said = String::from_utf8_lossy(&v.stderr);
        for name in command.split(' ').filter(|name| name.starts_with("nope")) {
            assert!(said.contains(&format!("'{name}' not found")), "{command}: {said}");
        }
        if veyra.refs() != before {
            assert_eq!(veyra.operations().len(), operations + 1, "{command}");
            veyra.ok(&["undo"]);
            assert_eq!(veyra.refs(), before, "{command}");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // Veyra's own names for it, and a name that is there twice.
    for (command, gone) in [
        ("tag delete t1 t2", "t1 t2"),
        ("branch delete m1 m2", "m1 m2"),
        ("branch delete -f un m1", "un m1"),
        ("tag -d t1 t1", "t1"),
    ] {
        let env = start.copy();
        let out = env.run(&format!("v {command}"));
        assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
        let refs = env.refs();
        assert!(gone.split(' ').all(|name| !refs.contains(&format!("/{name}\n"))), "{command}: {refs}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), gone.split(' ').count(), "{command}");
    }

    // An agent confirms all of them at once.
    let out = start.veyra(&["branch", "-D", "un", "m1"]).env("VEYRA_AGENT", "1").output().unwrap();
    assert!(!out.status.success() && start.refs().contains("/m1\n"));
}

#[test]
fn what_a_command_cannot_use_is_refused() {
    require_git!();
    let env = Env::with_names();
    env.write("f", "changed\n");
    let before = format!("{}{}", env.refs(), env.marked_state());
    let settings = std::fs::read(env.repo.join(".git/config")).unwrap();
    let mut wrong = Vec::new();
    for command in [
        // Too many names.
        "tag new HEAD extra",
        "tag list extra",
        "tag create new HEAD extra",
        "branch new HEAD extra",
        "branch create new HEAD extra",
        "branch -m m1 m9 extra",
        "branch rename m1 m9 extra",
        "branch compare m1 m2 extra",
        "remote remove origin extra",
        "remote add other url extra",
        "worktree remove a b",
        "worktree add ../si-wt m1 extra",
        "stash drop 0 1",
        "stash pop 0 1",
        "stash apply 0 1",
        "stash show 0 1",
        "stash list extra",
        "stash clear extra",
        "switch m1 extra",
        "rebase m1 m2 extra",
        "blame f HEAD",
        "undo tag extra",
        "redo extra",
        "mv f a b",
        "describe HEAD extra",
        "shortlog HEAD extra",
        "merge-base HEAD m1 m2",
        "notes show HEAD extra",
        "op show 1 2",
        "checkpoint diff 1 2",
        "update-ref -d refs/tags/t1 t1 extra",
        "sparse list extra",
        "config --unset user.name extra",
        "config --list user.name",
        "init a b",
        // Options that belong to something else.
        "tag -d t1 -m x",
        "tag -d t1 -a",
        "tag -d t1 -s",
        "tag -d t1 -f",
        "tag -a",
        "tag -m x",
        "tag -F f",
        "tag -f",
        "tag -s",
        "branch -d -a m1",
        "branch -d -m m1 m9",
        "branch -a new",
        "branch -m -a m1 m9",
        "switch -c new -d",
        "checkout -b new HEAD~1 -- f",
        "checkout -b new -- f",
        "add -A -u",
        "merge --abort -m x",
        "merge --abort -s ours",
        "merge --quit -m x",
        "merge --quit --squash",
        "merge --continue --no-ff",
        "merge --continue -X ours",
        "merge --continue --autostash",
        "merge --abort --assist",
        "cherry-pick --abort un",
        "cherry-pick --continue un",
        "cherry-pick --skip un",
        "cherry-pick --quit un",
        "cherry-pick --abort -n",
        "cherry-pick --quit -x",
        "cherry-pick --continue -m 1",
        "revert --abort un",
        "revert -x HEAD",
        "rebase --continue --onto un",
        "rebase --abort -i",
        "rebase --skip --autostash",
        "rebase --quit --fork-point",
        "clone ../remote.git ../clone --scope a --sparse b",
        "diff --semantic --stat",
        "diff --semantic --name-only",
        "diff --semantic -U5",
        "diff --name-only --name-status",
        "describe --dirty HEAD",
        "grep --cached one HEAD",
        "format-patch --stdout -o ../out HEAD~1",
        "worktree add --detach -b new ../si-wt",
        "verify --history --provenance",
        "verify --provenance -n 5",
        "sparse set --scope a d",
        "sparse set --scope a --no-cone",
        "config --list --unset user.name",
        "undo tag --op 1",
        "ai explain HEAD --staged",
        "intent create --title x --guard-message y",
        "commit --split --allow-empty",
    ] {
        let out = env.run(&format!("v {command}"));
        if out.status.code() != Some(2) || out.stderr.is_empty() {
            wrong.push(format!("{command}: {:?}", out.status.code()));
        }
        assert_eq!(format!("{}{}", env.refs(), env.marked_state()), before, "{command}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(std::fs::read(env.repo.join(".git/config")).unwrap(), settings);
    assert!(!env.repo.join("../clone").exists() && !env.repo.join("../out").exists());

    let out = env.run("v merge -s ours -X subtree=d un");
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("-X"));
    // What says nothing new is fine.
    for command in ["branch -v m9", "commit --allow-empty -qm x --no-gpg-sign -S --no-gpg-sign", "tag -f t1 HEAD"] {
        let out = env.run(&format!("v {command}"));
        assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// `-S` counts also for the commit that concludes a cherry-pick.
#[test]
fn a_cherry_pick_is_concluded_with_the_signature_that_is_asked_for() {
    require_git!();
    let env = Env::with_names();
    env.steps(&["f=mine", "commit -qam mine", "config gpg.program no-such-program"]);
    env.go(&["v cherry-pick un", "fix"]);
    let head = env.git(&["rev-parse", "HEAD"]);
    assert!(!env.run("v commit -S -m picked").status.success(), "nothing can sign here");
    assert_eq!(env.git(&["rev-parse", "HEAD"]), head);
    env.ok(&["commit", "-m", "picked"]);
    env.git(&["config", "commit.gpgSign", "true"]);
    env.git(&["reset", "-q", "--hard", head.trim()]);
    env.go(&["v cherry-pick un", "fix"]);
    env.ok(&["commit", "--no-gpg-sign", "-m", "picked"]);
}

#[test]
fn settings_and_init_do_what_is_asked_or_say_so() {
    require_git!();
    let env = Env::with_names();
    env.git(&["config", "user.name", "Local"]);
    assert_eq!(env.ok(&["config", "user.name"]), "Local\n");
    assert_eq!(env.ok(&["config", "--global", "user.name"]), "Test User\n");
    env.git(&["config", "only.here", "x"]);
    assert_eq!(env.run("v config --global only.here").status.code(), Some(1));

    let out = env.run("v init -b other");
    assert!(out.status.success() && String::from_utf8_lossy(&out.stderr).contains("--initial-branch=other"));
    assert_eq!(env.git(&["symbolic-ref", "HEAD"]), "refs/heads/main\n");
    assert!(!env.run("v init --object-format sha256").status.success());
    assert!(env.run("v init --object-format sha1").status.success());
}

/// `--json` where there is none is no reason to fail, but it is said.
#[test]
fn json_is_printed_or_missed() {
    require_git!();
    let env = Env::with_names();
    for (command, has_json) in [
        ("status --json", true),
        ("branch --json", true),
        ("log --json", true),
        ("show v1 --json", false),
        ("tag -d t1 --json", false),
    ] {
        let out = env.run(&format!("v {command}"));
        assert!(out.status.success(), "{command}");
        let is_json = serde_json::from_slice::<serde_json::Value>(&out.stdout).is_ok();
        assert_eq!(is_json, has_json, "{command}");
        assert_eq!(String::from_utf8_lossy(&out.stderr).contains("--json"), !has_json, "{command}");
    }
}

/// `git show`, without the names of the commits that Veyra puts behind their ids.
fn shown(env: &Env, veyra: bool, args: &[&str]) -> String {
    let out = tool(env, veyra, &[&["show"], args].concat()).output().unwrap();
    assert!(out.status.success(), "show {args:?} ({veyra}): {}", String::from_utf8_lossy(&out.stderr));
    let without_names = |line: &str| match line.split_once(" (") {
        Some((commit, _)) if line.starts_with("commit ") => commit.to_owned(),
        _ => line.to_owned(),
    };
    String::from_utf8_lossy(&out.stdout).lines().map(without_names).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_tag_is_shown_with_its_message() {
    require_git!();
    let env = Env::with_names();
    let git = |args: &[&str]| env.git(args);
    git(&["tag", "-a", "long", "-m", "subject", "-m", "body\nof two lines", "HEAD~1"]);
    git(&["tag", "-a", "of-tag", "-m", "a tag of a tag", "long"]);
    git(&["tag", "-a", "of-tree", "-m", "a tree", "HEAD^{tree}"]);
    git(&["tag", "-a", "of-file", "-m", "a file", "HEAD:f"]);
    git(&["tag", "light-file", "HEAD:f"]);
    let head = env.git(&["rev-parse", "HEAD"]);
    let sign = |what| format!("-----{what} SSH SIGNATURE-----");
    for (name, rest) in [
        ("signed", format!("tagger T <t@e> 1700000000 +0200\n\nit is\n{}\nU1NIU0lH\n{}\n", sign("BEGIN"), sign("END"))),
        ("no-tagger", "\nold\n".into()),
        ("no-message", "tagger T <t@e> 1700000000 -0130\n".into()),
    ] {
        let file = env.home.join("tag");
        std::fs::write(&file, format!("object {}\ntype commit\ntag {name}\n{rest}", head.trim())).unwrap();
        let id = git(&["hash-object", "-t", "tag", "-w", "--literally", file.to_str().unwrap()]);
        git(&["update-ref", &format!("refs/tags/{name}"), id.trim()]);
    }
    let id = git(&["rev-parse", "long"]);
    for args in [
        &["v1"][..],
        &["long"],
        &["of-tag"],
        &["of-tree"],
        &["of-file"],
        &["signed"],
        &["no-tagger"],
        &["no-message"],
        &["--stat", "long"],
        &["long", "--", "f"],
        &["of-tag", "long", "HEAD"],
        &["HEAD", "v1", "of-file", "of-tree"],
        &["refs/tags/long"],
        &["long^{tag}"],
        &["long^{}"],
        &["long^{commit}"],
        &["long:f"],
        &["long..HEAD"],
        &["t1", "light-file"],
        &[id.trim()],
    ] {
        assert_eq!(shown(&env, true, args), shown(&env, false, args), "{args:?}");
    }
    assert!(shown(&env, true, &["v1"]).starts_with("tag v1\nTagger: Test User <test@example.com>\nDate:   "));
    // Not compared with Git: 2.55 also shows a commit that changes nothing in the paths, which 2.56 calls a mistake.
    let only_tag = shown(&env, true, &["long", "--", "nowhere"]);
    assert!(
        only_tag.starts_with("tag long\n") && only_tag.ends_with("\n\nsubject\n\nbody\nof two lines"),
        "{only_tag}"
    );
}

#[test]
fn a_format_of_refs_has_only_fields_that_are_there() {
    require_git!();
    let env = Env::with_names();
    env.steps(&[
        "push -q -u origin main",
        "branch -q --set-upstream-to=origin/main m1",
        "branch -q --set-upstream-to=un m2",
    ]);
    env.steps(&[
        "f=more",
        "commit -qam c4",
        "push -q origin main",
        "reset -q --hard HEAD~1",
        "f=mine",
        "commit -qam mine",
    ]);
    env.steps(&["branch gone", "branch -q --set-upstream-to=m3 gone", "branch -qD m3", "branch same", "branch ahead"]);
    env.steps(&["branch -q --set-upstream-to=same ahead"]);
    let mut wrong = Vec::new();
    for format in [
        "%(refname) %(refname:short) %(objectname) %(objectname:short) %(objecttype) %(subject)",
        "%(refname:short)|%(upstream)|%(upstream:short)",
        "%(refname:short)|%(upstream:track)|%(upstream:trackshort)",
        "a%%b%41%q%(objecttype)%09x%",
        "",
        "plain",
        // Mistakes, also if there is no ref to print.
        "%(nonsense)",
        "%(refname:nope)",
        "%(upstream:nope)",
        "%(refname",
        "%()",
    ] {
        for patterns in [&["refs/heads", "refs/tags"][..], &["refs/none"]] {
            let format = format!("--format={format}");
            let args = [&["for-each-ref", &format], patterns].concat();
            let [g, v] = [false, true].map(|veyra| tool(&env, veyra, &args).output().unwrap());
            if g.status.success() != v.status.success() || g.stdout != v.stdout {
                let text = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).into_owned();
                wrong.push(format!("{args:?}: {:?}, {:?}\n{}\n{}", g.status, v.status, text(&g), text(&v)));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let out = env.run("v for-each-ref --format=%(refname)%(nonsense)");
    assert!(String::from_utf8_lossy(&out.stderr).contains("%(nonsense)"));
}

#[test]
fn each_commit_of_a_split_gets_the_trailers_that_are_given() {
    require_git!();
    let env = Env::new();
    fake_ai(&env);
    env.commit_file("k", "k\n", "base");
    env.steps(&["a.txt=a", "b.txt=b", "add ."]);
    env.ok(&["commit", "--split", "--yes", "--assisted-by", "A tool", "--trailer", "Some: thing"]);
    for commit in ["HEAD", "HEAD~1"] {
        let message = env.git(&["log", "-1", "--format=%B", commit]);
        assert!(message.contains("Assisted-by: A tool\n") && message.contains("Some: thing\n"), "{message}");
    }
}
