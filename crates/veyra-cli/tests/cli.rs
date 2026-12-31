//! End-to-end tests of the `veyra` binary, using real Git as the compatibility oracle:
//! whatever Veyra writes must pass `git fsck` and agree with `git status` / `git log`.

use std::path::PathBuf;
use std::process::Command;

use assert_cmd::prelude::*;
use predicates::prelude::*;

struct Env {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Env {
    /// A fresh repository with an isolated HOME and no system/global git config.
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        // Git's maintenance goes on in the background after a commit or a push, with files that come and go while a test copies or
        // compares the repository.
        let config = "[user]\n\tname = Test User\n\temail = test@example.com\n[core]\n\tautocrlf = false\n[init]\n\tdefaultBranch = main\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n[receive]\n\tautogc = false\n";
        std::fs::write(home.join(".gitconfig"), config).unwrap();
        let env = Env { _tmp: tmp, home, repo };
        env.veyra(&["init", env.repo.to_str().unwrap()]).assert().success();
        env
    }

    fn apply(&self, cmd: &mut Command) {
        cmd.env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NO_COLOR", "1")
            .env_remove("VEYRA_AGENT")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
    }

    fn veyra(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("veyra").unwrap();
        self.apply(&mut cmd);
        let dir = if self.repo.exists() { self.repo.clone() } else { self.home.clone() };
        cmd.current_dir(dir).args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.veyra(args).output().unwrap();
        assert!(
            out.status.success(),
            "veyra {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        self.apply(&mut cmd);
        let out = cmd.current_dir(&self.repo).args(args).output().expect("git is installed");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn write(&self, path: &str, content: &str) {
        let full = self.repo.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.repo.join(path)).ok()
    }

    fn assert_git_clean_and_valid(&self) {
        self.git(&["fsck", "--strict", "--no-dangling"]);
        assert_eq!(self.git(&["status", "--porcelain"]), "", "git should see a clean worktree");
    }

    fn commit_file(&self, path: &str, content: &str, msg: &str) {
        self.write(path, content);
        self.ok(&["add", path]);
        self.ok(&["commit", "-m", msg]);
    }
}

fn git_available() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

macro_rules! require_git {
    () => {
        if !git_available() {
            eprintln!("skipping: git not installed");
            return;
        }
    };
}

#[test]
fn init_add_commit_produces_a_repository_git_accepts() {
    require_git!();
    let env = Env::new();
    env.write("README.md", "# Hello\n");
    env.write("src/main.rs", "fn main() {}\n");
    env.ok(&["add", "."]);
    let out = env.ok(&["commit", "-m", "feat: initial commit"]);
    assert!(out.contains("(root-commit)"), "{out}");
    assert!(out.contains("2 files changed"), "{out}");
    env.assert_git_clean_and_valid();
    assert_eq!(env.git(&["log", "--format=%s"]).trim(), "feat: initial commit");
    assert_eq!(env.git(&["ls-files"]), "README.md\nsrc/main.rs\n");
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "main");
}

#[test]
fn status_agrees_with_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.commit_file("b.txt", "b\n", "c2");
    env.write("a.txt", "changed\n");
    env.write("c.txt", "new\n");
    std::fs::remove_file(env.repo.join("b.txt")).unwrap();
    env.write("d.txt", "staged\n");
    env.ok(&["add", "d.txt"]);

    let git_short = env.git(&["status", "--porcelain"]);
    assert_eq!(git_short, " M a.txt\n D b.txt\nA  d.txt\n?? c.txt\n");
    let short = env.ok(&["status", "--short"]);
    assert_eq!(short, git_short, "veyra status --short matches git status --porcelain");
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["status", "--json"])).unwrap();
    assert_eq!(json["branch"], "main");
    assert_eq!(json["untracked"], serde_json::json!(["c.txt"]));
    assert_eq!(json["clean"], false);
}

#[test]
fn undo_commit_then_redo() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "1\n", "first");
    env.commit_file("a.txt", "2\n", "second");
    let out = env.ok(&["undo", "commit"]);
    assert!(out.contains("Undid commit"), "{out}");
    assert_eq!(env.git(&["log", "--format=%s"]).trim(), "first");
    // The change is still staged, like `git reset --soft HEAD~1`.
    assert_eq!(env.git(&["status", "--porcelain"]), "M  a.txt\n");
    env.ok(&["redo"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "second\nfirst\n");
    env.assert_git_clean_and_valid();
}

#[test]
fn undo_commit_refuses_when_the_last_operation_is_something_else() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "1\n", "first");
    env.ok(&["branch", "feature"]);
    env.veyra(&["undo", "commit"]).assert().failure().stderr(predicate::str::contains("not a commit"));
}

#[test]
fn reset_hard_is_recoverable_with_undo() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "committed\n", "c1");
    env.write("a.txt", "four hours of uncommitted work\n");
    env.write("notes.txt", "untracked notes\n");
    env.ok(&["reset", "--hard"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("committed\n"));
    assert_eq!(
        env.read("notes.txt").as_deref(),
        Some("untracked notes\n"),
        "reset --hard keeps untracked files, like git"
    );

    env.ok(&["undo"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("four hours of uncommitted work\n"));
    env.git(&["fsck", "--strict"]);
}

#[test]
fn discard_is_recoverable() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "v1\n", "c1");
    env.write("a.txt", "precious edit\n");
    env.ok(&["discard", "a.txt"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("v1\n"));
    env.ok(&["undo"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("precious edit\n"));
}

#[test]
fn switch_and_undo_switch() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "main\n", "on main");
    env.ok(&["switch", "-c", "feature"]);
    env.commit_file("feature.txt", "feature work\n", "on feature");
    env.ok(&["switch", "main"]);
    assert_eq!(env.read("feature.txt"), None);
    assert_eq!(env.git(&["branch", "--show-current"]).trim(), "main");
    env.assert_git_clean_and_valid();

    env.ok(&["undo"]);
    assert_eq!(env.git(&["branch", "--show-current"]).trim(), "feature");
    assert_eq!(env.read("feature.txt").as_deref(), Some("feature work\n"));
    env.assert_git_clean_and_valid();
}

#[test]
fn switch_refuses_to_overwrite_local_changes() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "main\n", "c1");
    env.ok(&["switch", "-c", "other"]);
    env.commit_file("a.txt", "other\n", "c2");
    env.ok(&["switch", "main"]);
    env.write("a.txt", "local edit\n");
    env.veyra(&["switch", "other"]).assert().failure().stderr(predicate::str::contains("would be overwritten"));
    assert_eq!(env.read("a.txt").as_deref(), Some("local edit\n"));
}

#[test]
fn changes_made_with_plain_git_can_be_undone() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "1\n", "veyra commit");
    env.write("a.txt", "2\n");
    env.git(&["commit", "-am", "git commit"]);
    let out = env.ok(&["undo"]);
    assert!(out.contains("external"), "{out}");
    assert_eq!(env.git(&["log", "--format=%s"]).trim(), "veyra commit");
    assert_eq!(env.read("a.txt").as_deref(), Some("2\n"));
}

#[test]
fn checkpoint_restores_an_accidentally_deleted_untracked_file() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.write("draft.md", "unsaved idea\n");
    let out = env.ok(&["checkpoint", "-m", "before cleanup"]);
    assert!(out.contains("Checkpoint"), "{out}");
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let id = list[0]["id"].as_str().unwrap().to_owned();

    std::fs::remove_file(env.repo.join("draft.md")).unwrap();
    env.ok(&["checkpoint", "restore", &id[..8]]);
    assert_eq!(env.read("draft.md").as_deref(), Some("unsaved idea\n"));
}

#[test]
fn checkpoints_survive_aggressive_gc() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.write("only-in-checkpoint.txt", "keep me\n");
    env.ok(&["checkpoint", "-m", "cp"]);
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let tree = list[0]["tree"].as_str().unwrap().to_owned();
    env.git(&["gc", "--prune=now", "--quiet"]);
    env.git(&["cat-file", "-e", &tree]);
    std::fs::remove_file(env.repo.join("only-in-checkpoint.txt")).unwrap();
    let id = list[0]["id"].as_str().unwrap().to_owned();
    env.ok(&["checkpoint", "restore", &id]);
    assert_eq!(env.read("only-in-checkpoint.txt").as_deref(), Some("keep me\n"));
}

#[test]
fn secret_scan_blocks_commits_until_allowed() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    env.write("config.ts", &format!("export const token = '{token}';\n"));
    env.ok(&["add", "config.ts"]);
    env.veyra(&["commit", "-m", "add config"]).assert().failure().stderr(predicate::str::contains("commit blocked"));
    assert_eq!(env.git(&["log", "--format=%s"]).trim(), "c1");
    env.ok(&["commit", "-m", "add config", "--allow-secrets"]);

    let scan = env.veyra(&["security", "scan", "--json"]).output().unwrap();
    assert!(!scan.status.success(), "high-confidence findings make the scan fail");
    let findings: serde_json::Value = serde_json::from_slice(&scan.stdout).unwrap();
    assert_eq!(findings[0]["rule"], "github-token");
    assert!(!String::from_utf8_lossy(&scan.stdout).contains(&token), "secrets are never printed");
    let fp = findings[0]["fingerprint"].as_str().unwrap().to_owned();
    env.ok(&["security", "allow", &fp]);
    env.ok(&["security", "scan"]);
}

#[test]
fn intents_record_why_and_guard_against_regressions() {
    require_git!();
    let env = Env::new();
    env.commit_file("src/payment/service.ts", "if (!req.idempotencyKey) throw new Error('missing key');\n", "c1");
    let created: serde_json::Value = serde_json::from_str(&env.ok(&[
        "intent",
        "create",
        "--json",
        "--title",
        "Prevent duplicate payment processing",
        "--kind",
        "bugfix",
        "--related",
        "PAY-142",
        "--guard-path",
        "src/payment/**",
        "--guard-contains",
        "idempotencyKey",
    ]))
    .unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    env.ok(&["add", ".veyra"]);
    env.ok(&["commit", "-m", "docs: record payment intent", "--intent", &id]);
    assert!(env.git(&["log", "-1", "--format=%B"]).contains(&format!("Intent: {id}")));
    env.ok(&["intent", "verify"]);

    // Removing the mechanism trips the guard.
    env.write("src/payment/service.ts", "createPayment(req);\n");
    env.veyra(&["intent", "verify"]).assert().failure().stdout(predicate::str::contains("POTENTIAL INTENT VIOLATION"));
    env.ok(&["add", "-A"]);
    env.veyra(&["commit", "-m", "refactor payments"])
        .assert()
        .success()
        .stderr(predicate::str::contains("contradict recorded intent"));
    let log = env.ok(&["intent", "log", &id]);
    assert!(log.contains("record payment intent"), "{log}");
}

#[test]
fn fast_forward_and_conflicted_merge_with_abort() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "feature"]);
    env.commit_file("a.txt", "feature\n", "feature change");
    env.ok(&["switch", "main"]);
    let out = env.ok(&["merge", "feature"]);
    assert!(out.contains("Fast-forward"), "{out}");
    env.assert_git_clean_and_valid();

    // Diverge and conflict.
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "topic\n", "topic change");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "main\n", "main change");
    env.veyra(&["merge", "topic"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
    assert!(env.read("a.txt").unwrap().contains("<<<<<<<"));
    assert!(env.git(&["status", "--porcelain"]).contains("UU a.txt"), "git understands the conflict");
    env.ok(&["merge", "--abort"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("main\n"));
    env.assert_git_clean_and_valid();
}

#[test]
fn clean_three_way_merge_creates_a_merge_commit() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "base");
    env.ok(&["switch", "-c", "feature"]);
    env.commit_file("b.txt", "b\n", "add b");
    env.ok(&["switch", "main"]);
    env.commit_file("c.txt", "c\n", "add c");
    env.ok(&["merge", "feature"]);
    assert_eq!(env.git(&["log", "-1", "--format=%p"]).split_whitespace().count(), 2);
    assert_eq!(env.read("b.txt").as_deref(), Some("b\n"));
    env.assert_git_clean_and_valid();
}

#[test]
fn branch_show_current_matches_git() {
    require_git!();
    let env = Env::new();
    let check = || {
        let args = ["branch", "--show-current"];
        let expected = env.git(&args);
        assert_eq!(env.ok(&args), expected);
        let json: serde_json::Value = serde_json::from_str(&env.ok(&["branch", "--show-current", "--json"])).unwrap();
        let branch = expected.strip_suffix('\n');
        assert_eq!(json, serde_json::json!({"branch": branch}));
    };

    check(); // Unborn HEAD still has a branch name.
    env.commit_file("a.txt", "hello\n", "initial");
    check();
    env.git(&["switch", "-c", "feature/nested"]);
    check();
    let args = ["branch", "--show-current", "unused"];
    assert_eq!(env.ok(&args), env.git(&args));
    assert!(env.git(&["branch", "--list", "unused"]).is_empty());
    for flag in ["-d", "-D", "-m"] {
        env.veyra(&["branch", "--show-current", flag, "main"]).assert().code(2);
    }
    env.git(&["switch", "--detach"]);
    check(); // No output, not even a newline.
    env.assert_git_clean_and_valid();
}

#[test]
fn log_numeric_count_matches_git() {
    require_git!();
    let env = Env::new();
    for subject in ["first", "second", "third"] {
        env.commit_file("a", subject, subject);
    }
    for count in ["-2", "-1", "-0", "-10"] {
        let actual = env.ok(&["log", "--oneline", count]);
        let expected = env.git(&["log", "--oneline", count]);
        let ids = |log: &str| log.lines().map(|line| line[..7].to_owned()).collect::<Vec<_>>();
        assert_eq!(ids(&actual), ids(&expected), "log {count}");
    }
    let actual = env.ok(&["-C", ".", "log", "-1", "HEAD~1", "--oneline"]);
    assert_eq!(actual, env.git(&["log", "-1", "HEAD~1", "--oneline"]));
    assert_eq!(env.ok(&["log", "-n", "1", "-2", "--oneline"]), env.ok(&["log", "--oneline", "-n2"]));
    assert_eq!(env.ok(&["log", "-2", "--max-count=1", "--oneline"]), env.ok(&["log", "-n1", "--oneline"]));
    assert_eq!(env.ok(&["log", "--", "-2"]), env.git(&["log", "--", "-2"])); // a path
    env.veyra(&["log", "-2x"]).assert().code(2);
    env.assert_git_clean_and_valid();
}

#[test]
fn log_stat_matches_git() {
    require_git!();
    let env = Env::new();
    // Root commit: the stat is against the empty tree.
    env.write("a.txt", "a\nb\n");
    env.write("b.txt", "x\n");
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "first"]);
    // Modify, delete, add (a path with a space, a deep path, a binary file).
    env.write("a.txt", "a\nB\nc\n");
    env.ok(&["rm", "b.txt"]);
    env.write("with space.txt", &(1..=12).map(|i| format!("{i}\n")).collect::<String>());
    env.write("deep/dir/very-long-file-name-for-alignment.rs", "z\n");
    std::fs::write(env.repo.join("bin.dat"), b"\0\x01").unwrap();
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "second"]);
    // A merge commit (plain `git log --stat` prints no stat for it) and an empty commit.
    env.git(&["switch", "-q", "-c", "side"]);
    env.commit_file("side.txt", "s\n", "side");
    env.git(&["switch", "-q", "main"]);
    env.commit_file("main.txt", "m\n", "main work");
    env.git(&["merge", "-q", "--no-edit", "side"]);
    env.git(&["commit", "-q", "--allow-empty", "-m", "empty"]);
    // Changes large enough to scale the graph, and a path long enough to be shortened.
    let lines = |n: usize, tag: &str| (1..=n).map(|i| format!("{tag}{i}\n")).collect::<String>();
    env.write("big.txt", &lines(300, "b"));
    env.write(&format!("aaaaaaaaaaaa/bbbbbbbbbbbb/cccccccccccc/dddddddddddd/{}.txt", "e".repeat(20)), &lines(40, "e"));
    env.write("a.txt", "a\nB\nC\n");
    env.write("r.txt", &lines(12, "r"));
    env.write("t.txt", &lines(9, "t"));
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "scaled"]);
    env.write("big.txt", &format!("{}{}", lines(150, "b"), lines(70, "n")));
    // +8 -12 and +7 -9 next to a 220-line change: the scaled runs overshoot the scaled total
    // by one, and the side with more changed lines gives a sign up.
    env.write("r.txt", &lines(8, "s"));
    env.write("t.txt", &lines(7, "u"));
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "mixed"]);

    for args in [
        &["log", "--stat"][..],
        &["log", "-1", "--stat"],
        &["log", "--oneline", "--stat"],
        &["log", "--stat", "-n", "3", "HEAD~2"],
    ] {
        let mut git_args = args.to_vec();
        git_args.push("--decorate=short");
        assert_eq!(env.ok(args), env.git(&git_args), "veyra {args:?}");
    }

    // --json --stat adds a `stat` object per commit (null for merges).
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["--json", "log", "--stat", "-n", "4"])).unwrap();
    let stat = &json[0]["stat"];
    assert_eq!(stat["files_changed"], 3);
    assert_eq!(stat["insertions"], 85);
    assert_eq!(stat["deletions"], 171);
    assert_eq!(stat["files"][0]["path"], "big.txt");
    assert_eq!(stat["files"][0]["binary"], false);
    assert!(json[3]["stat"].is_null(), "merge commit: {}", json[3]);
    let plain: serde_json::Value = serde_json::from_str(&env.ok(&["--json", "log", "-1"])).unwrap();
    assert!(plain[0].get("stat").is_none(), "no stat field without --stat");

    env.veyra(&["log", "--graph", "--stat"]).assert().code(2);
    env.assert_git_clean_and_valid();
}

/// Import a history with `git fast-import`, which takes any dates and parents. One commit per line:
/// `<branch> <subject> <seconds> <parents, joined by '+'> <changes>`. A change is `path=content`,
/// `path+x=content` (executable), `path!` (deleted) or `Key:value` (a trailer).
fn import_history(env: &Env, history: &str) {
    use std::io::Write;
    let mut stream = String::new();
    let mut subjects = Vec::new();
    for line in history.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let mut words = line.split_whitespace();
        let (branch, subject) = (words.next().unwrap(), words.next().unwrap());
        let (seconds, parents) = (words.next().unwrap().parse::<i64>().unwrap(), words.next().unwrap());
        let (mut message, mut changes) = (format!("{subject}\n"), String::new());
        for word in words {
            if let Some((key, value)) = word.split_once(':') {
                message += &format!("\n{key}: {value}\n");
            } else if let Some(path) = word.strip_suffix('!') {
                changes += &format!("D {path}\n");
            } else {
                let (path, content) = word.split_once('=').unwrap();
                let (mode, path) = path.strip_suffix("+x").map_or(("100644", path), |path| ("100755", path));
                changes += &format!("M {mode} inline {path}\ndata {}\n{content}\n", content.len() + 1);
            }
        }
        subjects.push(subject);
        stream += &format!("commit refs/heads/{branch}\nmark :{}\n", subjects.len());
        stream += &format!("committer Test User <test@example.com> {} +0000\n", 1_700_000_000 + seconds);
        stream += &format!("data {}\n{message}", message.len());
        for (i, parent) in parents.split('+').filter(|parent| *parent != "-").enumerate() {
            let mark = subjects.iter().position(|subject| *subject == parent).expect("a commit above") + 1;
            stream += &format!("{} :{mark}\n", if i == 0 { "from" } else { "merge" });
        }
        stream += &changes;
    }
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    cmd.current_dir(&env.repo).args(["fast-import", "--quiet"]).stdin(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stream.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success(), "git fast-import");
    env.git(&["reset", "-q", "--hard"]);
}

/// Several branches with merges, an unrelated history, and commits of the same second.
fn branchy_history(env: &Env) {
    import_history(
        env,
        "main   c1  100  -         a.txt=1 b.txt=1 dir/x.txt=1
         main   c2  200  c1        a.txt=2 Intent:int-1
         side   s1  300  c2        side.txt=1
         main   c3  300  c2        a.txt=3 dir/x.txt=2
         side   s2  400  s1        side.txt=2 dir/x.txt=2 Intent:int-1
         main   m1  500  c3+s2     side.txt=2
         main   c4  600  m1        b.txt! Intent:int-1
         topic  t1  600  c3        dir/y.txt=1
         topic  t2  700  t1        dir/x.txt=3 dir/y.txt+x=1
         main   m2  800  c4+t2     dir/x.txt=4 dir/y.txt+x=1
         main   c5  800  m2        a.txt=5 Intent:int-2
         other  r1  150  -         z.txt=1
         other  r2  850  r1        z.txt=2
         side   s3  900  s2        side.txt=3
         octo   o1  950  c5+s3+r2  side.txt=3 z.txt=2
         empty  e1  960  c5",
    );
    env.git(&["tag", "-a", "v1", "-m", "v1", "main~4"]);
}

/// The commits that `veyra log <args>` shows in the directory `dir`, by subject.
fn logged_in(env: &Env, dir: &str, args: &[&str]) -> Vec<String> {
    let out = env.veyra(&[&["--json", "log"], args].concat()).current_dir(env.repo.join(dir)).output().unwrap();
    assert!(out.status.success(), "veyra log {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    let commits: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    commits.as_array().unwrap().iter().map(|c| c["summary"].as_str().unwrap().to_owned()).collect()
}

/// Check that `veyra log <args>` shows the commits of `git log <args>`, in the same order.
fn assert_logs_like_git_in(env: &Env, dir: &str, args: &[&str]) {
    let git = git_in(env, &env.repo.join(dir), &[&["log", "--format=%s"], args].concat());
    assert_eq!(logged_in(env, dir, args), git.lines().collect::<Vec<_>>(), "log {args:?} in {dir:?}");
}

/// Check that `veyra log <args>` prints what `git log <args>` prints, to the last character.
fn assert_prints_like_git(env: &Env, args: &[&str]) {
    let git = env.git(&[&["log", "--decorate=short"], args].concat());
    assert_eq!(env.ok(&[&["log"], args].concat()), git, "veyra log {args:?}");
}

/// The commits of a graph by subject: the last word of a line.
fn graph_subjects(graph: &str) -> Vec<&str> {
    graph.lines().filter(|line| line.contains('*')).map(|line| line.split_whitespace().last().unwrap()).collect()
}

/// What a graph draws before the commits.
fn graph_lanes(graph: &str) -> Vec<&str> {
    graph.lines().map(|line| line.split(char::is_alphanumeric).next().unwrap()).collect()
}

/// Check that `veyra log --graph <args>` shows the commits of `git log --graph <args>`, in the same order.
fn assert_graph_like_git(env: &Env, args: &[&str]) {
    let args = [&["--graph"], args].concat();
    let git = env.git(&[&["log", "--format=%s"], &args[..]].concat());
    let graph = env.ok(&[&["log"], &args[..]].concat());
    assert_eq!(graph_subjects(&graph), graph_subjects(&git), "log {args:?}\n{graph}\n{git}");
    assert_eq!(logged_in(env, "", &args), graph_subjects(&git), "--json log {args:?}");
}

#[test]
fn log_ranges_match_git() {
    require_git!();
    let env = Env::new();
    branchy_history(&env);
    for args in [
        &["side..main"][..],
        &["main..side"],
        &["..side"],
        &["side.."],
        &["HEAD~2..HEAD"],
        &["HEAD~2.."],
        &["@~1..@"],
        &["v1..topic"], // an annotated tag
        &["other..main"],
        &["main..main"],
        &["side...main"],
        &["main...side"],
        &["octo...topic"],
        &["main...other"],
        &["HEAD~1..."],
        &["...side"],
        &["..."],
        &["^HEAD~2", "HEAD"],
        &["HEAD", "^side"],
        &["octo", "^main", "^side"],
        &["^HEAD~2"], // no commits: HEAD is only the default if there are no revisions at all
        &["main", "side"],
        &["side", "main"],
        &["topic", "main~2", "side"],
        &["main..side", "side..main"],
        &["HEAD~1..main", "other"],
        &["octo^@"],
        &["octo^!"],
        &["octo^-"],
        &["octo^-2"],
        &["^HEAD~1^@", "HEAD"],
        &["^octo^-3", "octo"],
    ] {
        assert_logs_like_git_in(&env, "", args);
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn log_options_apply_to_ranges() {
    require_git!();
    let env = Env::new();
    branchy_history(&env);
    for revisions in [&["side..main"][..], &["topic...side"], &["^HEAD~3", "HEAD", "side"], &["--all", "^main~1"]] {
        for options in [&[][..], &["--oneline", "-n", "2"], &["--stat"]] {
            assert_prints_like_git(&env, &[options, revisions].concat());
        }
        for options in [&[][..], &["-n", "3"]] {
            assert_graph_like_git(&env, &[options, revisions].concat());
        }
        // Git finds a trailer as a line of the message.
        for options in [&[][..], &["-n", "1"], &["--graph", "-n", "2"]] {
            let args = [&["--trailer", "Intent=int-1"], options, revisions].concat();
            let git = env.git(&[&["log", "--format=%s", "--grep=^Intent: int-1$"], options, revisions].concat());
            let git: Vec<&str> = git.lines().map(|line| line.trim_start_matches(['*', '|', ' '])).collect();
            assert_eq!(logged_in(&env, "", &args), git, "--json log {args:?}");
            if options.contains(&"--graph") {
                assert_eq!(graph_subjects(&env.ok(&[&["log"], &args[..]].concat())), git, "log {args:?}");
            }
        }
    }
    // A graph has no lines to the commits that a range leaves out.
    let graph = env.ok(&["log", "--graph", "side..main~2", "other"]);
    assert_eq!(graph_subjects(&graph), ["r2", "r1", "c4", "m1", "c3"], "{graph}");
    assert_eq!(graph_lanes(&graph), ["* "; 5], "{graph}");
    env.assert_git_clean_and_valid();
}

#[test]
fn log_paths_match_git() {
    require_git!();
    let env = Env::new();
    branchy_history(&env);
    for revisions in [
        &[][..],
        &["octo"],
        &["--all"],
        &["side..main"],
        &["topic..main"], // main's merge of side is like the excluded c3, which must not hide side
        &["main..side"],
        &["topic...side"],
        &["octo", "^topic", "^side"],
    ] {
        for paths in [&["a.txt"][..], &["side.txt"], &["dir"], &["dir/x.txt"], &["dir/y.txt", "z.txt"], &["*.txt"]] {
            assert_logs_like_git_in(&env, "", &[revisions, &["--"], paths].concat());
        }
    }
    for args in [
        &["--", "gone.txt"][..],
        &["--", "b.txt"],      // deleted on main
        &["empty", "--", "."], // all paths, but not the empty commit
        &["topic", "--", "dir/?.txt"],
        &["octo^!", "--", "side.txt"],
    ] {
        assert_logs_like_git_in(&env, "", args);
    }
    for args in [
        &["-n", "2", "main", "--", "dir"][..],
        &["--oneline", "octo", "--", "side.txt", "a.txt"],
        &["--stat", "octo", "--", "dir", "b.txt"], // no stat for the other files
    ] {
        assert_prints_like_git(&env, args);
    }
    for args in [
        &["octo", "--", "dir"][..],
        &["--all", "--", "a.txt", "side.txt"],
        &["-n", "2", "topic..octo", "--", "dir/x.txt", "side.txt"],
    ] {
        assert_graph_like_git(&env, args);
    }
    // The lines of a graph go past the commits that don't change the paths.
    let graph = env.ok(&["log", "--graph", "main", "--", "side.txt", "a.txt"]);
    assert_eq!(graph_subjects(&graph), ["c5", "m1", "s2", "s1", "c3", "c2", "c1"], "{graph}");
    assert_eq!(graph_lanes(&graph), ["* ", "* ", "|\\", "| * ", "| * ", "* | ", "|/", "* ", "* "], "{graph}");
    // Paths are relative to the current directory.
    for args in [&["--", "x.txt"][..], &["main", "--", "../a.txt"], &["--", "."], &["--", "a.txt"]] {
        assert_logs_like_git_in(&env, "dir", args);
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn log_symmetric_differences_match_git() {
    require_git!();
    let env = Env::new();
    import_history(
        &env,
        "main   c1  100  -        a.txt=1
         main   c2  200  c1       a.txt=2
         main   c3  300  c2       b.txt=1
         main   c4  400  c3       b.txt=2
         side   s1  500  c1       a.txt=3
         side   m1  600  c1+s1
         side   m2  700  m1+c3
         left   l1  800  c4       b.txt=3
         right  r1  800  c4       a.txt=4
         left   l2  900  l1+r1    a.txt=4
         right  r2  900  r1+l1    a.txt=5",
    );
    for args in [
        &["left...right"][..], // two merge bases, l1 and r1
        &["left...right", "--", "a.txt"],
        &["left...right", "side"],
        // m1 has the a.txt of c1. That is before the merge base c3, so it must not hide that s1 changed it.
        &["side...main", "--", "a.txt"],
        &["main...side", "--", "a.txt", "b.txt"],
        &["side", "^main", "--", "a.txt"], // without a merge base to look for, Git goes on with c1 only
    ] {
        assert_logs_like_git_in(&env, "", args);
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn log_takes_paths_without_dashes() {
    require_git!();
    let env = Env::new();
    branchy_history(&env);
    for (dir, args) in [
        ("", &["a.txt"][..]),
        ("", &["main~1", "dir"]),
        ("", &["side..main", "a.txt", "dir/x.txt"]),
        ("", &["octo", "*.txt"]),
        ("dir", &["x.txt"]),
        ("dir", &[".."]),
    ] {
        assert_logs_like_git_in(&env, dir, args);
    }
    for (args, message) in [
        (&["nosuch.txt"][..], "unknown revision 'nosuch.txt'"),
        (&["main", "nosuch.txt"], "unknown revision 'nosuch.txt'"),
        (&["a.txt", "main"], "'main' is not a path in the working tree"),
    ] {
        let stderr = predicate::str::contains(message).and(predicate::str::contains("`--`"));
        env.veyra(&[&["log"], args].concat()).assert().code(1).stderr(stderr);
    }
    for args in [&["--", ".", ":!a.txt"][..], &[".", ":!a.txt"], &[":!a.txt"], &["main~1", ":(exclude,glob)*"]] {
        assert_logs_like_git_in(&env, "", args);
    }
    // What is before `--` is never a path.
    let stderr = predicate::str::contains("unknown revision 'a.txt'");
    env.veyra(&["log", "a.txt", "--", "b.txt"]).assert().code(1).stderr(stderr);
    // A name that is both is a revision, as it was when `log` only took revisions. (Git refuses it.)
    env.write("side", "a file\n");
    assert_eq!(logged_in(&env, "", &["side"]), ["s3", "s2", "s1", "c2", "c1"]);
}

#[test]
fn log_without_commits() {
    require_git!();
    let env = Env::new();
    env.write("a.txt", "a\n");
    for args in [&[][..], &["a.txt"], &["--", "a.txt"]] {
        let stderr = predicate::str::contains("your current branch 'main' does not have any commits yet");
        env.veyra(&[&["log"], args].concat()).assert().code(1).stderr(stderr);
    }
    assert_eq!(env.ok(&["log", "--all"]), env.git(&["log", "--all"]));
}

#[test]
fn log_names_the_part_of_a_range_that_is_unknown() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.commit_file("a.txt", "b\n", "c2");
    for (args, message) in [
        (&["nope"][..], "unknown revision 'nope'"),
        (&["nope..HEAD"], "unknown revision 'nope'"),
        (&["HEAD..nope"], "unknown revision 'nope'"),
        (&["HEAD~1...nope"], "unknown revision 'nope'"),
        (&["^nope", "HEAD"], "unknown revision 'nope'"),
        (&["HEAD~7.."], "unknown revision 'HEAD~7'"),
        (&["nope^!"], "unknown revision 'nope'"),
        (&["HEAD^-2"], "'HEAD' has no parent 2"),
        (&["HEAD:a.txt"], "'HEAD:a.txt' does not point to a commit"),
    ] {
        env.veyra(&[&["log"], args].concat()).assert().code(1).stderr(predicate::str::contains(message));
    }
    // Where a single revision is needed, a range is not an unknown one.
    for range in ["HEAD~1..HEAD", "HEAD~1...HEAD", "^HEAD"] {
        let message = format!("'{range}' is a range of commits, but a single revision is needed here");
        env.veyra(&["rev-parse", range]).assert().code(1).stderr(predicate::str::contains(message));
    }
}

#[test]
fn shortlog_ranges_match_git() {
    require_git!();
    let env = Env::new();
    branchy_history(&env);
    for range in ["side..main", "..side", "side..", "side...main", "octo^!", "octo^-", "octo", "v1..octo"] {
        assert_eq!(env.ok(&["shortlog", range]), env.git(&["shortlog", range]), "shortlog {range}");
    }
}

#[test]
fn branches_tags_and_log() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "first");
    env.ok(&["branch", "create", "topic"]);
    env.ok(&["tag", "v1.0.0"]);
    env.ok(&["tag", "-a", "v1.0.1", "-m", "release"]);
    assert_eq!(env.git(&["tag"]), "v1.0.0\nv1.0.1\n");
    assert_eq!(env.git(&["cat-file", "-t", "v1.0.1"]).trim(), "tag");
    let oneline = env.ok(&["log", "--oneline"]);
    assert!(
        oneline.contains("HEAD -> main") && oneline.contains("tag: v1.0.0") && oneline.contains("topic"),
        "{oneline}"
    );
    env.ok(&["branch", "-m", "topic", "renamed"]);
    assert!(env.git(&["branch"]).contains("renamed"));
    env.ok(&["branch", "-d", "renamed"]);
    assert!(!env.git(&["branch"]).contains("renamed"));
    env.ok(&["undo"]);
    assert!(env.git(&["branch"]).contains("renamed"), "undo restores deleted branches");
    env.git(&["fsck", "--strict"]);
}

#[test]
fn diff_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "one\ntwo\nthree\n", "c1");
    env.write("a.txt", "one\n2\nthree\n");
    let ours = env.ok(&["diff"]);
    let theirs = env.git(&["diff"]);
    let hunk = |s: &str| s.lines().skip_while(|l| !l.starts_with("@@")).collect::<Vec<_>>().join("\n");
    assert_eq!(hunk(&ours), hunk(&theirs));
    env.ok(&["add", "a.txt"]);
    assert_eq!(hunk(&env.ok(&["diff", "--staged"])), hunk(&env.git(&["diff", "--staged"])));
}

#[test]
fn crlf_handling_matches_git() {
    require_git!();
    let env = Env::new();
    env.ok(&["config", "core.autocrlf", "true"]);
    env.write("win.txt", "line one\r\nline two\r\n");
    env.ok(&["add", "win.txt"]);
    env.ok(&["commit", "-m", "crlf"]);
    // Stored with LF, like git does with autocrlf=true; and git sees nothing modified.
    assert_eq!(env.git(&["cat-file", "-p", "HEAD:win.txt"]), "line one\nline two\n");
    env.assert_git_clean_and_valid();
    env.write("win.txt", "line one\r\nline 2\r\n");
    env.ok(&["reset", "--hard"]);
    assert_eq!(env.read("win.txt").as_deref(), Some("line one\r\nline two\r\n"), "checkout smudges back to CRLF");
}

#[test]
fn clone_a_local_repository() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let target = env.home.join("cloned");
    env.ok(&["clone", env.repo.to_str().unwrap(), target.to_str().unwrap()]);
    assert_eq!(std::fs::read_to_string(target.join("a.txt")).unwrap(), "a\n");
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    let out = cmd.current_dir(&target).args(["log", "--format=%s"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "c1");
}

#[test]
fn explain_and_doctor() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.veyra(&["explain", "reset", "--hard"]).assert().success().stdout(predicate::str::contains("Destructive"));
    let doc: serde_json::Value = serde_json::from_str(&env.ok(&["doctor", "--json"])).unwrap();
    assert_eq!(doc["fail"], 0);
    assert!(doc["checks"].as_array().unwrap().iter().any(|c| c["name"] == "Integrity" && c["status"] == "pass"));
}

#[test]
fn agent_mode_requires_confirmation_for_destructive_commands() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.veyra(&["reset", "--hard"])
        .env("VEYRA_AGENT", "1")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--yes"));
    env.veyra(&["reset", "--hard", "--yes"]).env("VEYRA_AGENT", "1").assert().success();
}

#[test]
fn op_log_lists_operations_newest_first() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let ops: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let kinds: Vec<&str> = ops.as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["commit", "add"]);
}

/// A bare repository next to `env.repo`, registered as `origin`.
fn bare_origin(env: &Env) -> PathBuf {
    let bare = env.home.join("origin.git");
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    assert!(cmd.args(["init", "--bare", "-b", "main"]).arg(&bare).output().unwrap().status.success());
    env.ok(&["remote", "add", "origin", bare.to_str().unwrap()]);
    bare
}

fn git_in(env: &Env, dir: &std::path::Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    let out = cmd.current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The summary of the newest journal entry of `kind`.
fn latest_summary(env: &Env, kind: &str) -> String {
    let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    log.as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == kind)
        .and_then(|o| o["summary"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn fetch_journal_counts_only_refs_that_changed() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "one\n", "c1");
    env.ok(&["push", "-u"]);
    env.git(&["branch", "side"]);
    env.ok(&["push", "origin", "side"]);
    env.git(&["fetch", "-q", "origin"]);

    // Nothing changed: the journal must not claim any ref was updated.
    let out = env.ok(&["fetch", "origin"]);
    let summary = latest_summary(&env, "fetch");
    assert!(summary.contains("0 ref(s) updated"), "{summary}");
    assert!(!out.contains("up-to-date  "), "unchanged refs should not be listed: {out}");

    // Someone advances one of the two branches: exactly one ref changed.
    let other = env.home.join("other");
    git_in(&env, &env.home, &["clone", "-q", bare.to_str().unwrap(), other.to_str().unwrap()]);
    std::fs::write(other.join("a.txt"), "theirs\n").unwrap();
    git_in(&env, &other, &["commit", "-qam", "their change"]);
    git_in(&env, &other, &["push", "-q", "origin", "main"]);
    env.ok(&["fetch", "origin"]);
    let summary = latest_summary(&env, "fetch");
    assert!(summary.contains("1 ref(s) updated"), "{summary}");

    // Undo of a ref-changing fetch still restores the previous tracking ref.
    let before = env.git(&["rev-parse", "refs/remotes/origin/main"]);
    env.ok(&["undo"]);
    let after = env.git(&["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(before, after, "undo should move origin/main back");
}

#[test]
fn push_creates_and_fast_forwards_branches_on_a_bare_remote() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "one\n", "c1");
    env.commit_file("src/b.rs", "fn b() {}\n", "c2");

    let out = env.ok(&["push", "-u"]);
    assert!(out.contains("[new branch]"), "{out}");
    assert!(out.contains("set up to track 'origin/main'"), "{out}");
    assert_eq!(git_in(&env, &bare, &["log", "--format=%s", "main"]), "c2\nc1\n");
    git_in(&env, &bare, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(env.git(&["rev-parse", "origin/main"]), env.git(&["rev-parse", "main"]), "remote-tracking ref updated");
    assert_eq!(env.git(&["config", "branch.main.remote"]).trim(), "origin");

    env.commit_file("a.txt", "two\n", "c3");
    let out = env.ok(&["push"]);
    assert!(out.contains(".."), "fast-forward shows old..new: {out}");
    assert_eq!(git_in(&env, &bare, &["log", "-1", "--format=%s", "main"]).trim(), "c3");
    git_in(&env, &bare, &["fsck", "--strict", "--no-dangling"]);
    assert!(env.ok(&["push"]).contains("[up to date]"));
}

#[test]
fn push_rejects_non_fast_forward_unless_leased_or_forced() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "one\n", "c1");
    env.ok(&["push", "-u"]);
    // Someone else pushes c2 to the remote.
    let other = env.home.join("other");
    git_in(&env, &env.home, &["clone", "-q", bare.to_str().unwrap(), other.to_str().unwrap()]);
    std::fs::write(other.join("a.txt"), "theirs\n").unwrap();
    git_in(&env, &other, &["commit", "-qam", "their change"]);
    git_in(&env, &other, &["push", "-q", "origin", "main"]);
    // We rewrite our history locally.
    env.ok(&["commit", "--amend", "-m", "c1 amended"]);

    env.veyra(&["push"]).assert().failure().stdout(predicate::str::contains("[rejected]"));
    // Lease is stale: we never fetched their commit.
    env.veyra(&["push", "--force-with-lease"]).assert().failure().stdout(predicate::str::contains("stale info"));
    assert_eq!(git_in(&env, &bare, &["log", "-1", "--format=%s", "main"]).trim(), "their change");

    env.ok(&["fetch"]);
    let out = env.ok(&["push", "--force-with-lease"]);
    assert!(out.contains("forced update"), "{out}");
    assert_eq!(git_in(&env, &bare, &["log", "--format=%s", "main"]), "c1 amended\n");
}

#[test]
fn push_tags_and_delete_branches() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "one\n", "c1");
    env.ok(&["tag", "-a", "v1.0.0", "-m", "first release"]);
    env.ok(&["branch", "topic"]);
    env.ok(&["push", "origin", "main", "topic", "--tags"]);
    assert_eq!(git_in(&env, &bare, &["tag"]), "v1.0.0\n");
    assert_eq!(git_in(&env, &bare, &["cat-file", "-t", "v1.0.0"]).trim(), "tag", "annotated tag object was sent");
    assert!(git_in(&env, &bare, &["branch"]).contains("topic"));

    env.ok(&["push", "origin", "--delete", "topic"]);
    assert!(!git_in(&env, &bare, &["branch"]).contains("topic"));
    git_in(&env, &bare, &["fsck", "--strict", "--no-dangling"]);
}

/// The remotes of [`feature_from_main`]. They are next to the repository, so that a copy has its own.
const REMOTES: [&str; 2] = ["fork", "origin"];

/// On `feature`, which `git switch -c feature origin/main` made, so that `main` is its upstream, with a commit of its own.
/// `theirs` has another one. A push that gets as far as the hook leaves a file.
fn feature_from_main() -> Env {
    let env = Env::new();
    // The repositories get copied, and Git's maintenance goes on in the background, with files that come and go.
    for (key, value) in [
        ("maintenance.auto", "false"),
        ("gc.auto", "0"),
        ("receive.autogc", "false"),
        ("receive.denyDeleteCurrent", "ignore"),
    ] {
        env.git(&["config", "--global", key, value]);
    }
    base_commit(&env);
    for remote in REMOTES {
        let path = format!("../{remote}");
        env.git(&["init", "-q", "--bare", "--template=", &path]);
        env.git(&["remote", "add", remote, &path]);
        env.git(&["push", "-q", "-u", remote, "main"]);
    }
    env.steps(&["switch -qc theirs", "b.txt=theirs", "add b.txt", "commit -qm theirs"]);
    env.steps(&["switch -qc feature origin/main", "a.txt=work", "commit -qam work"]);
    install_hook(&env, "pre-push", "echo ran > hook-ran");
    env
}

/// What became of a push.
struct Pushed {
    ok: bool,
    said: String,
    /// The refs on both remotes, what is known of them here, and the upstreams.
    published: String,
    /// Something changed, there or here (also in the journal), or the hook ran.
    changed: bool,
}

/// `command` by Git or by Veyra, in a copy of `env` and its remotes, after the steps `before`, with `settings` (`key=value`)
/// on top of the config. `VEYRA_AGENT=1` can stand before it.
fn push_in_copy(env: &Env, veyra: bool, before: &[&str], settings: &[&str], command: &str) -> Pushed {
    let copy = env.copy();
    for remote in REMOTES {
        copy_dir(&env.repo.with_file_name(remote), &copy.repo.with_file_name(remote));
    }
    copy.steps(before);
    let published = || {
        let mut out = String::new();
        for (place, refs) in [
            ("origin", copy.repo.with_file_name("origin").join("refs")),
            ("fork", copy.repo.with_file_name("fork").join("refs")),
            ("here", copy.repo.join(".git/refs/remotes")),
        ] {
            exact_files(&refs).iter().for_each(|(name, id)| out += &format!("{place} {name} {id}"));
        }
        let upstreams = copy.git(&["config", "--local", "--get-regexp", r"^branch\."]);
        let mut upstreams: Vec<_> = upstreams.lines().collect();
        upstreams.sort();
        out + &upstreams.join("\n")
    };
    let state = || (published(), if veyra { repo_state(&copy) } else { format!("{:?}", exact_files(&copy.repo)) });
    let start = state();
    let (command, agent) = command.strip_prefix("VEYRA_AGENT=1 ").map_or((command, "0"), |command| (command, "1"));
    let mut cmd = tool(&copy, veyra, &command.split(' ').collect::<Vec<_>>());
    cmd.env("VEYRA_AGENT", agent).env("GIT_CONFIG_COUNT", settings.len().to_string());
    for (i, setting) in settings.iter().enumerate() {
        let (key, value) = setting.split_once('=').unwrap();
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key).env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
    let out = cmd.output().unwrap();
    let end = state();
    Pushed {
        ok: out.status.success(),
        said: format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)),
        changed: end != start,
        published: end.0,
    }
}

/// `None` if a push does the same as in Git: on the remotes, to what is known of them here, and to the upstreams.
fn push_differs_from_git(env: &Env, before: &[&str], settings: &[&str], command: &str) -> Option<String> {
    let [git, veyra] = [false, true].map(|veyra| push_in_copy(env, veyra, before, settings, command));
    let show = |p: &Pushed| format!("{} {}\n{}", p.ok, p.said, p.published);
    ((git.ok, &git.published) != (veyra.ok, &veyra.published))
        .then(|| format!("{before:?} {settings:?} {command}\nveyra: {}\ngit: {}", show(&veyra), show(&git)))
}

/// What happens before a push that is refused, the settings, the command, and what it says or proposes.
type Refusal<'a> = (&'a [&'a str], &'a [&'a str], &'a str, &'a [&'a str]);

/// `None` if Git and Veyra both refuse a push and change nothing, and Veyra says what it should.
fn push_isnt_refused_like_git(env: &Env, (before, settings, command, says): &Refusal) -> Option<String> {
    let [git, veyra] = [false, true].map(|veyra| push_in_copy(env, veyra, before, settings, command));
    let missing: Vec<_> = says.iter().filter(|s| !veyra.said.contains(**s)).collect();
    (git.ok || git.changed || veyra.ok || veyra.changed || !missing.is_empty()).then(|| {
        format!(
            "{before:?} {settings:?} {command}: git {} (changed: {}), veyra {} (changed: {}), doesn't say {missing:?}:\n{}\n{}",
            git.ok, git.changed, veyra.ok, veyra.changed, veyra.said, veyra.published
        )
    })
}

/// A push that doesn't say what it pushes is refused if that isn't clear. It moved `main` before, or deleted it.
#[test]
fn push_refuses_to_guess_like_git() {
    require_git!();
    const BOTH: &[&str] = &["'feature'", "'main'", "`veyra push origin HEAD`", "`veyra push origin HEAD:main`"];
    const NAME_IT: &[&str] = &["`veyra push origin --delete <branch>`"];
    let env = feature_from_main();
    let cases: &[Refusal] = &[
        (&[], &[], "push", BOTH),
        (&[], &[], "push origin", BOTH),
        (&[], &[], "push -u", BOTH),
        (&[], &[], "push --force", BOTH),
        (&[], &[], "push --force-with-lease", BOTH),
        (&[], &[], "push --dry-run", BOTH),
        (&[], &[], "push --json", BOTH),
        (&[], &["push.default=simple"], "push", BOTH),
        (&[], &["branch.feature.pushRemote=fork"], "push origin", BOTH),
        // A branch that was renamed keeps its upstream.
        (&["switch -q main", "branch -qm trunk"], &[], "push", &["'trunk'", "'main'", "`veyra push origin HEAD:main`"]),
        // What `gh pr checkout` makes of a pull request.
        (
            &["config branch.feature.merge refs/pull/12/head"],
            &[],
            "push",
            &["'refs/pull/12/head'", "`veyra push origin HEAD`", "`veyra push origin HEAD:refs/pull/12/head`"],
        ),
        (&["config branch.feature.merge refs/heads/a&b"], &[], "push", &["'a&b'", "`veyra push origin 'HEAD:a&b'`"]),
        // Several upstreams.
        (&[], &["branch.feature.merge=refs/heads/x"], "push", &["'x'", "`veyra push origin HEAD:x`", BOTH[1], BOTH[3]]),
        (&[], &["branch.feature.merge=refs/heads/feature"], "push", BOTH),
        (&[], &["branch.feature.merge=refs/heads/x", "push.default=upstream"], "push", BOTH),
        // The upstream is on another remote than the one that is pushed to.
        (
            &[],
            &["push.default=upstream"],
            "push fork",
            &["push.default is 'upstream'", "'origin'", "`veyra push fork HEAD`"],
        ),
        (&[], &["push.default=tracking", "remote.pushDefault=fork"], "push", &["`veyra push fork HEAD`"]),
        (&[], &["push.default=nothing"], "push", &["push.default is 'nothing'", "`veyra push origin HEAD`"]),
        (&["switch -q main"], &["push.default=nothing"], "push fork", &["`veyra push fork HEAD`"]),
        // Git only knows the values in lower case.
        (&[], &["push.default=CURRENT"], "push", &["push.default is 'CURRENT'", "`veyra config push.default simple`"]),
        (&["switch -q main"], &["push.default="], "push", &["push.default is ''"]),
        (&[], &["remote.origin.push=nosuch"], "push", &["remote.origin.push is 'nosuch'"]),
        (&[], &["remote.origin.push=refs/heads/nosuch"], "push", &["remote.origin.push is 'refs/heads/nosuch'"]),
        (&[], &["remote.origin.push=feature:"], "push", &["remote.origin.push is 'feature:'"]),
        (&["switch -q --detach"], &[], "push", &["detached", "`veyra push origin HEAD:refs/heads/"]),
        (&["switch -q --orphan new"], &[], "push", &["'new' has no commits"]),
        // `--delete` without a name.
        (&[], &[], "push --delete", NAME_IT),
        (&[], &[], "push origin --delete", NAME_IT),
        (&["switch -q main"], &[], "push -d", NAME_IT),
        (&["switch -q main"], &[], "push origin -d", NAME_IT),
        (&["switch -q main"], &["push.default=current"], "push -n -d fork", &["`veyra push fork --delete <branch>`"]),
        (&["switch -q main"], &["remote.origin.push=HEAD"], "push --delete", NAME_IT),
        (&[], &[], "push --delete main", &["`veyra push origin --delete main`"]),
        (&["switch -q main", "tag v1"], &[], "push --delete --tags", &["--delete", "--tags"]),
        (&["tag v1"], &[], "push --delete --tags origin main", &["--delete", "--tags"]),
        // Nothing after the colon.
        (&[], &[], "push origin feature:", &["'feature:'"]),
        (&[], &[], "push origin +feature:", &["'+feature:'"]),
        (&[], &[], "push origin HEAD:", &["'HEAD:'"]),
        (&["switch -q --detach"], &[], "push origin HEAD:", &["'HEAD:'"]),
        (&[], &[], "push origin feature main:", &["'main:'"]),
    ];
    assert_all(cases, |refusal| push_isnt_refused_like_git(&env, refusal));
}

/// What a refused push proposes works as it is, and does the same in Git.
#[test]
fn commands_that_a_refused_push_proposes_work() {
    require_git!();
    let env = feature_from_main();
    let cases: &[Refusal] = &[
        (&[], &[], "push", &["push origin HEAD", "push origin HEAD:main"]),
        (
            &["config branch.feature.merge refs/pull/12/head"],
            &[],
            "push",
            &["push origin HEAD", "push origin HEAD:refs/pull/12/head"],
        ),
        (&[], &["push.default=nothing"], "push fork", &["push fork HEAD"]),
        (&[], &["push.default=upstream"], "push fork", &["push fork HEAD"]),
        (&[], &["push.default=matching"], "push", &["push origin HEAD"]),
        (&[], &["remote.origin.push=refs/heads/*"], "push", &["push origin HEAD"]),
    ];
    assert_all(cases, |(before, settings, command, commands)| {
        let refused = push_in_copy(&env, true, before, settings, command);
        let proposed: Vec<_> = refused.said.split('`').filter_map(|c| c.strip_prefix("veyra ")).collect();
        let pushes: Vec<_> = proposed.into_iter().filter(|c| c.starts_with("push ")).collect();
        if refused.ok || pushes != *commands {
            return Some(format!("{before:?} {settings:?} {command} proposes {pushes:?}:\n{}", refused.said));
        }
        commands.iter().find_map(|command| {
            let pushed = push_in_copy(&env, true, before, settings, command);
            if !pushed.ok || !pushed.changed {
                return Some(format!("{before:?} {settings:?} {command}:\n{}", pushed.said));
            }
            push_differs_from_git(&env, before, settings, command)
        })
    });
}

/// Where a push goes that doesn't say it: `remote.<name>.push`, `push.default`, the upstream and the push remote decide, as in
/// Git. What is named on the command line goes where it is told to.
#[test]
fn push_goes_where_git_sends_it() {
    require_git!();
    const GERRIT: &[&str] = &["remote.origin.push=HEAD:refs/for/main"];
    let env = feature_from_main();
    let cases: &[(&[&str], &[&str], &str)] = &[
        (&[], &["push.default=current"], "push"),
        (&[], &["push.default=current"], "push -u"),
        (&[], &["push.default=current"], "push fork"),
        (&[], &["push.default=upstream"], "push"),
        (&[], &["push.default=tracking"], "push -u"),
        (&["config branch.feature.merge refs/pull/12/head"], &["push.default=upstream"], "push"),
        // With `simple`, to the branch of the same name on another remote than the upstream's.
        (&[], &[], "push fork"),
        (&[], &[], "push -u fork"),
        (&[], &["remote.pushDefault=fork"], "push"),
        (&[], &["branch.feature.pushRemote=fork"], "push"),
        // The upstream has the same name.
        (&["config branch.feature.merge refs/heads/feature"], &[], "push"),
        (&["switch -q main", "merge -q --ff-only feature"], &["push.default=simple"], "push"),
        (&[], GERRIT, "push"),
        (&[], GERRIT, "push -u origin"),
        (&[], GERRIT, "push fork"),
        (&["switch -q --detach"], GERRIT, "push"),
        (&["tag v1"], GERRIT, "push --tags"),
        (&[], &["remote.origin.push=HEAD:refs/for/main", "push.default=nothing"], "push"),
        (&[], &["remote.origin.push=HEAD:refs/heads/x"], "push -u"),
        (&[], &["remote.origin.push=HEAD"], "push"),
        (&[], &["remote.origin.push=theirs", "remote.origin.push=HEAD:refs/for/main"], "push"),
        (&["push -q origin theirs:x"], &["remote.origin.push=+HEAD:x"], "push"),
        (&["push -q origin theirs:x"], &["remote.origin.push=HEAD:x"], "push"),
        // A branch that looks like a refspec that forces another one, and one that has the name of a tag.
        (&["branch -qf main feature", "switch -qc +main"], &["push.default=current"], "push"),
        (&["tag feature main"], &["push.default=current"], "push"),
        // Named on the command line.
        (&[], &[], "push origin HEAD"),
        (&[], &[], "push -u origin HEAD"),
        (&[], &[], "push origin HEAD:main"),
        (&[], &["push.default=nothing"], "push origin feature"),
        (&[], &[], "push origin feature:refs/heads/x theirs"),
        (&["tag v1"], &[], "push --tags origin feature"),
        (&["push -q origin theirs:x"], &[], "push origin --delete x"),
        (&["push -q origin theirs:x"], &[], "push origin :x feature"),
    ];
    assert_all(cases, |(before, settings, command)| push_differs_from_git(&env, before, settings, command));
}

/// Where a push that doesn't say what it pushes does something else than Git's on purpose.
#[test]
fn push_that_names_nothing_differs_from_git_as_documented() {
    require_git!();
    let env = feature_from_main();
    // Git pushes several branches, or all but some. Veyra can't, and never pushes something else instead.
    for settings in [
        &["push.default=matching"][..],
        &["remote.origin.push=refs/heads/*:refs/heads/*"],
        &["remote.origin.push=+refs/heads/*:refs/x/*"],
        &["remote.origin.push=:"],
        &["remote.origin.push=+:"],
        &["remote.origin.push=^refs/heads/main", "remote.origin.push=refs/heads/*"],
    ] {
        let [git, veyra] = [false, true].map(|veyra| push_in_copy(&env, veyra, &[], settings, "push"));
        assert!(git.ok, "{settings:?}: {}", git.said);
        assert!(!veyra.ok && !veyra.changed, "{settings:?}: {}\n{}", veyra.said, veyra.published);
        let (key, value) = settings[0].split_once('=').unwrap();
        for part in [format!("{key} is '{value}'").as_str(), "`veyra push origin HEAD`"] {
            assert!(veyra.said.contains(part), "{settings:?} doesn't say {part}: {}", veyra.said);
        }
    }
    // Git wants an upstream first. Veyra pushes to the branch of the same name, and to nothing else.
    let work = env.git(&["rev-parse", "feature"]);
    for settings in [&[][..], &["push.default=upstream"]] {
        let before = ["branch --unset-upstream"];
        let [git, veyra] = [false, true].map(|veyra| push_in_copy(&env, veyra, &before, settings, "push"));
        assert!(!git.ok && !git.changed, "{settings:?}: {}", git.said);
        assert!(veyra.ok, "{settings:?}: {}", veyra.said);
        let there: Vec<_> = veyra.published.lines().filter(|l| l.contains(work.trim())).collect();
        assert_eq!(there.join("\n") + "\n", format!("origin heads/feature {work}here origin/feature {work}"));
    }
}

/// A lease counts for every change, also if a branch is deleted, or made again after it was deleted there. And a tag that is
/// published only moves with `--force`, also if the new commit comes after the old one.
#[test]
fn push_with_a_lease_and_of_moved_tags_like_git() {
    require_git!();
    // `topic` was pushed. Then somebody else moved it, or deleted it.
    const PUSHED: &[&str] = &["push -q origin feature:topic"];
    const MOVED: &[&str] = &["push -q origin feature:topic", "-C ../origin update-ref refs/heads/topic main"];
    const GONE: &[&str] = &["push -q origin feature:topic", "-C ../origin update-ref -d refs/heads/topic"];
    const NEVER_FETCHED: &[&str] = &["push -q origin feature:topic", "update-ref -d refs/remotes/origin/topic"];
    // `v1` was published. Then it was moved here: forward, back, or to another tag object for the same commit.
    const FORWARD: &[&str] = &["tag v1 main", "push -q origin v1", "tag -f v1 feature"];
    const BACK: &[&str] = &["tag v1 feature", "push -q origin v1", "tag -f v1 main"];
    const SAME_COMMIT: &[&str] = &["push -q origin one:refs/tags/v1", "update-ref refs/tags/v1 two"];
    let env = feature_from_main();
    env.steps(&["tag -a -m one one main", "tag -a -m two two main"]);
    let cases: &[(&[&str], &str)] = &[
        (PUSHED, "push --force-with-lease origin :topic"),
        (PUSHED, "push --force-with-lease origin theirs:topic"),
        (MOVED, "push --force-with-lease origin :topic"),
        (MOVED, "push --force-with-lease --delete origin topic"),
        (MOVED, "push --force-with-lease --dry-run origin :topic"),
        (MOVED, "push --force-with-lease origin feature:topic"),
        (GONE, "push --force-with-lease origin feature:topic"),
        (GONE, "push origin feature:topic"),
        (NEVER_FETCHED, "push --force-with-lease origin :topic"),
        (NEVER_FETCHED, "push --force-with-lease origin theirs:topic"),
        (&[], "push --force-with-lease origin theirs"),
        (&["tag v1"], "push --force-with-lease --tags"),
        (FORWARD, "push --force-with-lease origin v1"),
        (FORWARD, "push --force-with-lease origin :refs/tags/v1"),
        (FORWARD, "push origin :refs/tags/v1"),
        (FORWARD, "push origin v1"),
        (FORWARD, "push origin refs/tags/v1"),
        (FORWARD, "push origin HEAD:refs/tags/v1"),
        (FORWARD, "push --tags"),
        (FORWARD, "push --tags origin feature"),
        (FORWARD, "push origin +v1"),
        (FORWARD, "push --force origin v1"),
        (FORWARD, "push --force --tags"),
        (BACK, "push origin v1"),
        (BACK, "push --force --tags"),
        (SAME_COMMIT, "push origin v1"),
        (SAME_COMMIT, "push --force origin v1"),
        (&["tag v1", "push -q origin v1"], "push origin v1"),
    ];
    assert_all(cases, |(before, command)| push_differs_from_git(&env, before, &[], command));
    for (before, command, says) in [
        (FORWARD, "push origin v1", "already exists: others may have this tag, so it only moves with --force"),
        (MOVED, "push --force-with-lease origin :topic", "stale info: the remote changed"),
        (GONE, "push --force-with-lease origin feature:topic", "stale info: it was deleted on the remote"),
        (NEVER_FETCHED, "push --force-with-lease origin :topic", "stale info: there is no remote-tracking branch"),
        (FORWARD, "push --force-with-lease origin v1", "stale info: there is no remote-tracking branch"),
    ] {
        let said = push_in_copy(&env, true, before, &[], command).said;
        assert!(said.contains(says) && !said.contains("pull"), "{before:?} {command}: {said}");
    }

    // On purpose: with `--force` or `+` as well, Git forgets about the lease.
    let theirs = format!("origin heads/topic {}", env.git(&["rev-parse", "main"]));
    for command in ["push --force-with-lease --force origin :topic", "push --force-with-lease origin +feature:topic"] {
        let [git, veyra] = [false, true].map(|veyra| push_in_copy(&env, veyra, MOVED, &[], command));
        assert!(git.ok && !git.published.contains(&theirs), "{command}: {}\n{}", git.said, git.published);
        assert!(!veyra.ok && veyra.published.contains(&theirs), "{command}: {}\n{}", veyra.said, veyra.published);
    }
}

/// If one name is wrong, nothing at all is pushed or deleted. `push --delete origin main nosuch` deleted `main`.
#[test]
fn one_wrong_name_stops_the_whole_push_like_git() {
    require_git!();
    // `x` is on the remote.
    const X: &[&str] = &["push -q origin main:x"];
    const NOSUCH: &[&str] = &["there is no 'nosuch' to delete on 'origin'"];
    const TWICE: &[&str] = &["'refs/heads/x' is given twice"];
    const NAMES: &[&str] = &["--delete takes the names"];
    let env = feature_from_main();
    let cases: &[Refusal] = &[
        // Something to delete that isn't there.
        (&[], &[], "push --delete origin main nosuch", NOSUCH),
        (&[], &[], "push --delete origin nosuch main", NOSUCH),
        (&[], &[], "push --delete origin nosuch", NOSUCH),
        (&[], &[], "push origin feature :nosuch", NOSUCH),
        (&[], &[], "push origin :nosuch feature:x", NOSUCH),
        (&[], &[], "push --force --delete origin main nosuch", NOSUCH),
        (&[], &[], "push --force-with-lease --delete origin main nosuch", NOSUCH),
        (&[], &[], "push --dry-run --delete origin main nosuch", NOSUCH),
        (&[], &[], "push --json --delete origin main nosuch", NOSUCH),
        (&["tag v1"], &[], "push --tags origin :nosuch", NOSUCH),
        (&["push -q fork main:nosuch"], &[], "push --delete origin main nosuch", NOSUCH),
        (&["update-ref refs/remotes/origin/nosuch main"], &[], "push --delete origin main nosuch", NOSUCH),
        (&[], &["remote.origin.push=theirs", "remote.origin.push=:nosuch"], "push", NOSUCH),
        // The same ref twice.
        (&[], &[], "push origin feature:x theirs:x", TWICE),
        (X, &[], "push origin feature:x :x", TWICE),
        (X, &[], "push --delete origin x x", TWICE),
        (X, &[], "push --delete origin x refs/heads/x", TWICE),
        (&[], &[], "push origin feature feature", &["'refs/heads/feature' is given twice"]),
        (&[], &[], "push origin HEAD +feature", &["'refs/heads/feature' is given twice"]),
        (&[], &["remote.origin.push=HEAD:x", "remote.origin.push=theirs:x"], "push", TWICE),
        // A source that isn't there, and refspecs that aren't any.
        (&[], &[], "push origin feature nosuch", &["'nosuch'"]),
        (&[], &[], "push origin feature nosuch:x", &["'nosuch'"]),
        (&[], &[], "push origin feature refs/heads/nosuch", &["'refs/heads/nosuch'"]),
        (&[], &[], "push origin feature main..theirs:x", &["'main..theirs"]),
        (&[], &[], "push origin feature theirs:a..b", &["'theirs:a..b'"]),
        (&[], &[], "push origin feature theirs:refs/heads/", &["'theirs:refs/heads/'"]),
        (&[], &[], "push origin feature theirs:@", &["'theirs:@'"]),
        (&[], &[], "push origin feature :a..b", &["':a..b'"]),
        // `--delete` takes names, and not refspecs.
        (X, &[], "push --delete origin x :main", NAMES),
        (X, &[], "push --delete origin x main:nosuch", NAMES),
        (X, &[], "push --delete origin x ", NAMES),
        (X, &[], "push --delete origin x +main", &["there is no '+main' to delete"]),
        (X, &[], "push --delete origin x a..b", &["':a..b'"]),
    ];
    assert_all(cases, |refusal| push_isnt_refused_like_git(&env, refusal));
}

/// What isn't wrong, but not allowed as it is, only stops that ref.
#[test]
fn a_rejected_ref_doesnt_stop_the_others_like_git() {
    require_git!();
    const X: &[&str] = &["push -q origin feature:x"];
    const STALE: &[&str] = &["push -q origin feature:x", "-C ../origin update-ref refs/heads/x main"];
    let env = feature_from_main();
    let cases: &[(&[&str], &str)] = &[
        (X, "push origin theirs:x feature"),
        (X, "push origin feature theirs:x"),
        (X, "push --dry-run origin feature theirs:x"),
        (STALE, "push --force-with-lease origin theirs:x theirs"),
        (STALE, "push --force-with-lease --delete origin x main"),
        (&["tag v1 main", "push -q origin v1", "tag -f v1 feature"], "push origin v1 feature"),
        // With its full name, it is clear what is meant, and there is nothing to delete.
        (&[], "push --delete origin refs/heads/nosuch"),
        (&[], "push origin feature :refs/heads/nosuch"),
        (X, "push --delete origin refs/heads/nosuch x"),
        (X, "push --delete origin x refs/tags/nosuch"),
    ];
    assert_all(cases, |(before, command)| push_differs_from_git(&env, before, &[], command));
}

/// In agent mode, everything that a push deletes or forces needs `--yes`, because `undo` doesn't bring it back. The message says
/// that, and names it. Only `--force` was asked about, and the message said that `undo` could help.
#[test]
fn agent_mode_asks_before_a_push_deletes_or_forces() {
    require_git!();
    let env = feature_from_main();
    env.steps(&["push -q origin theirs:x", "tag v1 main", "push -q origin v1", "tag -f v1 feature"]);
    let [main, theirs] = ["main", "theirs"].map(|rev| env.git(&["rev-parse", rev])[..7].to_owned());
    let deletes_main = &format!("deletes the branch 'main' ({main})")[..];
    let deletes_x = &format!("deletes the branch 'x' ({theirs})")[..];
    let deletes_v1 = &format!("deletes the tag 'v1' ({main})")[..];
    let overwrites_x = &format!("overwrites the branch 'x' ({theirs})")[..];
    let overwrites_v1 = &format!("overwrites the tag 'v1' ({main})")[..];
    let moves_main = &format!("moves the branch 'main' ({main}) with force")[..];
    let cases: &[(&[&str], &str, &[&str])] = &[
        (&[], "push origin :main", &[deletes_main]),
        (&[], "push --delete origin main x", &[deletes_main, deletes_x]),
        (&[], "push --force-with-lease --delete origin main", &[deletes_main]),
        (&[], "push --json --delete origin main", &[deletes_main]),
        (&[], "push origin :refs/tags/v1", &[deletes_v1]),
        (&[], "push origin +feature:x", &[overwrites_x]),
        (&[], "push origin +feature:main", &[moves_main]),
        (&[], "push --force origin feature:x theirs", &[overwrites_x, "creates the branch 'theirs' with force"]),
        (&[], "push --force --tags", &[overwrites_v1]),
        (&["remote.origin.push=+HEAD:x"], "push", &[overwrites_x]),
        (&["remote.origin.push=:x"], "push origin", &[deletes_x]),
        (&["remote.origin.push=:x"], "sync --push", &[deletes_x]),
    ];
    assert_all(cases, |(settings, command, names)| {
        let run = |command: String| push_in_copy(&env, true, &[], settings, &command);
        let [asked, agreed] = ["", " --yes"].map(|yes| run(format!("VEYRA_AGENT=1 {command}{yes}")));
        let usual = run(command.to_string());
        let says = |s: &&str| asked.said.contains(*s);
        if asked.ok
            || !(names.iter().all(says) && says(&"to 'origin'") && says(&"--yes") && says(&"undo` can't take back"))
        {
            return Some(format!("{settings:?} {command} succeeds, or doesn't say {names:?}:\n{}", asked.said));
        }
        // (`sync` fetches first.)
        if asked.changed && !command.starts_with("sync") {
            return Some(format!("{settings:?} {command} changes something:\n{}", asked.published));
        }
        if !usual.changed || !agreed.changed || agreed.ok != usual.ok || agreed.published != usual.published {
            return Some(format!("{settings:?} {command}, with --yes:\n{}\nusually:\n{}", agreed.said, usual.said));
        }
        let dry = run(format!("VEYRA_AGENT=1 {command} --dry-run"));
        (!command.starts_with("sync") && (!dry.ok || dry.changed))
            .then(|| format!("{command} --dry-run:\n{}", dry.said))
    });
    // The others aren't asked about. A lease only lets go what was here at the last fetch.
    for command in [
        "push origin feature",
        "push origin feature:main theirs",
        "push --force-with-lease origin feature:x",
        "push --delete origin refs/heads/nosuch",
        "push --force origin main",
    ] {
        let push = push_in_copy(&env, true, &[], &[], &format!("VEYRA_AGENT=1 {command}"));
        assert!(push.ok && push.changed, "{command}: {}", push.said);
    }
}

/// A short name is looked up on the side that it is for. `push --delete origin x` didn't find the tag `x`, `HEAD:x` made a
/// branch next to it, and `feature:heads/main` made a branch `heads/main`.
#[test]
fn push_looks_names_up_like_git() {
    require_git!();
    // On the remote.
    const TAG_X: &[&str] = &["-C ../origin update-ref refs/tags/x main"];
    const BOTH_X: &[&str] = &[TAG_X[0], "-C ../origin update-ref refs/heads/x main"];
    const FOO_X: &[&str] = &["-C ../origin update-ref refs/foo/x main"];
    const TRACKED_X: &[&str] = &["-C ../origin update-ref refs/remotes/x main"];
    // A branch there, and a tag here.
    const V1: &[&str] = &["tag v1 feature", "-C ../origin update-ref refs/heads/v1 main"];
    const PUBLISHED: &[&str] = &["tag v1 main", "push -q origin v1", "tag v2 main"];
    // A branch and a tag here.
    const BOTH_HERE: &[&str] = &["branch x main", "tag x feature"];
    const DETACHED: &[&str] = &["switch -q --detach"];
    let env = feature_from_main();
    env.steps(&["notes add -m n main"]);
    let cases: &[(&[&str], &str)] = &[
        (TAG_X, "push origin HEAD:x"),
        (TAG_X, "push origin feature theirs:x"),
        (TAG_X, "push origin +HEAD:x"),
        (TAG_X, "push --force origin feature:x"),
        (TAG_X, "push --delete origin x"),
        (TAG_X, "push origin :x"),
        (BOTH_X, "push --delete origin heads/x"),
        (BOTH_X, "push --delete origin tags/x"),
        (BOTH_X, "push origin feature:heads/x"),
        (BOTH_X, "push origin +feature:tags/x"),
        (&[], "push origin feature:heads/main"),
        (&[], "push origin feature:heads/new"),
        (FOO_X, "push origin feature:foo/x"),
        (FOO_X, "push origin feature:x"),
        (FOO_X, "push --delete origin foo/x"),
        (&["-C ../origin update-ref refs/x main"], "push origin feature:x"),
        (TRACKED_X, "push origin feature:x"),
        (TRACKED_X, "push --delete origin x"),
        (&[TRACKED_X[0], BOTH_X[1]], "push origin feature:x"),
        (&["-C ../origin update-ref refs/remotes/x/HEAD main"], "push origin feature:x"),
        (&["-C ../origin update-ref refs/tags/feature main"], "push origin feature"),
        (&["-C ../origin update-ref refs/tags/feature main"], "push origin feature:feature"),
        // A new ref is of the same kind as the source.
        (&["tag v1"], "push origin v1:v2"),
        (&["tag v1"], "push origin v1:main"),
        (V1, "push origin v1"),
        (V1, "push origin v1:v1"),
        (V1, "push --tags"),
        (PUBLISHED, "push --tags origin +feature:v1"),
        (PUBLISHED, "push --tags origin feature:v1"),
        (PUBLISHED, "push --tags origin :v1"),
        (&["tag v1 main"], "push --tags origin feature:v1"),
        // What is pushed.
        (BOTH_HERE, "push origin heads/x"),
        (BOTH_HERE, "push origin tags/x"),
        (BOTH_HERE, "push origin refs/heads/x"),
        (BOTH_HERE, "push origin tags/x:y"),
        (&["tag feature main"], "push origin HEAD"),
        (&["branch x main", "update-ref refs/x feature"], "push origin x"),
        (&["branch x main", "update-ref refs/remotes/x feature"], "push origin x"),
        (&[], "push origin notes/commits"),
        (&["symbolic-ref refs/heads/alias refs/heads/theirs"], "push origin alias"),
        (&["symbolic-ref refs/heads/alias refs/heads/theirs"], "push origin alias:x"),
        (&[], "push origin @"),
        (&[], "push origin @:new"),
        (&[], "push origin feature~0:main"),
        (&[], "push origin feature~1:refs/heads/new"),
        (&[], "push origin HEAD:a.txt:refs/tags/a"),
        (&["update-ref refs/stash feature"], "push origin stash:refs/heads/new"),
        (DETACHED, "push origin HEAD:main"),
        (DETACHED, "push origin @:refs/heads/new"),
    ];
    assert_all(cases, |(before, command)| push_differs_from_git(&env, before, &[], command));

    // On purpose: Git makes a remote-tracking branch on the remote of this.
    let [git, veyra] = [false, true].map(|veyra| push_in_copy(&env, veyra, &[], &[], "push origin origin/main"));
    assert!(git.ok && git.published.contains("origin remotes/origin/main"), "{}\n{}", git.said, git.published);
    assert!(!veyra.ok && !veyra.changed && veyra.said.contains("origin/main:refs/heads/<name>"), "{}", veyra.said);
}

/// A name that is a branch and a tag was taken for the branch: `push --delete origin x` deleted it, and `HEAD:x` moved it.
#[test]
fn a_name_for_several_refs_stops_the_push_like_git() {
    require_git!();
    const BOTH_X: &[&str] = &["-C ../origin update-ref refs/tags/x main", "-C ../origin update-ref refs/heads/x main"];
    const THERE: &[&str] = &["'x' is more than one ref on 'origin'", "refs/tags/x or refs/heads/x"];
    const BOTH_HERE: &[&str] = &["branch x main", "tag x feature"];
    const HERE: &[&str] = &["'x' is more than one ref here", "refs/tags/x or refs/heads/x"];
    const DETACHED: &[&str] = &["switch -q --detach"];
    let env = feature_from_main();
    let cases: &[Refusal] = &[
        (BOTH_X, &[], "push --delete origin x", THERE),
        (BOTH_X, &[], "push --delete origin main x", THERE),
        (BOTH_X, &[], "push origin theirs :x", THERE),
        (BOTH_X, &[], "push origin HEAD:x", THERE),
        (BOTH_X, &[], "push --force origin feature:x", THERE),
        (BOTH_X, &[], "push --force-with-lease origin feature:x", THERE),
        (BOTH_X, &[], "push --dry-run --delete origin x", THERE),
        (BOTH_X, &["remote.origin.push=HEAD:x"], "push", THERE),
        (
            &["-C ../origin update-ref refs/foo/x main", "-C ../origin update-ref refs/heads/foo/x main"],
            &[],
            "push --delete origin foo/x",
            &["refs/foo/x or refs/heads/foo/x"],
        ),
        (BOTH_HERE, &[], "push origin x", HERE),
        (BOTH_HERE, &[], "push origin feature x", HERE),
        (BOTH_HERE, &[], "push origin x:y", HERE),
        (BOTH_HERE, &[], "push origin x:refs/heads/y", HERE),
        (BOTH_HERE, &["remote.origin.push=x"], "push", HERE),
        (&["branch x main", "tag x main"], &[], "push origin x", HERE),
        (
            &["branch foo/x main", "update-ref refs/foo/x main"],
            &[],
            "push origin foo/x",
            &["refs/foo/x or refs/heads/foo/x"],
        ),
        // It isn't clear what a new ref should be.
        (&[], &[], "push origin feature~0:new", &["'feature~0' is neither", "refs/heads/new or refs/tags/new"]),
        (&[], &[], "push origin theirs origin/main:new", &["'origin/main' is neither"]),
        (DETACHED, &[], "push origin HEAD:new", &["'HEAD' is neither", "refs/heads/new or refs/tags/new"]),
        (DETACHED, &[], "push origin @", &["HEAD is detached"]),
        (&["update-ref refs/stash feature"], &[], "push origin stash:new", &["'stash' is neither"]),
        (&["update-ref refs/stash feature"], &[], "push origin stash", &["'stash' is not a branch or tag"]),
        (&[], &[], "push origin feature~0", &["'feature~0' is not a branch or tag"]),
        // Where the case of file names doesn't matter, there is a file for this. But the remote may tell the names apart.
        (&[], &[], "push origin MAIN", &["'MAIN'"]),
        (&[], &[], "push origin MAIN:new", &["'MAIN'"]),
        (&["switch -q --orphan new"], &[], "push origin HEAD", &["'new' has no commits"]),
        (&["switch -q --orphan new"], &[], "push origin HEAD:x", &["'new' has no commits"]),
    ];
    assert_all(cases, |refusal| push_isnt_refused_like_git(&env, refusal));
}

/// `push -u` is for every branch that is pushed. It was only for the current one, and also took a tag of the same name for it.
#[test]
fn push_sets_the_upstream_of_every_branch_like_git() {
    require_git!();
    const X: &[&str] = &["push -q origin main:x"];
    let env = feature_from_main();
    let cases: &[(&[&str], &str)] = &[
        (&[], "push -u origin theirs"),
        (&[], "push -u origin feature theirs"),
        (&[], "push -u origin refs/heads/theirs:x"),
        (&[], "push -u origin heads/feature"),
        (&[], "push -u origin HEAD:refs/heads/new"),
        (&[], "push -u origin @"),
        (&["push -q origin theirs"], "push -u origin theirs"),
        (&["push -q origin feature:theirs"], "push -u origin feature theirs"),
        // Nothing that has an upstream, or can be one.
        (&["tag feature main"], "push -u origin refs/tags/feature:refs/heads/x"),
        (&["tag v1"], "push -u origin v1"),
        (&["switch -q --detach"], "push -u origin HEAD:refs/heads/new"),
        (&[], "push -u origin feature~1:refs/heads/new"),
        (X, "push -u origin :x"),
        (X, "push -u --dry-run origin theirs"),
    ];
    assert_all(cases, |(before, command)| push_differs_from_git(&env, before, &[], command));

    let out = env.veyra(&["push", "-u", "--json", "origin", "feature", "theirs"]).output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("nothing but the JSON document");
    assert_eq!(json["refs"][1]["ref"], "refs/heads/theirs");
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "theirs@{u}"]), "origin/theirs\n");
}

/// The pre-push hook gets the names that Git gives it. One that looks for `refs/heads/main` never saw it, only `main`.
#[test]
fn pre_push_hook_gets_the_same_names_as_in_git() {
    require_git!();
    let env = feature_from_main();
    install_hook(&env, "pre-push", "while read -r line; do echo \"got: $line\" >&2; done");
    let cases: &[(&[&str], &[&str], &str)] = &[
        (&[], &["push.default=current"], "push"),
        (&[], &["remote.origin.push=HEAD:x"], "push"),
        (&[], &[], "push origin feature"),
        (&[], &[], "push origin heads/theirs:x"),
        (&[], &[], "push origin HEAD"),
        (&[], &[], "push origin @:x"),
        (&["switch -q --detach"], &[], "push origin HEAD:refs/heads/x"),
        (&[], &[], "push origin +theirs:main"),
        (&[], &[], "push origin main~0:refs/heads/x"),
        (&[], &[], "push origin origin/main:refs/heads/x"),
        (&["tag v1"], &[], "push origin v1"),
        (&["tag v1"], &[], "push --tags"),
        (&[], &[], "push --delete origin main"),
    ];
    assert_all(cases, |(before, settings, command)| {
        let [git, veyra] = [false, true].map(|veyra| {
            let push = push_in_copy(&env, veyra, before, settings, command);
            push.said.lines().filter(|l| l.contains("got: ")).map(str::to_owned).collect::<Vec<_>>()
        });
        (git.is_empty() || git != veyra).then(|| format!("{settings:?} {command}\nveyra: {veyra:?}\ngit: {git:?}"))
    });
}

/// `--force-with-lease=<ref>[:<expected>]` is only for that ref, and can say what is expected.
#[test]
fn push_with_a_lease_for_one_ref_like_git() {
    require_git!();
    let env = feature_from_main();
    env.steps(&["tag -a -m tag annotated feature"]);
    // `x` was pushed. Then somebody else moved it.
    const X: &[&str] = &["push -q origin feature:x"];
    const MOVED: &[&str] = &[X[0], "-C ../origin update-ref refs/heads/x main"];
    const UNKNOWN: &[&str] = &[X[0], "update-ref -d refs/remotes/origin/x"];
    const X_AND_Y: &[&str] = &["push -q origin feature:x feature:y"];
    const BEHIND: &[&str] = &["push -q origin main:x"];
    const TAG: &[&str] = &["tag v1 main", "push -q origin v1", "tag -f v1 feature"];
    const NONE: &[&str] = &[];
    let ids = ["main", "theirs", "feature"].map(|branch| (branch, env.git(&["rev-parse", branch]).trim().to_owned()));
    // `<main>` is the id of the commit, and `<main:7>` a short one.
    let with_ids = |command: &str| {
        ids.iter().fold(command.to_owned(), |command, (branch, id)| {
            command.replace(&format!("<{branch}>"), id).replace(&format!("<{branch}:7>"), &id[..7])
        })
    };
    let cases: &[(&[&str], &str)] = &[
        (X, "push --force-with-lease=x origin theirs:x"),
        (MOVED, "push --force-with-lease=x origin theirs:x"),
        (UNKNOWN, "push --force-with-lease=x origin theirs:x"),
        (NONE, "push --force-with-lease=x origin theirs:x"),
        // What is expected can be said, and then the last fetch doesn't matter.
        (X, "push --force-with-lease=x:<feature> origin theirs:x"),
        (X, "push --force-with-lease=x:<main> origin theirs:x"),
        (MOVED, "push --force-with-lease=x:<main> origin theirs:x"),
        (MOVED, "push --force-with-lease=x:<feature> origin theirs:x"),
        (UNKNOWN, "push --force-with-lease=x:<feature> origin theirs:x"),
        (BEHIND, "push --force-with-lease=x:<main> origin feature:x"),
        (BEHIND, "push --force-with-lease=x:<theirs> origin feature:x"),
        (X, "push --force-with-lease=x:<main> origin feature:x"),
        (X, "push --force-with-lease=x:<feature:7> origin theirs:x"),
        (X, "push --force-with-lease=x:origin/x origin theirs:x"),
        (X, "push --force-with-lease=x:HEAD origin theirs:x"),
        (X, "push --force-with-lease=x:HEAD~1 origin theirs:x"),
        (X, "push --force-with-lease=x:1111111111111111111111111111111111111111 origin theirs:x"),
        (X, "push --force-with-lease=x:annotated origin theirs:x"),
        (X, "push --force-with-lease=x:annotated^{} origin theirs:x"),
        // It must not be there yet.
        (NONE, "push --force-with-lease=x: origin feature:x"),
        (X, "push --force-with-lease=x: origin theirs:x"),
        (NONE, "push --force-with-lease=x:0000000000000000000000000000000000000000 origin feature:x"),
        (X, "push --force-with-lease=x:0000000000000000000000000000000000000000 origin theirs:x"),
        (NONE, "push --force-with-lease=x:<main> origin feature:x"),
        // Which ref it is for. All others are pushed as without it.
        (X, "push --force-with-lease=heads/x:<feature> origin theirs:x"),
        (X, "push --force-with-lease=refs/heads/x:<feature> origin theirs:x"),
        (X, "push --force-with-lease=x:<feature> origin theirs:x theirs:main"),
        (X_AND_Y, "push --force-with-lease=x:<feature> origin theirs:x theirs:y"),
        (X, "push --force-with-lease=main origin theirs:x"),
        (BEHIND, "push --force-with-lease=main origin feature:x"),
        (X, "push --force-with-lease=origin/x:<feature> origin theirs:x"),
        (X, "push --force-with-lease=theirs:<feature> origin theirs:x"),
        (X, "push --force-with-lease=X:<feature> origin theirs:x"),
        (X, "push --force-with-lease=* origin theirs:x"),
        (X, "push --force-with-lease= origin theirs:x"),
        (X, "push --force-with-lease=: origin theirs:x"),
        (
            &["push -q origin feature:refs/heads/x main:refs/tags/x"],
            "push --force-with-lease=x:<feature> origin theirs:refs/heads/x theirs:refs/tags/x",
        ),
        // Without `=`, this is the remote.
        (NONE, "push --force-with-lease origin feature"),
        // Several of them.
        (X_AND_Y, "push --force-with-lease=x:<feature> --force-with-lease=y:<main> origin theirs:x theirs:y"),
        (X_AND_Y, "push --force-with-lease=x:<main> --force-with-lease origin theirs:x theirs:y"),
        (X_AND_Y, "push --force-with-lease --force-with-lease=x:<main> origin theirs:x theirs:y"),
        (X, "push --force-with-lease=x:<feature> --force-with-lease=x:<main> origin theirs:x"),
        (X, "push --force-with-lease=x:<main> --force-with-lease=x:<feature> origin theirs:x"),
        (X, "push --force-with-lease=x:<feature> --no-force-with-lease origin theirs:x"),
        (X, "push --force-with-lease --no-force-with-lease origin theirs:x"),
        (X, "push --force-with-lease=x:<main> --no-force-with-lease --force-with-lease=x:<feature> origin theirs:x"),
        (NONE, "push --no-force-with-lease origin feature"),
        // Deletions.
        (X, "push --force-with-lease=x:<feature> --delete origin x"),
        (X, "push --force-with-lease=x:<main> --delete origin x"),
        (X, "push --force-with-lease=x: origin :x"),
        (NONE, "push --force-with-lease=x: --delete origin refs/heads/x"),
        (NONE, "push --force-with-lease=x:<main> --delete origin refs/heads/x"),
        (NONE, "push --force-with-lease --delete origin refs/heads/x"),
        (&["update-ref refs/remotes/origin/x main"], "push --force-with-lease --delete origin refs/heads/x"),
        // Tags.
        (TAG, "push --force-with-lease=v1:<main> origin v1"),
        (TAG, "push --force-with-lease=v1:<theirs> origin v1"),
        (TAG, "push --force-with-lease=v1 origin v1"),
        (TAG, "push --force-with-lease=v1: origin v1"),
        (TAG, "push --force-with-lease=tags/v1:<main> --tags"),
        (&["tag v1"], "push --force-with-lease=v1: origin v1"),
        // With other options.
        (X, "push -u --force-with-lease=x:<feature> origin theirs:x"),
        (X, "push --dry-run --force-with-lease=x:<main> origin theirs:x"),
        (
            &["config push.default current", "push -q origin feature", "reset -q --hard theirs"],
            "push --force-with-lease=feature:<feature>",
        ),
        (X_AND_Y, "push --force --force-with-lease=x:<feature> origin theirs:x theirs:y"),
    ];
    assert_all(cases, |(before, command)| push_differs_from_git(&env, before, &[], &with_ids(command)));

    // If it isn't clear what is expected, nothing is pushed, also not what the lease isn't for.
    for command in ["=x:nosuch", "=x:main..feature", "=x:HEAD:more", "=nosuch:nosuch"] {
        let command = format!("push --force-with-lease{command} origin theirs");
        assert_eq!(push_isnt_refused_like_git(&env, &(X, &[], &command, &["--force-with-lease="])), None);
    }

    let veyra = |before: &[&str], command: &str| push_in_copy(&env, true, before, &[], &with_ids(command));
    for (before, command, says) in [
        (X, "push --force-with-lease=x:<main> origin theirs:x", "it is <feature:7> on the remote, not <main:7>"),
        (X, "push --force-with-lease=x: origin theirs:x", "it exists on the remote already (<feature:7>)"),
        (NONE, "push --force-with-lease=x:<main> origin theirs:x", "it doesn't exist on the remote"),
        (MOVED, "push --force-with-lease=x origin theirs:x", "the remote changed since your last fetch"),
        // Git doesn't say that a lease is for nothing.
        (X, "push --force-with-lease=nosuch origin feature", "--force-with-lease=nosuch protects nothing"),
    ] {
        let said = veyra(before, command).said;
        assert!(said.contains(&with_ids(says)), "{command}: {said}");
    }
    // On purpose: with `--force` or `+` as well, Git forgets about the lease.
    let theirs = format!("origin heads/x {}", ids[1].1);
    for command in [
        "push --force --force-with-lease=x:<main> origin theirs:x",
        "push --force-with-lease=x:<main> origin +theirs:x",
    ] {
        let git = push_in_copy(&env, false, X, &[], &with_ids(command));
        assert!(git.ok && git.published.contains(&theirs), "{command}: {}\n{}", git.said, git.published);
        let veyra = veyra(X, command);
        assert!(!veyra.ok && !veyra.published.contains(&theirs), "{command}: {}\n{}", veyra.said, veyra.published);
    }
}

/// A push also finds out what the remote has if there is nothing to send. The remote-tracking branch stayed as it was.
#[test]
fn push_remembers_what_the_remote_has_already_like_git() {
    require_git!();
    // `topic` is on the remote, but here isn't known, or known as something else.
    const OLD: &[&str] = &["push -q origin feature:topic", "update-ref refs/remotes/origin/topic main"];
    const UNKNOWN: &[&str] = &["push -q origin feature:topic", "update-ref -d refs/remotes/origin/topic"];
    // And this isn't there any more.
    const GONE: &[&str] = &["update-ref refs/remotes/origin/gone main"];
    let env = feature_from_main();
    let cases: &[(&[&str], &str)] = &[
        (OLD, "push origin feature:topic"),
        (OLD, "push --force-with-lease origin feature:topic"),
        (OLD, "push --dry-run origin feature:topic"),
        (OLD, "push origin theirs feature:topic"),
        (OLD, "push origin theirs:topic"),
        (OLD, "push origin theirs:topic main"),
        (UNKNOWN, "push origin feature:topic"),
        (UNKNOWN, "push origin theirs:main feature:topic"),
        (GONE, "push --delete origin refs/heads/gone"),
        (GONE, "push origin theirs :refs/heads/gone"),
        (GONE, "push --dry-run --delete origin refs/heads/gone"),
    ];
    assert_all(cases, |(before, command)| push_differs_from_git(&env, before, &[], command));
}

/// With a refspec in the config that isn't valid, everything with the remote fails, as in Git. It said that there is no such
/// remote.
#[test]
fn an_invalid_refspec_in_the_config_is_named() {
    require_git!();
    let env = feature_from_main();
    for (setting, value) in [("remote.origin.push", "feature:"), ("remote.origin.fetch", "main:a..b")] {
        env.git(&["config", "--add", setting, value]);
        for command in ["fetch", "fetch origin", "push origin HEAD", "pull origin main", "ls-remote origin"] {
            let args: Vec<_> = command.split(' ').collect();
            assert!(!git_cmd(&env, &args).output().unwrap().status.success(), "{command}");
            env.veyra(&args)
                .assert()
                .failure()
                .stderr(predicate::str::contains(format!("{setting} is '{value}'")))
                .stderr(predicate::str::contains("no such remote").not());
        }
        env.git(&["config", "--unset", setting, value]);
    }
    for args in [["fetch", "nosuch"], ["ls-remote", "nosuch"]] {
        env.veyra(&args).assert().failure().stderr(predicate::str::contains("no such remote 'nosuch'"));
    }
}

/// `branch -m` keeps all settings of the branch, as Git does. It only kept four, with one value each, and lost the
/// description, and all upstreams but one.
#[test]
fn a_renamed_branch_keeps_its_settings_like_git() {
    require_git!();
    let env = feature_from_main();
    env.git(&["config", "branch.theirs.description", "what it is\nand why"]);
    for (key, value) in [
        ("merge", "refs/heads/x"),
        ("pushRemote", "fork"),
        ("rebase", "true"),
        ("mergeOptions", "--no-ff"),
        ("vscode-merge-base", "origin/main"),
    ] {
        env.git(&["config", "--add", &format!("branch.feature.{key}"), value]);
    }
    // Veyra leaves the settings of a branch that it deletes in the config, for `undo`. They aren't for the renamed one.
    const LEFT: &[&str] = &["config branch.renamed.remote fork", "config branch.renamed.merge refs/heads/y"];
    let cases: &[(&[&str], &str)] = &[
        (&[], "branch -m renamed"),
        (&[], "branch -m theirs renamed"),
        (LEFT, "branch -m renamed"),
        (LEFT, "branch -m theirs renamed"),
        (&["branch other"], "branch -m other renamed"),
    ];
    assert_all(cases, |(before, command)| {
        let [git, veyra] = [false, true].map(|veyra| {
            let copy = env.copy();
            if veyra || *before != LEFT {
                copy.steps(before);
            }
            let done = tool(&copy, veyra, &command.split(' ').collect::<Vec<_>>()).output().unwrap().status.success();
            (done, copy.git(&["config", "--local", "--list"]))
        });
        (git != veyra).then(|| format!("{before:?} {command}\nveyra: {}\ngit: {}", veyra.1, git.1))
    });
}

/// What a command prints can end up in the log of a CI run. The hook gets the URL as it is, as from Git.
#[test]
fn no_password_of_a_url_is_shown() {
    require_git!();
    let env = feature_from_main();
    const URL: &str = "https://user:SECRET@127.0.0.1:1/x.git";
    env.git(&["remote", "set-url", "origin", URL]);
    env.git(&["remote", "set-url", "--add", "--push", "fork", "../fork"]);
    env.git(&["remote", "set-url", "--add", "--push", "fork", URL]);
    env.git(&["remote", "add", "token", "https://SECRET@127.0.0.1:1/x.git"]);
    let clone = env.home.join("clone");
    for (args, shows) in [
        (&["push", "origin", "feature"][..], true),
        (&["push", "token", "feature"], true),
        (&["push", "--json", "fork", "feature"], true),
        (&["remote", "add", "new", URL], true),
        (&["ls-remote", URL], true),
        (&["clone", URL, clone.to_str().unwrap()], true),
        (&["fetch", "origin"], false),
    ] {
        let out = env.veyra(args).output().unwrap();
        let said = [out.stdout, out.stderr].map(|text| String::from_utf8_lossy(&text).into_owned()).concat();
        assert!(!said.contains("SECRET"), "{args:?}: {said}");
        assert!(!shows || said.contains("https://127.0.0.1:1/x.git"), "{args:?}: {said}");
    }
}

/// Git pushes to all push URLs of a remote. Veyra only pushes to the first one, but didn't say so.
#[test]
fn push_names_the_urls_that_it_leaves_out() {
    require_git!();
    let env = feature_from_main();
    for (before, left_out) in [
        (&[][..], &[][..]),
        (&["remote set-url --add --push origin ../fork"], &[]),
        (
            &["remote set-url --add --push origin ../fork", "remote set-url --add --push origin ../origin"],
            &["../origin"],
        ),
        (&["remote set-url --add origin ../fork"], &["../fork"]),
    ] {
        let push = push_in_copy(&env, true, before, &[], "push origin feature");
        assert!(push.ok && push.changed, "{before:?}: {}", push.said);
        let warning = left_out.iter().all(|url| push.said.contains(&format!("Nothing goes to {url}")));
        assert_eq!((warning, push.said.contains("several push URLs")), (true, !left_out.is_empty()), "{}", push.said);

        // (The warning comes after the document, on stderr.)
        let said = push_in_copy(&env, true, before, &[], "push --json origin feature").said;
        let json: serde_json::Value = serde_json::from_str(&said[..said.find("\n}").unwrap() + 2]).unwrap();
        assert_eq!(json["not_pushed_to"], serde_json::json!(left_out));
    }
}

#[test]
fn undo_refuses_to_silently_unpublish_pushed_commits() {
    require_git!();
    let env = Env::new();
    bare_origin(&env);
    env.commit_file("a.txt", "one\n", "c1");
    env.commit_file("a.txt", "two\n", "c2");
    env.ok(&["push", "-u"]);
    env.veyra(&["undo"]).assert().failure().stderr(predicate::str::contains("already pushed"));
    assert_eq!(env.git(&["log", "-1", "--format=%s"]).trim(), "c2");
    env.ok(&["undo", "--force"]);
    assert_eq!(env.git(&["log", "-1", "--format=%s"]).trim(), "c1");
}

#[test]
fn agent_mode_requires_yes_for_force_push() {
    require_git!();
    let env = Env::new();
    bare_origin(&env);
    env.commit_file("a.txt", "one\n", "c1");
    env.veyra(&["push", "--force"])
        .env("VEYRA_AGENT", "1")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--yes"));
}

#[test]
fn cherry_pick_keeps_the_author_and_revert_reverses() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "feature"]);
    env.write("feature.txt", "feature\n");
    env.ok(&["add", "feature.txt"]);
    env.veyra(&["commit", "-m", "feature work"])
        .env("GIT_AUTHOR_NAME", "Original Author")
        .env("GIT_AUTHOR_EMAIL", "orig@example.com")
        .assert()
        .success();
    env.ok(&["switch", "main"]);
    env.commit_file("main.txt", "main\n", "main work");

    env.ok(&["cherry-pick", "-x", "feature"]);
    assert_eq!(env.read("feature.txt").as_deref(), Some("feature\n"));
    let log = env.git(&["log", "-1", "--format=%an|%s|%b"]);
    assert!(log.starts_with("Original Author|feature work|"), "{log}");
    assert!(log.contains("cherry picked from commit"), "{log}");
    env.assert_git_clean_and_valid();

    env.ok(&["revert", "HEAD"]);
    assert_eq!(env.read("feature.txt"), None);
    assert!(env.git(&["log", "-1", "--format=%s"]).starts_with("Revert \"feature work\""));
    env.assert_git_clean_and_valid();
}

#[test]
fn conflicted_cherry_pick_continue_and_abort() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "feature"]);
    env.commit_file("a.txt", "feature\n", "feature edit");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "main\n", "main edit");

    env.veyra(&["cherry-pick", "feature"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
    assert!(env.git(&["status"]).contains("cherry-pick"), "git sees the cherry-pick in progress");
    assert!(env.ok(&["status"]).contains("middle of a cherry-pick"));
    env.ok(&["cherry-pick", "--abort"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("main\n"));
    env.assert_git_clean_and_valid();

    env.veyra(&["cherry-pick", "feature"]).assert().failure();
    env.write("a.txt", "resolved\n");
    env.ok(&["add", "a.txt"]);
    env.ok(&["cherry-pick", "--continue"]);
    assert_eq!(env.git(&["log", "-1", "--format=%s"]).trim(), "feature edit");
    env.assert_git_clean_and_valid();
}

#[test]
fn rebase_replays_commits_and_undo_restores_the_branch() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("t1.txt", "1\n", "topic 1");
    env.commit_file("t2.txt", "2\n", "topic 2");
    let before = env.git(&["rev-parse", "topic"]);
    env.ok(&["switch", "main"]);
    env.commit_file("m.txt", "m\n", "main moved");
    env.ok(&["switch", "topic"]);

    let out = env.ok(&["rebase", "main"]);
    assert!(out.contains("Successfully rebased"), "{out}");
    assert_eq!(env.git(&["log", "--format=%s"]), "topic 2\ntopic 1\nmain moved\nbase\n");
    assert_eq!(env.git(&["branch", "--show-current"]).trim(), "topic");
    env.assert_git_clean_and_valid();
    assert!(env.ok(&["rebase", "main"]).contains("up to date"));

    env.ok(&["undo"]);
    assert_eq!(env.git(&["rev-parse", "topic"]), before, "undo restores the pre-rebase branch");
}

#[test]
fn rebase_stops_on_conflict_and_can_continue_or_abort() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "topic\n", "topic edit");
    env.commit_file("b.txt", "b\n", "topic adds b");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "main\n", "main edit");
    env.ok(&["switch", "topic"]);
    let before = env.git(&["rev-parse", "topic"]);

    env.veyra(&["rebase", "main"]).assert().failure().stdout(predicate::str::contains("Could not apply"));
    assert!(env.ok(&["status"]).contains("rebasing"));
    env.ok(&["rebase", "--abort"]);
    assert_eq!(env.git(&["rev-parse", "topic"]), before);
    assert_eq!(env.git(&["branch", "--show-current"]).trim(), "topic");
    assert_eq!(env.read("a.txt").as_deref(), Some("topic\n"));
    env.assert_git_clean_and_valid();

    env.veyra(&["rebase", "main"]).assert().failure();
    env.write("a.txt", "merged\n");
    env.ok(&["add", "a.txt"]);
    env.ok(&["rebase", "--continue"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "topic adds b\ntopic edit\nmain edit\nbase\n");
    assert_eq!(env.read("a.txt").as_deref(), Some("merged\n"));
    env.assert_git_clean_and_valid();
}

#[test]
fn stash_round_trips_and_interoperates_with_git_stash() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.write("a.txt", "work in progress\n");
    env.write("new.txt", "staged new file\n");
    env.ok(&["add", "new.txt"]);

    let out = env.ok(&["stash", "-m", "half-done feature"]);
    assert!(out.contains("Saved working directory"), "{out}");
    assert_eq!(env.read("a.txt").as_deref(), Some("base\n"));
    assert_eq!(env.read("new.txt"), None);
    env.assert_git_clean_and_valid();
    assert_eq!(env.git(&["stash", "list"]).trim(), "stash@{0}: On main: half-done feature", "git sees veyra's stash");

    env.ok(&["stash", "pop"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("work in progress\n"));
    assert_eq!(env.read("new.txt").as_deref(), Some("staged new file\n"));
    assert_eq!(
        env.git(&["status", "--porcelain"]),
        " M a.txt\nA  new.txt\n",
        "new files come back staged, edits unstaged"
    );
    assert_eq!(env.git(&["stash", "list"]), "");

    // A stash made by git, popped by veyra.
    env.git(&["stash", "push", "-m", "from git"]);
    assert!(env.ok(&["stash", "list"]).contains("from git"));
    env.ok(&["unshelve"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("work in progress\n"));
}

#[test]
fn stash_untracked_files_and_drop_keeps_git_in_sync() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.write("scratch.txt", "untracked\n");
    env.ok(&["stash", "push", "-u", "-m", "first"]);
    assert_eq!(env.read("scratch.txt"), None);
    env.write("a.txt", "second change\n");
    env.ok(&["shelve", "-m", "second"]);
    assert_eq!(env.git(&["stash", "list"]), "stash@{0}: On main: second\nstash@{1}: On main: first\n");

    env.ok(&["stash", "drop", "stash@{0}"]);
    assert_eq!(env.git(&["stash", "list"]), "stash@{0}: On main: first\n");
    env.ok(&["stash", "apply"]);
    assert_eq!(env.read("scratch.txt").as_deref(), Some("untracked\n"));
    assert_eq!(env.git(&["stash", "list"]).lines().count(), 1, "apply keeps the entry");
    std::fs::remove_file(env.repo.join("scratch.txt")).unwrap();
    env.ok(&["stash", "clear"]);
    assert_eq!(env.git(&["stash", "list"]), "");
    env.git(&["fsck", "--strict"]);
}

#[test]
fn stash_pop_with_conflicts_keeps_the_entry() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.write("a.txt", "stashed\n");
    env.ok(&["stash"]);
    env.commit_file("a.txt", "committed meanwhile\n", "c2");
    env.veyra(&["stash", "pop"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
    assert_eq!(env.git(&["stash", "list"]).lines().count(), 1);
    assert!(env.read("a.txt").unwrap().contains("<<<<<<<"));
}

fn install_hook(env: &Env, name: &str, body: &str) {
    let path = env.repo.join(".git").join("hooks").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_script(&path, body);
}

fn write_script(path: &std::path::Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// An editor command (for `GIT_EDITOR` / `GIT_SEQUENCE_EDITOR`) that rewrites the file with an
/// awk `program`. GNU and BSD `sed -i` disagree, so the tests don't use sed for this.
fn awk_editor(env: &Env, name: &str, program: &str) -> String {
    assert!(!program.contains('\''), "the program is single-quoted");
    let script = env.home.join(format!("{name}.sh"));
    std::fs::write(&script, format!("#!/bin/sh\nawk '{program}' \"$1\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n"))
        .unwrap();
    format!("sh {}", script.to_string_lossy().replace('\\', "/"))
}

#[test]
fn commit_hooks_run_like_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");

    install_hook(&env, "pre-commit", "echo 'lint failed' >&2\nexit 1");
    env.write("a.txt", "b\n");
    env.ok(&["add", "a.txt"]);
    env.veyra(&["commit", "-m", "blocked"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("pre-commit hook failed"));
    assert_eq!(env.git(&["log", "--format=%s"]).trim(), "c1");
    env.ok(&["commit", "-m", "bypassed", "--no-verify"]);

    install_hook(&env, "pre-commit", "exit 0");
    install_hook(&env, "commit-msg", "printf '\nTicket: ABC-123\n' >> \"$1\"");
    install_hook(&env, "post-commit", "echo done > .git/post-commit-ran");
    env.commit_file("a.txt", "c\n", "feat: with hooks");
    let body = env.git(&["log", "-1", "--format=%B"]);
    assert!(body.contains("Ticket: ABC-123"), "commit-msg hook edited the message: {body}");
    assert!(env.repo.join(".git/post-commit-ran").exists());
}

#[test]
fn commit_all_restores_the_index_when_a_hook_fails() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    install_hook(&env, "pre-commit", "exit 1");
    env.write("a.txt", "changed\n");
    env.veyra(&["commit", "-am", "nope"]).assert().failure();
    assert_eq!(
        env.git(&["status", "--porcelain"]),
        " M a.txt\n",
        "the change is unstaged again, like git's temporary index"
    );
}

/// Everything a dry run must leave alone: HEAD, refs, the index (with stages), the working tree
/// (every file and its content), the repository config, merge state, and Veyra's own journal and
/// checkpoints under `.git/veyra`.
fn repo_state(env: &Env) -> String {
    fn files(root: &std::path::Path, dir: &std::path::Path, skip_git: bool, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
        entries.sort();
        for path in entries {
            if skip_git && path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if path.is_dir() {
                files(root, &path, skip_git, out);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.push(format!("{rel}: {:?}", std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = vec![
        format!("HEAD {}", std::fs::read_to_string(env.repo.join(".git/HEAD")).unwrap().trim()),
        env.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        env.git(&["ls-files", "--stage"]),
        std::fs::read_to_string(env.repo.join(".git/config")).unwrap(),
        format!("MERGE_HEAD {:?}", std::fs::read_to_string(env.repo.join(".git/MERGE_HEAD")).ok()),
    ];
    let mut worktree = Vec::new();
    files(&env.repo, &env.repo, true, &mut worktree);
    out.push(worktree.join("\n"));
    let mut veyra = Vec::new();
    let veyra_dir = env.repo.join(".git").join("veyra");
    files(&veyra_dir, &veyra_dir, false, &mut veyra);
    out.push(veyra.join("\n"));
    out.join("\n---\n")
}

/// Exit code and stdout of `program args` in the env's repository.
fn run_in(env: &Env, program: &str, args: &[&str]) -> (i32, String) {
    let mut cmd = if program == "git" { Command::new("git") } else { Command::cargo_bin("veyra").unwrap() };
    env.apply(&mut cmd);
    // A dry run never asks for a message: an editor that fails would make the commit fail.
    cmd.env("GIT_EDITOR", "false").env("VISUAL", "false").env("EDITOR", "false");
    let out = cmd.current_dir(&env.repo).args(args).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The parts of a status-style listing that must agree with git: section headings and entries.
fn listing(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| {
            l.starts_with('\t')
                || matches!(
                    *l,
                    "Changes to be committed:"
                        | "Changes not staged for commit:"
                        | "Untracked files:"
                        | "Unmerged paths:"
                )
        })
        .map(str::to_owned)
        .collect()
}

/// Build the same repository twice (with git), run `git commit <args>` in one and
/// `veyra commit <args>` in the other, and check that neither changed anything, that the exit
/// codes agree, and that both list the same paths in the same sections.
fn commit_dry_run_matches_git(setup: impl Fn(&Env), args: &[&str], expected_exit: i32) {
    let (git_env, veyra_env) = (Env::new(), Env::new());
    setup(&git_env);
    setup(&veyra_env);
    let mut full = vec!["commit"];
    full.extend_from_slice(args);

    let before = repo_state(&git_env);
    let (git_code, git_out) = run_in(&git_env, "git", &full);
    assert_eq!(repo_state(&git_env), before, "git {full:?} changed the repository");
    assert_eq!(git_code, expected_exit, "git {full:?}:\n{git_out}");

    let before = repo_state(&veyra_env);
    let (code, out) = run_in(&veyra_env, "veyra", &full);
    assert_eq!(repo_state(&veyra_env), before, "veyra {full:?} changed the repository:\n{out}");
    assert_eq!(code, git_code, "veyra {full:?} exit code:\n{out}");
    assert_eq!(listing(&out), listing(&git_out), "veyra {full:?} listing:\n{out}\ngit:\n{git_out}");
    veyra_env.git(&["fsck", "--strict", "--no-dangling"]);
}

fn base_commit(env: &Env) {
    env.write("a.txt", "a\n");
    env.git(&["add", "a.txt"]);
    env.git(&["commit", "-qm", "c1"]);
}

#[test]
fn commit_dry_run_with_staged_changes_commits_nothing() {
    require_git!();
    let staged = |env: &Env| {
        base_commit(env);
        env.write("z.txt", "z\n");
        env.git(&["add", "z.txt"]);
        env.write("u.txt", "untracked\n");
    };
    commit_dry_run_matches_git(staged, &["--dry-run", "-m", "dry"], 0);
    // Without -m: no editor is started, and still nothing is committed.
    commit_dry_run_matches_git(staged, &["--dry-run"], 0);
    // A failing pre-commit hook doesn't run in a dry run, like git.
    commit_dry_run_matches_git(
        |env: &Env| {
            staged(env);
            install_hook(env, "pre-commit", "echo ran > hook-ran\nexit 1");
        },
        &["--dry-run", "-m", "dry"],
        0,
    );
}

#[test]
fn commit_dry_run_with_nothing_staged_exits_1() {
    require_git!();
    commit_dry_run_matches_git(base_commit, &["--dry-run", "-m", "dry"], 1);
    commit_dry_run_matches_git(base_commit, &["--dry-run", "--allow-empty", "-m", "dry"], 1);
    let dirty = |env: &Env| {
        base_commit(env);
        env.write("a.txt", "changed\n");
        env.write("u.txt", "untracked\n");
    };
    commit_dry_run_matches_git(dirty, &["--dry-run", "-m", "dry"], 1);
    // An unborn branch with nothing staged.
    commit_dry_run_matches_git(|env: &Env| env.write("u.txt", "untracked\n"), &["--dry-run", "-m", "dry"], 1);
}

#[test]
fn commit_all_dry_run_leaves_the_index_alone() {
    require_git!();
    let dirty = |env: &Env| {
        base_commit(env);
        env.write("b.txt", "b\n");
        env.git(&["add", "b.txt"]);
        env.git(&["commit", "-qm", "c2"]);
        env.write("a.txt", "staged\n");
        env.git(&["add", "a.txt"]);
        env.write("a.txt", "worktree\n");
        std::fs::remove_file(env.repo.join("b.txt")).unwrap();
        env.write("n.txt", "new\n");
        env.git(&["add", "n.txt"]);
        std::fs::remove_file(env.repo.join("n.txt")).unwrap();
        env.write("u.txt", "untracked\n");
    };
    commit_dry_run_matches_git(dirty, &["--dry-run", "-a", "-m", "dry"], 0);
    commit_dry_run_matches_git(dirty, &["--dry-run", "-m", "dry"], 0);
    // Staged, then changed back in the working tree: `-a` would commit nothing.
    let reverted = |env: &Env| {
        base_commit(env);
        env.write("a.txt", "staged\n");
        env.git(&["add", "a.txt"]);
        env.write("a.txt", "a\n");
    };
    commit_dry_run_matches_git(reverted, &["--dry-run", "-a", "-m", "dry"], 1);
}

#[test]
fn commit_amend_dry_run_compares_with_the_parent() {
    require_git!();
    let two = |env: &Env| {
        base_commit(env);
        env.write("b.txt", "b\n");
        env.git(&["add", "b.txt"]);
        env.git(&["commit", "-qm", "c2"]);
    };
    commit_dry_run_matches_git(two, &["--amend", "--dry-run", "-m", "dry"], 0);
    commit_dry_run_matches_git(base_commit, &["--amend", "--dry-run", "-m", "dry"], 0);
    let empty_last = |env: &Env| {
        base_commit(env);
        env.git(&["commit", "-q", "--allow-empty", "-m", "empty"]);
    };
    commit_dry_run_matches_git(empty_last, &["--amend", "--dry-run", "-m", "dry"], 1);
}

#[test]
fn commit_dry_run_during_a_merge() {
    require_git!();
    let conflicted = |env: &Env| {
        base_commit(env);
        env.git(&["switch", "-qc", "other"]);
        env.write("a.txt", "theirs\n");
        env.git(&["commit", "-qam", "theirs"]);
        env.git(&["switch", "-q", "main"]);
        env.write("a.txt", "ours\n");
        env.git(&["commit", "-qam", "ours"]);
        let mut cmd = Command::new("git");
        env.apply(&mut cmd);
        assert!(!cmd.current_dir(&env.repo).args(["merge", "-q", "other"]).output().unwrap().status.success());
    };
    commit_dry_run_matches_git(conflicted, &["--dry-run", "-m", "dry"], 1);
    commit_dry_run_matches_git(conflicted, &["--dry-run", "-a", "-m", "dry"], 0);
    // Git counts a staged change as something to commit even while another path is unmerged.
    let conflicted_and_staged = |env: &Env| {
        conflicted(env);
        env.write("s.txt", "s\n");
        env.git(&["add", "s.txt"]);
    };
    commit_dry_run_matches_git(conflicted_and_staged, &["--dry-run", "-m", "dry"], 0);
}

#[test]
fn push_dry_run_changes_nothing_and_journals_nothing() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "a\n", "c1");
    env.ok(&["push", "-u"]);
    env.commit_file("a.txt", "b\n", "c2");
    env.ok(&["tag", "v1"]);
    env.ok(&["branch", "topic"]);
    let remote = || git_in(&env, &bare, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    for args in [
        &["push", "--dry-run"][..],
        &["push", "-n", "-u", "origin", "topic"],
        &["push", "--dry-run", "--tags"],
        &["push", "--dry-run", "--delete", "origin", "main"],
        &["push", "--dry-run", "--force", "origin", "topic:main"],
    ] {
        let (before, remote_before) = (repo_state(&env), remote());
        let (git_code, _) = run_in(&env, "git", args);
        assert_eq!((repo_state(&env), remote()), (before.clone(), remote_before.clone()), "git {args:?}");
        let (code, out) = run_in(&env, "veyra", args);
        assert_eq!(remote(), remote_before, "veyra {args:?} changed the remote:\n{out}");
        assert_eq!(repo_state(&env), before, "veyra {args:?} changed the repository or journal:\n{out}");
        assert_eq!(code, git_code, "veyra {args:?}:\n{out}");
    }
}

#[test]
fn pre_push_hook_sees_the_updates_and_can_block() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "a\n", "c1");
    install_hook(&env, "pre-push", "cat > .git/pre-push-input\necho \"$1 $2\" > .git/pre-push-args\nexit 1");
    env.veyra(&["push", "-u"]).assert().failure().stderr(predicate::str::contains("pre-push hook failed"));
    assert_eq!(git_in(&env, &bare, &["branch"]), "", "nothing was pushed");
    let input = std::fs::read_to_string(env.repo.join(".git/pre-push-input")).unwrap();
    let head = env.git(&["rev-parse", "HEAD"]);
    assert!(input.starts_with(&format!("refs/heads/main {} refs/heads/main 0000000", head.trim())), "{input}");
    assert!(std::fs::read_to_string(env.repo.join(".git/pre-push-args")).unwrap().starts_with("origin "));
    env.ok(&["push", "-u", "--no-verify"]);
    assert!(git_in(&env, &bare, &["branch"]).contains("main"));
}

#[test]
fn blame_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "one\ntwo\nthree\n", "first");
    env.commit_file("a.txt", "one\nTWO\nthree\nfour\n", "second");
    let ours: serde_json::Value = serde_json::from_str(&env.ok(&["blame", "a.txt", "--json"])).unwrap();
    let git = env.git(&["blame", "-l", "-s", "a.txt"]);
    let git_ids: Vec<&str> =
        git.lines().map(|l| l.split_whitespace().next().unwrap().trim_start_matches('^')).collect();
    let our_ids: Vec<String> =
        ours.as_array().unwrap().iter().map(|l| l["commit"].as_str().unwrap().to_owned()).collect();
    assert_eq!(our_ids.len(), 4);
    for (o, g) in our_ids.iter().zip(&git_ids) {
        assert!(o.starts_with(g) || g.starts_with(o.as_str()), "{o} vs {g}");
    }
    assert_eq!(ours[1]["text"], "TWO");
    assert!(env.ok(&["blame", "a.txt", "-L", "2,2"]).lines().count() == 1);
}

#[test]
fn log_graph_draws_merges() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "base");
    env.ok(&["switch", "-c", "feature"]);
    env.commit_file("f.txt", "f\n", "feature work");
    env.ok(&["switch", "main"]);
    env.commit_file("m.txt", "m\n", "main work");
    env.ok(&["merge", "feature"]);
    let graph = env.ok(&["log", "--graph"]);
    assert!(graph.contains("|\\"), "{graph}");
    assert!(graph.contains("|/"), "{graph}");
    assert_eq!(graph.lines().filter(|l| l.contains('*')).count(), 4, "{graph}");
}

#[test]
fn clean_removes_untracked_files_recoverably() {
    require_git!();
    let env = Env::new();
    env.commit_file("src/a.txt", "a\n", "c1");
    env.write("src/junk.tmp", "junk\n");
    env.write("build/out.bin", "artifact\n");
    env.veyra(&["clean"]).assert().failure().stderr(predicate::str::contains("-f"));
    let dry = env.ok(&["clean", "-n"]);
    assert!(dry.contains("src/junk.tmp") && !dry.contains("build/out.bin"), "without -d, untracked dirs stay: {dry}");
    env.ok(&["clean", "-f", "-d"]);
    assert_eq!(env.read("src/junk.tmp"), None);
    assert_eq!(env.read("build/out.bin"), None);
    env.ok(&["undo"]);
    assert_eq!(env.read("build/out.bin").as_deref(), Some("artifact\n"));
}

#[test]
fn branch_rename_keeps_the_reflog_and_upstream() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.commit_file("a.txt", "b\n", "c2");
    env.ok(&["config", "branch.main.remote", "origin"]);
    let before = env.git(&["reflog", "show", "main"]).lines().count();
    env.ok(&["branch", "-m", "trunk"]);
    let after = env.git(&["reflog", "show", "trunk"]).lines().count();
    assert_eq!(after, before + 1, "history kept plus the rename entry");
    assert_eq!(env.git(&["config", "branch.trunk.remote"]).trim(), "origin");
    assert_eq!(env.git(&["branch", "--show-current"]).trim(), "trunk");
}

#[test]
fn interactive_rebase_drops_rewords_and_squashes() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("one.txt", "1\n", "c1");
    env.commit_file("two.txt", "2\n", "c2");
    env.commit_file("three.txt", "3\n", "c3");
    env.commit_file("four.txt", "4\n", "c4");

    // drop c2, fold c3 into c1 (fixup), reword c4.
    let seq = awk_editor(
        &env,
        "todo",
        r#"/^pick [0-9a-f]+ c2$/ { sub(/^pick/, "drop") } /^pick [0-9a-f]+ c3$/ { sub(/^pick/, "fixup") } /^pick [0-9a-f]+ c4$/ { sub(/^pick/, "reword") } { print }"#,
    );
    let message = awk_editor(&env, "message", r#"NR == 1 { $0 = "c4 reworded" } { print }"#);
    let out = env
        .veyra(&["rebase", "-i", "main"])
        .env("GIT_SEQUENCE_EDITOR", seq)
        .env("GIT_EDITOR", message)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(env.git(&["log", "--format=%s"]), "c4 reworded\nc1\nbase\n");
    assert_eq!(env.read("two.txt"), None, "c2 was dropped");
    assert_eq!(env.read("three.txt").as_deref(), Some("3\n"), "c3 was folded into c1");
    assert_eq!(env.git(&["show", "--name-only", "--format=", "HEAD~1"]), "one.txt\nthree.txt\n");
    env.assert_git_clean_and_valid();
    env.ok(&["undo"]);
    assert_eq!(env.git(&["log", "--format=%s"]).lines().count(), 5, "undo restores all four commits");
}

#[test]
fn interactive_rebase_can_reorder_and_stop_to_edit() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.commit_file("x.txt", "x\n", "cx");
    env.commit_file("y.txt", "y\n", "cy");
    // Swap the two commits and stop at cx to amend it.
    let seq = awk_editor(
        &env,
        "todo",
        r#"/ cx$/ { sub(/^pick/, "edit"); held = $0; next } / cy$/ { print; print held; next } { print }"#,
    );
    env.veyra(&["rebase", "-i", "HEAD~2"])
        .env("GIT_SEQUENCE_EDITOR", seq)
        .assert()
        .success()
        .stdout(predicate::str::contains("Stopped at"));
    env.write("x.txt", "x amended\n");
    env.ok(&["add", "x.txt"]);
    env.ok(&["commit", "--amend", "--no-edit"]);
    env.ok(&["rebase", "--continue"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "cx\ncy\nbase\n");
    assert_eq!(env.read("x.txt").as_deref(), Some("x amended\n"));
    env.assert_git_clean_and_valid();
}

#[test]
fn add_patch_stages_selected_hunks_only() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n", "c1");
    env.write("a.txt", "A\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nL\n");
    assert_cmd::Command::from_std(env.veyra(&["add", "-p"]))
        .write_stdin("y\nn\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Staged 1 change"));
    let staged = env.git(&["diff", "--cached"]);
    assert!(staged.contains("+A") && !staged.contains("+L"), "{staged}");
    let unstaged = env.git(&["diff"]);
    assert!(unstaged.contains("+L") && !unstaged.contains("+A"), "{unstaged}");
    env.git(&["fsck", "--strict"]);
}

#[test]
fn branch_cleanup_and_compare() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "base");
    env.ok(&["branch", "merged-one"]);
    env.ok(&["switch", "-c", "wip"]);
    env.commit_file("w.txt", "w\n", "wip work");
    env.ok(&["switch", "main"]);

    let cmp: serde_json::Value = serde_json::from_str(&env.ok(&["branch", "compare", "wip", "--json"])).unwrap();
    assert_eq!((cmp["ahead"].as_u64(), cmp["behind"].as_u64()), (Some(1), Some(0)));
    assert_eq!(cmp["changed_files"], serde_json::json!(["w.txt"]));

    assert!(env.ok(&["branch", "cleanup", "--dry-run"]).contains("merged-one"));
    env.ok(&["branch", "cleanup"]);
    let branches = env.git(&["branch"]);
    assert!(!branches.contains("merged-one") && branches.contains("wip"), "only merged branches go: {branches}");
    env.ok(&["undo"]);
    assert!(env.git(&["branch"]).contains("merged-one"));
}

#[test]
fn sync_fast_forwards_or_rebases_onto_the_upstream() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "a\n", "c1");
    env.ok(&["push", "-u"]);
    let other = env.home.join("other");
    git_in(&env, &env.home, &["clone", "-q", bare.to_str().unwrap(), other.to_str().unwrap()]);
    std::fs::write(other.join("b.txt"), "b\n").unwrap();
    git_in(&env, &other, &["add", "b.txt"]);
    git_in(&env, &other, &["commit", "-qm", "their commit"]);
    git_in(&env, &other, &["push", "-q", "origin", "main"]);

    env.ok(&["sync"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "their commit\nc1\n", "fast-forwarded");

    // Now both sides have new commits: sync rebases ours on top, and --push publishes.
    std::fs::write(other.join("c.txt"), "c\n").unwrap();
    git_in(&env, &other, &["add", "c.txt"]);
    git_in(&env, &other, &["commit", "-qm", "their second"]);
    git_in(&env, &other, &["push", "-q", "origin", "main"]);
    env.commit_file("d.txt", "d\n", "our commit");
    env.ok(&["sync", "--push"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "our commit\ntheir second\ntheir commit\nc1\n");
    assert_eq!(git_in(&env, &bare, &["log", "-1", "--format=%s", "main"]).trim(), "our commit");
}

/// `sync --push` refuses what `push` refuses, and before it fetches or moves anything.
#[test]
fn sync_push_refuses_before_it_fetches() {
    require_git!();
    let env = feature_from_main();
    // A new commit on both sides.
    let other = env.home.join("other");
    git_in(&env, &env.home, &["clone", "-q", "../origin", other.to_str().unwrap()]);
    std::fs::write(other.join("c.txt"), "c\n").unwrap();
    git_in(&env, &other, &["add", "c.txt"]);
    git_in(&env, &other, &["commit", "-qm", "their commit"]);
    git_in(&env, &other, &["push", "-q", "origin", "main"]);

    for (settings, says) in [
        (&[][..], &["`veyra push origin HEAD`", "`veyra push origin HEAD:main`", "`veyra sync`"][..]),
        (&["push.default=nothing"], &["push.default is 'nothing'", "`veyra sync`"]),
        (&["push.default=matching"], &["push.default is 'matching'"]),
        (&["remote.origin.push=refs/heads/*"], &["remote.origin.push"]),
        (&["remote.origin.push=nosuch"], &["remote.origin.push"]),
        (&["remote.pushDefault=nosuch"], &["no such remote 'nosuch'"]),
    ] {
        let veyra = push_in_copy(&env, true, &[], settings, "sync --push");
        assert!(!veyra.ok && !veyra.changed, "{settings:?}: {}\n{}", veyra.said, veyra.published);
        for part in says {
            assert!(veyra.said.contains(part), "{settings:?} doesn't say {part}: {}", veyra.said);
        }
    }

    // A rebase that stops with a conflict isn't pushed, although its detached HEAD could be with this setting.
    env.steps(&["switch -qc clash theirs", "a.txt=clash", "commit -qam clash", "switch -q feature"]);
    let gerrit = ["remote.origin.push=HEAD:refs/for/main"];
    let stopped = push_in_copy(&env, true, &["push -q -f origin clash:main"], &gerrit, "sync --push");
    assert!(!stopped.ok && stopped.said.contains("CONFLICT"), "{}", stopped.said);
    assert!(!stopped.published.contains("for/main"), "{}", stopped.published);

    // Where it is clear, it goes there, like `pull --rebase` and `push` in Git.
    let heads = |remote: &str| {
        let format = "--format=%(refname:short) %(contents:subject)";
        env.git(&["-C", &format!("../{remote}"), "for-each-ref", format])
    };
    env.git(&["config", "remote.pushDefault", "fork"]);
    env.ok(&["sync", "--push"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "work\ntheir commit\nc1\n");
    assert_eq!((heads("origin"), heads("fork")), ("main their commit\n".into(), "feature work\nmain c1\n".into()));
    env.git(&["config", "--unset", "remote.pushDefault"]);
    env.git(&["config", "push.default", "upstream"]);
    env.ok(&["sync", "--push"]);
    assert_eq!((heads("origin"), heads("fork")), ("main work\n".into(), "feature work\nmain c1\n".into()));
}

#[test]
fn interactive_rebase_exec_and_break() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.commit_file("one.txt", "1\n", "c1");
    env.commit_file("two.txt", "2\n", "c2");

    let seq = awk_editor(
        &env,
        "todo",
        r#"{ print } / c1$/ { print "exec echo ok > .git/exec-ran" } / c2$/ { print "break" }"#,
    );
    env.veyra(&["rebase", "-i", "HEAD~2"])
        .env("GIT_SEQUENCE_EDITOR", seq)
        .assert()
        .success()
        .stdout(predicate::str::contains("break"));
    assert!(env.repo.join(".git/exec-ran").exists(), "exec ran after c1");
    assert!(env.ok(&["status"]).contains("rebasing"));
    env.ok(&["rebase", "--continue"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "c2\nc1\nbase\n");

    let failing = awk_editor(&env, "failing", r#"{ print } / c1$/ { print "exec exit 3" }"#);
    env.veyra(&["rebase", "-i", "HEAD~2"])
        .env("GIT_SEQUENCE_EDITOR", failing)
        .assert()
        .failure()
        .stdout(predicate::str::contains("exit code 3"));
    env.ok(&["rebase", "--continue"]);
    assert_eq!(env.git(&["log", "--format=%s"]), "c2\nc1\nbase\n");
    env.assert_git_clean_and_valid();
}

#[test]
fn incremental_pushes_send_deltas() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    let big: String = (0..30_000).map(|i| format!("line number {i} of a large file\n")).collect();
    env.commit_file("big.txt", &big, "big file");
    env.ok(&["push", "-u", "--json"]);

    let edited = big.replacen("line number 15000 ", "LINE NUMBER 15000 (edited) ", 1);
    env.commit_file("big.txt", &edited, "small edit");
    let out: serde_json::Value = serde_json::from_str(&env.ok(&["push", "--json"])).unwrap();
    let bytes = out["bytes"].as_u64().unwrap();
    assert!(bytes < 4_000, "an incremental push of a one-line edit should be tiny, was {bytes} bytes");
    git_in(&env, &bare, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(git_in(&env, &bare, &["show", "main:big.txt"]), edited, "the remote reconstructed the delta exactly");
}

/// 400 lines, of which one is `version`. So a version is worth sending as a change of another one.
fn long_file(version: &str) -> String {
    (0..400).map(|i| if i == 200 { format!("{version}\n") } else { format!("line {i}\n") }).collect()
}

/// `origin` as a server that checks all objects. It keeps the packs it gets, with what it had to add, or unpacks them.
fn strict_origin(env: &Env, keeps_packs: bool) -> PathBuf {
    let bare = bare_origin(env);
    git_in(env, &bare, &["config", "receive.fsckObjects", "true"]);
    git_in(env, &bare, &["config", "receive.unpackLimit", if keeps_packs { "1" } else { "10000" }]);
    bare
}

/// `branch` arrived on the remote, everything there is sound, and no pack has an object twice. Returns how many deltas it takes
/// at most to get an object.
fn arrived(env: &Env, bare: &std::path::Path, branch: &str) -> usize {
    assert_eq!(git_in(env, bare, &["rev-parse", branch]), env.git(&["rev-parse", branch]), "{branch}");
    git_in(env, bare, &["fsck", "--strict", "--no-dangling"]);
    let mut longest = 0;
    for file in std::fs::read_dir(bare.join("objects/pack")).unwrap() {
        let file = file.unwrap().path();
        if file.extension().is_none_or(|ext| ext != "idx") {
            continue;
        }
        // <id> <type> <size> <size in the pack> <offset>, and for a delta its depth and its base.
        let objects = git_in(env, bare, &["verify-pack", "-v", file.to_str().unwrap()]);
        let objects: Vec<Vec<&str>> = objects.lines().map(|line| line.split_whitespace().collect()).collect();
        let mut seen = std::collections::HashSet::new();
        for object in objects.iter().filter(|object| object[0].len() == 40) {
            assert!(seen.insert(object[0]), "{} is there twice", object[0]);
            longest = longest.max(object.get(5).map_or(0, |depth| depth.parse().unwrap()));
        }
    }
    longest
}

/// Commit after commit, `<file>=<version>` for each file that changes and `!<file>` for one that goes away. `mark` makes the
/// versions different from those of other branches.
fn commit_versions(env: &Env, mark: &str, commits: &[&str]) {
    for commit in commits {
        for change in commit.split(' ') {
            match change.split_once('=') {
                Some((file, version)) => env.write(file, &long_file(&format!("{version} {mark}"))),
                None => std::fs::remove_file(env.repo.join(&change[1..])).unwrap(),
            }
        }
        env.git(&["add", "-A"]);
        env.git(&["commit", "-qm", commit]);
    }
}

/// Histories in which a delta of the previous version would go in a circle.
const CHANGED_BACK: &[&[&str]] = &[
    &["f=a", "f=b", "f=a"],
    &["f=a", "f=b", "f=c", "f=a", "f=c"],
    &["f=a g=b", "f=b g=a", "f=a g=b"],
    &["f=a g=b", "f=b g=c", "f=c g=a"],
    &["g=a", "!g h=b", "!h g=a"],
    &["g=a", "!g h=b", "!h k=c", "!k g=a"],
];

/// Each version was a delta of the one before, in a circle, so the remote couldn't make sense of any of them.
#[test]
fn files_that_change_back_can_be_pushed() {
    require_git!();
    for keeps_packs in [false, true] {
        let env = Env::new();
        let bare = strict_origin(&env, keeps_packs);
        commit_versions(&env, "", &["f=0"]);
        env.git(&["push", "-q", "origin", "main"]);
        for (i, commits) in CHANGED_BACK.iter().enumerate() {
            let branch = format!("w{i}");
            env.git(&["switch", "-qc", &branch, "main"]);
            commit_versions(&env, &branch, commits);
            env.ok(&["push", "origin", &branch]);
            arrived(&env, &bare, &branch);
        }
        // The two sides of a merge have the same versions in another order.
        env.git(&["switch", "-qc", "side", "main"]);
        commit_versions(&env, "", &["k=x", "k=y", "k=z"]);
        env.git(&["switch", "-qc", "merged", "main"]);
        commit_versions(&env, "", &["k=z", "k=y"]);
        env.git(&["merge", "-q", "-X", "theirs", "-m", "merge", "side"]);
        env.ok(&["push", "origin", "merged"]);
        arrived(&env, &bare, "merged");
    }
}

/// After a rebase, the remote has the versions from the old commits already. It took them for what the deltas are missing, and so
/// had them twice in the pack, which it refuses if it checks the objects, as GitHub seems to do.
#[test]
fn a_rebased_branch_can_be_pushed_to_a_remote_that_has_its_files() {
    require_git!();
    // (Without `ofs-delta`, the remote reads no deltas that say where in the pack their base is.)
    for (keeps_packs, reads_offsets) in [(true, true), (false, false), (true, false)] {
        let env = Env::new();
        let bare = strict_origin(&env, keeps_packs);
        if !reads_offsets {
            git_in(&env, &bare, &["config", "repack.useDeltaBaseOffset", "false"]);
        }
        commit_versions(&env, "", &["f=0"]);
        let histories: Vec<&[&str]> = [&["f=a", "f=b", "f=c"][..]].iter().chain(CHANGED_BACK).copied().collect();
        let branches: Vec<_> = (0..histories.len()).map(|i| format!("w{i}")).collect();
        for (branch, commits) in branches.iter().zip(histories) {
            env.git(&["switch", "-qc", branch, "main"]);
            commit_versions(&env, branch, commits);
        }
        env.git(&["push", "-q", "--all", "origin"]);
        env.git(&["switch", "-q", "main"]);
        commit_versions(&env, "", &["other=1"]);
        env.git(&["push", "-q", "origin", "main"]);
        for branch in &branches {
            env.git(&["rebase", "-q", "main", branch]);
            env.ok(&["push", "--force-with-lease", "origin", branch]);
            arrived(&env, &bare, branch);
        }
    }
}

/// The ids of new commits, which `git fast-import` makes of `history`.
fn import(env: &Env, history: &str) -> Vec<String> {
    let [input, marks] = ["history", "marks"].map(|name| env.home.join(name));
    std::fs::write(&input, history).unwrap();
    let mut git = git_cmd(env, &["fast-import", "--quiet", &format!("--export-marks={}", marks.display())]);
    git.stdin(std::fs::File::open(&input).unwrap());
    run_ok(git, "git fast-import");
    // `:<number> <id>`, in any order.
    let marks = std::fs::read_to_string(&marks).unwrap();
    let mut marks: Vec<(usize, &str)> =
        marks.lines().map(|line| line[1..].split_once(' ').unwrap()).map(|(n, id)| (n.parse().unwrap(), id)).collect();
    marks.sort();
    marks.into_iter().map(|(_, id)| id.to_owned()).collect()
}

/// What makes `git fast-import` commit number `n` with these parents, in which `files` have these versions.
fn import_commit(n: usize, parents: &[usize], files: &[(&str, String)]) -> String {
    let mut out =
        format!("commit refs/heads/any\nmark :{n}\ncommitter T <t@example.com> {} +0000\ndata 0\n", 1_700_000_000 + n);
    for (parent, command) in parents.iter().zip(["from", "merge"]) {
        out += &format!("{command} :{parent}\n");
    }
    for (file, version) in files {
        let content = long_file(version);
        out += &format!("M 100644 inline {file}\ndata {}\n{content}\n", content.len());
    }
    out + "\n"
}

/// A file with many versions is sent as deltas of deltas, but the chain ends somewhere: at an object that is sent whole, or that
/// the remote has.
#[test]
fn a_long_history_is_pushed_in_short_chains_of_deltas() {
    require_git!();
    let env = Env::new();
    let bare = strict_origin(&env, true);
    let parents = |n| if n > 1 { vec![n - 1] } else { Vec::new() };
    let history: String = (1..=240).map(|n| import_commit(n, &parents(n), &[("f", n.to_string())])).collect();
    let commits = import(&env, &history);
    for (branch, commit) in [("first", &commits[119]), ("rest", &commits[239])] {
        env.git(&["branch", branch, commit]);
        let out: serde_json::Value = serde_json::from_str(&env.ok(&["push", "--json", "origin", branch])).unwrap();
        let depth = arrived(&env, &bare, branch);
        assert!((10..=50).contains(&depth), "{branch}: {depth}");
        // For each version a commit, a tree and a delta, and the file is hardly ever sent as a whole.
        let bytes = out["bytes"].as_u64().unwrap();
        assert!(bytes < 120 * 300 + 2 * long_file("0").len() as u64, "{branch}: {bytes}");
    }
}

/// Branches of random commits, with one or two parents, in which a few files get one of a few versions.
#[test]
fn branches_of_any_history_can_be_pushed() {
    require_git!();
    for seed in 1..=4u64 {
        let env = Env::new();
        let bare = strict_origin(&env, seed % 2 == 0);
        if seed > 2 {
            git_in(&env, &bare, &["config", "repack.useDeltaBaseOffset", "false"]);
        }
        let mut state = seed;
        let mut random = |below: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % below
        };
        let mut history = String::new();
        for n in 1..=60 {
            let mut parents = Vec::new();
            if n > 1 {
                // (More often one of the last commits, so that there are long branches.)
                parents.push(n - 1 - random(n - 1).min(random(n - 1)));
                let second = 1 + random(n - 1);
                if random(4) == 0 && second != parents[0] {
                    parents.push(second);
                }
            }
            let files: Vec<_> =
                (0..=random(2)).map(|_| (["f", "g", "dir/h"][random(3)], random(5).to_string())).collect();
            history += &import_commit(n, &parents, &files);
        }
        let commits = import(&env, &history);
        for step in 0..5 {
            let branch = format!("b{}", random(3));
            env.git(&["update-ref", &format!("refs/heads/{branch}"), &commits[random(commits.len())]]);
            let out = env.veyra(&["push", "--force", "origin", &branch]).output().unwrap();
            assert!(out.status.success(), "seed {seed}, step {step}: {out:?}");
            arrived(&env, &bare, &branch);
        }
    }
}

/// Git says `[rejected]` if it doesn't even try, and `[remote rejected]` if the remote said no.
#[test]
fn a_push_says_when_the_remote_refuses_and_why() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a", "1\n", "one");
    env.ok(&["push", "origin", "main"]);
    env.ok(&["branch", "x"]);
    env.commit_file("a", "2\n", "two");
    let hook = bare.join("hooks/update");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    write_script(
        &hook,
        r"[ $1 = refs/heads/main ] || exit 0
printf 'main is '; echo 'closed'
printf '\033[31mreally\033[0m\007\n' >&2
exit 1",
    );
    git_in(&env, &bare, &["config", "receive.advertiseAtomic", "false"]);
    let push = |args: &[&str]| {
        let out = env.veyra(&[&["push"], args].concat()).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        [out.stdout, out.stderr].map(|text| String::from_utf8(text).unwrap())
    };
    let [out, err] = push(&["origin", "main", "x"]);
    assert!(out.contains(" ! [remote rejected] main -> main ("), "{out}");
    assert!(out.contains(" * [new branch]      x -> x"), "{out}");
    assert!(err.contains("remote: main is closed\n") && err.contains("remote: really\n"), "{err:?}");
    assert!(err.contains("hint: 'origin' itself refused this"), "{err}");
    let head = git_in(&env, &bare, &["rev-parse", "main"]);
    assert_eq!(head, env.git(&["rev-parse", "origin/main"]));

    let [out, _] = push(&["--json", "origin", "main", "x"]);
    let out: serde_json::Value = serde_json::from_str(&out).unwrap();
    let (main, x) = (&out["refs"][0], &out["refs"][1]);
    assert_eq!((&main["result"], &x["result"]), (&"remote-rejected".into(), &"up-to-date".into()), "{out}");
    let why = main["reason"].as_str().unwrap();
    assert!(!why.is_empty() && x["reason"].is_null(), "{out}");
    assert_eq!(main["status"], format!("RejectedByRemote({why:?})"), "scripts may read this");
    assert_eq!(out["remote_says"][0], "main is closed");

    // Refused here.
    env.git(&["reset", "-q", "--hard", "HEAD~1"]);
    env.git(&["commit", "-q", "--amend", "-m", "other"]);
    let [out, err] = push(&["origin", "main"]);
    assert!(out.contains(" ! [rejected]        main -> main (non-fast-forward"), "{out}");
    assert!(!err.contains("itself refused"), "{err}");
    let [out, _] = push(&["--json", "origin", "main"]);
    let out: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["refs"][0]["result"], "rejected", "{out}");

    // The remote doesn't take the objects.
    git_in(&env, &bare, &["config", "receive.maxInputSize", "20"]);
    env.git(&["branch", "big"]);
    let [out, err] = push(&["origin", "big"]);
    assert!(out.contains(" ! [remote rejected] big -> big (the objects can't be unpacked there: "), "{out}");
    assert!(err.contains("remote: "), "{err}");
    let [out, _] = push(&["--json", "origin", "big"]);
    let out: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["refs"][0]["result"], "remote-rejected", "{out}");
    assert!(env.git(&["for-each-ref", "refs/remotes/origin/big"]).is_empty());

    // It stops reading long before it has all of them.
    let mut state = 1u64;
    let noise = std::iter::repeat_with(|| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 56) as u8
    });
    std::fs::write(env.repo.join("noise"), noise.take(4_000_000).collect::<Vec<_>>()).unwrap();
    env.git(&["add", "noise"]);
    env.git(&["commit", "-qm", "noise"]);
    env.git(&["branch", "bigger"]);
    let [out, err] = push(&["origin", "bigger"]);
    assert!(
        out.contains(" ! [remote rejected] bigger -> bigger (the objects can't be unpacked there: "),
        "{out} {err}"
    );
    assert!(err.contains("remote: "), "{err}");
}

#[test]
fn branch_graph_and_explain() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "feature/auth"]);
    env.commit_file("auth/login.ts", "login\n", "auth");
    env.ok(&["switch", "-c", "feature/auth-refresh"]);
    env.commit_file("auth/refresh.ts", "refresh\n", "refresh");
    env.ok(&["switch", "main"]);
    env.ok(&["switch", "-c", "hotfix"]);
    env.commit_file("a.txt", "hotfix\n", "hotfix");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "main moved\n", "main moved");

    let graph: serde_json::Value = serde_json::from_str(&env.ok(&["branch", "graph", "--json"])).unwrap();
    let parent_of = |b: &str| graph.as_array().unwrap().iter().find(|n| n["branch"] == b).unwrap()["parent"].clone();
    assert_eq!(parent_of("feature/auth-refresh"), "feature/auth");
    assert_eq!(parent_of("feature/auth"), "main");
    assert_eq!(parent_of("hotfix"), "main");
    let text = env.ok(&["branch", "graph"]);
    assert!(text.contains("└── feature/auth-refresh") || text.contains("├── feature/auth-refresh"), "{text}");

    let ex: serde_json::Value = serde_json::from_str(&env.ok(&["branch", "explain", "hotfix", "--json"])).unwrap();
    assert_eq!(ex["base"], "main");
    assert_eq!((ex["ahead"].as_u64(), ex["behind"].as_u64()), (Some(1), Some(1)));
    assert_eq!(ex["conflicts"], serde_json::json!(["a.txt"]), "in-memory merge preview finds the conflict");
    assert_eq!(env.git(&["status", "--porcelain"]), "", "the preview wrote nothing");
    let ex2: serde_json::Value =
        serde_json::from_str(&env.ok(&["branch", "explain", "feature/auth", "--json"])).unwrap();
    assert_eq!(ex2["areas"]["auth"], 1);
}

#[test]
fn add_patch_can_split_a_hunk() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "1\n2\n3\n4\n5\n", "c1");
    env.write("a.txt", "1\nTWO\n3\nFOUR\n5\n");
    assert_cmd::Command::from_std(env.veyra(&["add", "-p"])).write_stdin("s\nn\ny\n").assert().success();
    let staged = env.git(&["diff", "--cached"]);
    assert!(staged.contains("+FOUR") && !staged.contains("+TWO"), "{staged}");
}

/// Configure SSH signing with a fresh key; returns false if ssh-keygen is unavailable.
fn setup_ssh_signing(env: &Env) -> bool {
    let key = env.home.join("signing_key");
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "test@example.com", "-f"])
        .arg(&key)
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        return false;
    }
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let allowed = env.home.join("allowed_signers");
    std::fs::write(&allowed, format!("test@example.com namespaces=\"git\" {}", public.trim())).unwrap();
    let path = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
    env.ok(&["config", "gpg.format", "ssh"]);
    env.ok(&["config", "user.signingkey", &path(&key)]);
    env.ok(&["config", "gpg.ssh.allowedSignersFile", &path(&allowed)]);
    true
}

#[test]
fn signed_commits_and_tags_verify_in_git_and_veyra() {
    require_git!();
    let env = Env::new();
    if !setup_ssh_signing(&env) {
        eprintln!("skipping: ssh-keygen not available");
        return;
    }
    env.commit_file("a.txt", "a\n", "unsigned");
    env.write("a.txt", "b\n");
    env.ok(&["add", "a.txt"]);
    env.ok(&["commit", "-S", "-m", "signed"]);
    env.git(&["verify-commit", "HEAD"]);
    let v: serde_json::Value = serde_json::from_str(&env.ok(&["verify", "commit", "--json"])).unwrap();
    assert_eq!(v["valid"], true, "{v}");
    assert_eq!(v["format"], "ssh");

    env.ok(&["tag", "-s", "v1.0.0", "-m", "signed release"]);
    env.git(&["verify-tag", "v1.0.0"]);
    env.ok(&["verify", "tag", "v1.0.0"]);

    env.ok(&["config", "commit.gpgSign", "true"]);
    env.commit_file("a.txt", "c\n", "signed by config");
    env.git(&["verify-commit", "HEAD"]);
    let hist: serde_json::Value = serde_json::from_str(&env.ok(&["verify", "--history", "--json"])).unwrap();
    assert_eq!((hist["good"].as_u64(), hist["unsigned"].as_u64(), hist["bad"].as_u64()), (Some(2), Some(1), Some(0)));
    env.veyra(&["verify", "commit", "HEAD~2"]).assert().failure();
}

/// A signed tag or commit made by Veyra is byte-for-byte the object Git makes from the same
/// input. SSH Ed25519 signatures are deterministic, so with a fixed date the whole object,
/// signature included, must match: Git puts the signature straight after the message, with
/// no blank line between them (and only the header's blank line before an empty message).
#[test]
fn signed_tags_and_commits_are_the_objects_git_writes() {
    require_git!();
    let env = Env::new();
    if !setup_ssh_signing(&env) {
        eprintln!("skipping: ssh-keygen not available");
        return;
    }
    env.commit_file("a.txt", "a\n", "c1");
    let file = outside_file(&env, "msg.txt", "from a file\n\nwith a body\n");
    let fixed = |mut cmd: Command| -> assert_cmd::assert::Assert {
        cmd.env("GIT_AUTHOR_DATE", "1700000000 +0000").env("GIT_COMMITTER_DATE", "1700000000 +0000");
        assert_cmd::Command::from_std(cmd).write_stdin("").assert().success()
    };
    let raw = |kind: &str, rev: &str| env.git(&["cat-file", kind, rev]);

    let cases: [&[&str]; 8] = [
        &["-s", "-m", "one line"],
        &["-s", "-m", "first", "-m", "second paragraph"],
        &["-s", "-m", "multi\nline\n"],
        &["-s", "-m", "no trailing newline"],
        &["-s", "-m", MESSY_MESSAGE],
        &["-s", "-m", ""],
        &["-s", "-F", &file],
        &["-a", "-m", "signed by tag.gpgSign"],
    ];
    for (i, flags) in cases.iter().enumerate() {
        let by_config = flags[0] == "-a";
        if by_config {
            env.ok(&["config", "tag.gpgSign", "true"]);
        }
        let mut args = vec!["tag", "t"];
        args.extend_from_slice(flags);
        fixed(git_cmd(&env, &args));
        let git_made = raw("tag", "t");
        assert!(git_made.contains("-----BEGIN SSH SIGNATURE-----"), "case {i}: git signed the tag");
        env.git(&["tag", "-d", "t"]);
        fixed(env.veyra(&args));
        assert_eq!(raw("tag", "t"), git_made, "case {i} ({flags:?}): the tag object differs from git's");
        env.git(&["verify-tag", "t"]);
        env.ok(&["verify", "tag", "t"]);
        env.git(&["tag", "-d", "t"]);
        if by_config {
            env.ok(&["config", "--unset", "tag.gpgSign"]);
        }
    }

    // Signed commits: same message, tree, parent and dates give the same commit id.
    for msg in ["signed commit", "subject\n\nbody\n"] {
        fixed(git_cmd(&env, &["commit", "--allow-empty", "-S", "-m", msg]));
        let git_made = env.git(&["rev-parse", "HEAD"]);
        env.git(&["reset", "-q", "--soft", "HEAD~1"]);
        fixed(env.veyra(&["commit", "--allow-empty", "-S", "-m", msg]));
        assert_eq!(env.git(&["rev-parse", "HEAD"]), git_made, "{msg:?}: {}", raw("commit", "HEAD"));
        env.git(&["verify-commit", "HEAD"]);
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn maintenance_packs_and_prunes_without_losing_journal_objects() {
    require_git!();
    let env = Env::new();
    for i in 0..5 {
        env.commit_file("a.txt", &format!("version {i}\n"), &format!("c{i}"));
    }
    env.write("draft.txt", "only in a checkpoint\n");
    env.ok(&["checkpoint", "-m", "keep me"]);
    std::fs::remove_file(env.repo.join("draft.txt")).unwrap();
    // Garbage: an unreachable blob, written by git.
    let garbage = env.git(&["hash-object", "-w", "--stdin"]);
    let _ = garbage;

    let before: serde_json::Value = serde_json::from_str(&env.ok(&["storage", "stats", "--json"])).unwrap();
    assert!(before["loose_objects"].as_u64().unwrap() > 10);
    env.ok(&["maintenance", "run", "--prune-expire", "0s"]);
    let count = env.git(&["count-objects", "-v"]);
    assert!(count.contains("count: 0"), "everything was packed or pruned: {count}");
    env.git(&["fsck", "--strict", "--no-dangling"]);
    assert_eq!(env.git(&["log", "--format=%s"]).lines().count(), 5);

    // The checkpoint survived because the journal keeps its objects reachable.
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let id =
        list.as_array().unwrap().iter().find(|c| c["source"] == "keep me").unwrap()["id"].as_str().unwrap().to_owned();
    env.ok(&["checkpoint", "restore", &id]);
    assert_eq!(env.read("draft.txt").as_deref(), Some("only in a checkpoint\n"));
}

#[test]
fn worktrees_have_their_own_journal() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "base");
    let wt = env.home.join("feature-wt");
    env.ok(&["worktree", "add", wt.to_str().unwrap()]);
    let listing = env.git(&["worktree", "list"]);
    assert!(listing.contains("feature-wt") && listing.contains("[feature-wt]"), "{listing}");
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "a\n");

    // Work inside the linked worktree.
    let in_wt = |args: &[&str]| -> String {
        let mut cmd = Command::cargo_bin("veyra").unwrap();
        env.apply(&mut cmd);
        let out = cmd.current_dir(&wt).args(args).output().unwrap();
        assert!(out.status.success(), "veyra {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    std::fs::write(wt.join("b.txt"), "b\n").unwrap();
    in_wt(&["add", "b.txt"]);
    in_wt(&["commit", "-m", "work in worktree"]);
    assert_eq!(env.git(&["log", "-1", "--format=%s", "feature-wt"]).trim(), "work in worktree");
    let main_ops: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    assert!(
        main_ops.as_array().unwrap().iter().all(|o| o["summary"] != "commit"),
        "the main journal doesn't see the worktree's commit"
    );
    in_wt(&["undo"]);
    assert_eq!(env.git(&["log", "-1", "--format=%s", "feature-wt"]).trim(), "base");
    env.git(&["fsck", "--strict"]);

    env.ok(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
    assert!(!wt.exists());
    assert!(!env.git(&["worktree", "list"]).contains("feature-wt"));
}

#[test]
fn submodules_add_update_and_status() {
    require_git!();
    let env = Env::new();
    // A library repository to embed.
    let lib = env.home.join("lib");
    git_in(&env, &env.home, &["init", "-q", "-b", "main", lib.to_str().unwrap()]);
    std::fs::write(lib.join("lib.rs"), "pub fn lib() {}\n").unwrap();
    git_in(&env, &lib, &["add", "lib.rs"]);
    git_in(&env, &lib, &["commit", "-qm", "lib v1"]);
    let lib_v1 = git_in(&env, &lib, &["rev-parse", "HEAD"]).trim().to_owned();

    env.commit_file("app.rs", "fn main() {}\n", "app");
    env.ok(&["submodule", "add", lib.to_str().unwrap(), "vendor/lib"]);
    env.ok(&["commit", "-m", "add lib submodule"]);
    let status = env.git(&["submodule", "status"]);
    assert!(status.contains(&lib_v1) && status.contains("vendor/lib"), "{status}");
    assert_eq!(env.git(&["status", "--porcelain"]), "");

    // A fresh clone without submodules, completed by veyra.
    let clone = env.home.join("clone");
    git_in(
        &env,
        &env.home,
        &["-c", "protocol.file.allow=always", "clone", "-q", env.repo.to_str().unwrap(), clone.to_str().unwrap()],
    );
    let mut cmd = Command::cargo_bin("veyra").unwrap();
    env.apply(&mut cmd);
    let out = cmd.current_dir(&clone).args(["submodule", "update", "--init"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(clone.join("vendor/lib/lib.rs")).unwrap(), "pub fn lib() {}\n");
    let st = git_in(&env, &clone, &["submodule", "status"]);
    assert!(st.starts_with(' ') && st.contains(&lib_v1), "checked out at the recorded commit: {st}");
}

#[test]
fn sparse_checkout_matches_git_and_clone_scope_works() {
    require_git!();
    let env = Env::new();
    env.write("README.md", "root\n");
    env.write("frontend/app.ts", "app\n");
    env.write("backend/main.rs", "fn main() {}\n");
    env.write("packages/ui/button.ts", "button\n");
    env.write("packages/types/t.ts", "types\n");
    env.write(".veyra/scopes.toml", "[scope.web]\npaths = [\"frontend\", \"packages/ui\"]\n");
    env.ok(&["add", "-A"]);
    env.ok(&["commit", "-m", "monorepo"]);

    env.ok(&["sparse", "set", "frontend", "packages/ui"]);
    assert_eq!(env.read("backend/main.rs"), None);
    assert_eq!(env.read("packages/types/t.ts"), None);
    assert_eq!(env.read("frontend/app.ts").as_deref(), Some("app\n"));
    assert_eq!(env.git(&["status", "--porcelain"]), "", "git agrees nothing is modified or deleted");
    assert_eq!(env.git(&["sparse-checkout", "list"]), "frontend\npackages/ui\n");
    // Commits still contain the whole tree.
    env.commit_file("frontend/app.ts", "app v2\n", "edit in cone");
    assert!(env.git(&["ls-tree", "-r", "--name-only", "HEAD"]).contains("backend/main.rs"));

    env.ok(&["sparse", "disable"]);
    assert_eq!(env.read("backend/main.rs").as_deref(), Some("fn main() {}\n"));
    assert_eq!(env.git(&["status", "--porcelain"]), "");

    let clone = env.home.join("web-only");
    env.ok(&["clone", env.repo.to_str().unwrap(), clone.to_str().unwrap(), "--scope", "web"]);
    assert!(clone.join("frontend/app.ts").exists() && clone.join("packages/ui/button.ts").exists());
    assert!(!clone.join("backend").exists(), "backend is outside the scope");
    assert_eq!(git_in(&env, &clone, &["status", "--porcelain"]), "");
}

#[test]
fn sha256_repositories_work_end_to_end() {
    require_git!();
    let env = Env::new();
    let repo = env.home.join("sha256-repo");
    env.ok(&["init", "--object-format", "sha256", repo.to_str().unwrap()]);
    let run = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("veyra").unwrap();
        env.apply(&mut cmd);
        let out = cmd.current_dir(&repo).args(args).output().unwrap();
        assert!(out.status.success(), "veyra {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-m", "first sha256 commit"]);
    std::fs::write(repo.join("a.txt"), "hello again\n").unwrap();
    run(&["commit", "-am", "second"]);
    run(&["undo"]);
    assert_eq!(git_in(&env, &repo, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert_eq!(git_in(&env, &repo, &["rev-parse", "HEAD"]).trim().len(), 64);
    assert_eq!(git_in(&env, &repo, &["log", "--format=%s"]), "first sha256 commit\n");
    git_in(&env, &repo, &["fsck", "--strict"]);
}

#[test]
fn attestations_are_git_notes_and_verify() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    env.commit_file("a.txt", "a\n", "c1");
    env.ok(&["attest", "run", "--", "exit 0"]);
    env.ok(&["attest", "review", "--reviewer", "Ada <ada@example.com>", "-m", "LGTM"]);
    env.veyra(&["attest", "run", "--", "exit 4"]).assert().failure();

    let list: serde_json::Value = serde_json::from_str(&env.ok(&["attest", "list", "--json"])).unwrap();
    let atts = list["attestations"].as_array().unwrap();
    assert_eq!(atts.len(), 3);
    assert_eq!(atts[0]["statement"]["_type"], "https://in-toto.io/Statement/v1");
    assert_eq!(atts[0]["statement"]["predicate"]["success"], true);
    assert_eq!(atts[2]["statement"]["predicate"]["exit_code"], 4);
    let note = env.git(&["notes", "--ref", "veyra/attestations", "show", "HEAD"]);
    assert_eq!(note.lines().count(), 3, "git reads the same notes");

    if setup_ssh_signing(&env) {
        env.ok(&["attest", "review", "--sign", "-m", "signed approval"]);
        let v: serde_json::Value = serde_json::from_str(&env.ok(&["verify", "--provenance", "--json"])).unwrap();
        assert_eq!(v["bad"], 0);
        assert!(v["attestations"].as_array().unwrap().iter().any(|a| a["status"] == "signature good"), "{v}");
    }

    env.ok(&["push", "-u"]);
    env.ok(&["push", "origin", "refs/notes/veyra/attestations"]);
    assert!(
        git_in(&env, &bare, &["notes", "--ref", "veyra/attestations", "list"])
            .contains(&env.git(&["rev-parse", "HEAD"]).trim().to_string())
    );
}

const SEM_BASE: &str = "fn a() -> u32 { 1 }\nfn b() -> u32 { 1 }\n";
const SEM_MERGED: &str = "fn a() -> u32 { 2 }\nfn b() -> u32 { 3 }\n";

/// Two branches change adjacent functions: Git's line merge conflicts, Veyra merges per symbol.
fn diverge_on_adjacent_functions(env: &Env) {
    env.commit_file("lib.rs", SEM_BASE, "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("lib.rs", "fn a() -> u32 { 2 }\nfn b() -> u32 { 1 }\n", "change a");
    env.ok(&["switch", "main"]);
    env.commit_file("lib.rs", "fn a() -> u32 { 1 }\nfn b() -> u32 { 3 }\n", "change b");
}

#[test]
fn structural_merge_resolves_conflicts_in_different_functions() {
    require_git!();
    let env = Env::new();
    diverge_on_adjacent_functions(&env);
    let out = env.ok(&["merge", "topic"]);
    assert!(out.contains("Auto-resolved lib.rs"), "{out}");
    assert!(out.contains("function a: taken from theirs"), "{out}");
    assert_eq!(env.read("lib.rs").unwrap(), SEM_MERGED);
    assert_eq!(env.git(&["log", "-1", "--format=%p"]).split_whitespace().count(), 2);
    assert!(env.git(&["log", "-1", "--format=%B"]).contains("Veyra-Structural-Merge: lib.rs"));
    env.assert_git_clean_and_valid();

    // `veyra undo` restores the pre-merge state like any other operation.
    env.ok(&["undo"]);
    assert_eq!(env.git(&["log", "-1", "--format=%s"]).trim(), "change b");
}

#[test]
fn structural_merge_can_be_disabled_and_leaves_same_symbol_conflicts() {
    require_git!();
    let env = Env::new();
    diverge_on_adjacent_functions(&env);
    env.ok(&["config", "veyra.structuralMerge", "false"]);
    env.veyra(&["merge", "topic"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
    env.ok(&["merge", "--abort"]);

    // `stage`: resolved and staged, but the merge waits for review.
    env.ok(&["config", "veyra.structuralMerge", "stage"]);
    let out = env.ok(&["merge", "topic"]);
    assert!(out.contains("staged for review"), "{out}");
    assert_eq!(env.read("lib.rs").unwrap(), SEM_MERGED);
    assert_eq!(env.git(&["status", "--porcelain"]), "M  lib.rs\n");
    env.ok(&["commit", "--no-edit"]);
    assert_eq!(env.git(&["log", "-1", "--format=%p"]).split_whitespace().count(), 2);
    env.ok(&["undo"]);

    // Both sides change the same function: always a conflict.
    env.ok(&["config", "veyra.structuralMerge", "true"]);
    env.ok(&["switch", "-c", "other"]);
    env.commit_file("lib.rs", "fn a() -> u32 { 7 }\nfn b() -> u32 { 3 }\n", "a=7");
    env.ok(&["switch", "main"]);
    env.commit_file("lib.rs", "fn a() -> u32 { 8 }\nfn b() -> u32 { 3 }\n", "a=8");
    env.veyra(&["merge", "other"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
    assert!(env.git(&["status", "--porcelain"]).contains("UU lib.rs"));
}

#[test]
fn cherry_pick_uses_structural_merge() {
    require_git!();
    let env = Env::new();
    diverge_on_adjacent_functions(&env);
    let out = env.ok(&["cherry-pick", "topic"]);
    assert!(out.contains("Auto-resolved lib.rs"), "{out}");
    assert_eq!(env.read("lib.rs").unwrap(), SEM_MERGED);
    env.assert_git_clean_and_valid();
}

#[test]
fn semantic_diff_lists_changed_symbols() {
    require_git!();
    let env = Env::new();
    env.commit_file(
        "lib.rs",
        "fn keep() {}\nfn old_name(x: u32) -> u32 { x * 2 }\nfn gone() {}\nfn tweak() -> u32 { 1 }\n",
        "base",
    );
    env.write(
        "lib.rs",
        "fn keep() {}\nfn new_name(x: u32) -> u32 { x * 2 }\nfn tweak(y: u8) -> u32 { 1 }\nfn fresh() {}\n",
    );
    let out = env.ok(&["diff", "--semantic"]);
    assert!(out.contains("function old_name → new_name"), "{out}");
    assert!(out.contains("- function gone"), "{out}");
    assert!(out.contains("+ function fresh"), "{out}");
    assert!(out.contains("function tweak  signature changed"), "{out}");
    assert!(!out.contains("keep"), "{out}");
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["diff", "--functions", "--json"])).unwrap();
    assert_eq!(json[0]["language"], "Rust");
    assert_eq!(json[0]["changes"].as_array().unwrap().len(), 4);
}

#[test]
fn impact_reports_dependents_tests_and_risk_with_evidence() {
    require_git!();
    let env = Env::new();
    env.write("src/util.ts", "export function parseConfig(text: string) {\n  return JSON.parse(text);\n}\n");
    env.write("src/app.ts", "import { parseConfig } from './util';\nexport const cfg = parseConfig('{}');\n");
    env.write("src/other.ts", "export function unrelated() { return 1; }\n");
    env.write("test/util.test.ts", "import { parseConfig } from '../src/util';\ntest('x', () => parseConfig('{}'));\n");
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "base"]);
    env.write(
        "src/util.ts",
        "export function parseConfig(text: string, strict: boolean) {\n  return JSON.parse(text);\n}\n",
    );

    let out = env.ok(&["impact"]);
    assert!(out.contains("function parseConfig  signature changed"), "{out}");
    assert!(out.contains("high   src/app.ts"), "{out}");
    assert!(out.contains("imports src/util.ts"), "{out}");
    assert!(!out.contains("src/other.ts"), "{out}");
    assert!(out.contains("Limitations"), "{out}");

    let json: serde_json::Value = serde_json::from_str(&env.ok(&["impact", "--json"])).unwrap();
    assert_ne!(json["risk"]["level"], "low", "{json}");
    let tests: serde_json::Value = serde_json::from_str(&env.ok(&["impact", "--tests", "--json"])).unwrap();
    assert_eq!(tests[0]["path"], "test/util.test.ts", "{tests}");

    // Committed changes can be analysed too.
    env.ok(&["commit", "-am", "strict mode"]);
    assert!(env.ok(&["impact", "--commit", "HEAD"]).contains("src/app.ts"));
}

#[test]
fn rerere_records_replays_and_shares_resolutions_with_git() {
    require_git!();
    let env = Env::new();
    env.ok(&["rerere", "enable"]);
    env.commit_file("a.txt", "start\nbase\nend\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "start\ntopic\nend\n", "topic");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "start\nmain\nend\n", "main");
    let resolved = "start\nmain and topic\nend\n";

    // First time: a normal conflict, resolved by hand, recorded on commit.
    env.veyra(&["merge", "topic"]).assert().failure();
    assert!(env.ok(&["merge", "resolutions"]).contains("a.txt"));
    env.write("a.txt", resolved);
    env.ok(&["add", "a.txt"]);
    let out = env.ok(&["commit", "--no-edit"]);
    assert!(out.contains("Recorded the resolution of a.txt"), "{out}");
    assert!(env.ok(&["rerere", "list"]).contains("resolved"));

    // Second time: replayed into the file; the conflict stays until the user reviews and adds it.
    env.ok(&["undo"]); // back to the stopped merge…
    env.ok(&["merge", "--abort"]); // …and to before it
    let out = env.veyra(&["merge", "topic"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("using a recorded resolution"), "{stdout}");
    assert_eq!(env.read("a.txt").as_deref(), Some(resolved));
    assert!(env.git(&["status", "--porcelain"]).contains("UU a.txt"));
    env.ok(&["merge", "--abort"]);

    // With auto-staging the merge only needs a commit.
    env.ok(&["rerere", "enable", "--auto-stage"]);
    let out = env.ok(&["merge", "topic"]);
    assert!(out.contains("(staged)"), "{out}");
    assert_eq!(env.git(&["status", "--porcelain"]), "M  a.txt\n");
    env.ok(&["merge", "--abort"]);

    // Git reads Veyra's recording (same rr-cache format and conflict ids).
    let mut git = Command::new("git");
    env.apply(&mut git);
    let out = git.current_dir(&env.repo).args(["merge", "topic"]).output().unwrap();
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(all.contains("previous resolution"), "{all}");
    assert_eq!(env.read("a.txt").as_deref(), Some(resolved));
}

/// Configure a fake local model: a shell script that answers by task and logs every request.
fn fake_ai(env: &Env) -> PathBuf {
    let script = env.home.join("fake-ai.sh");
    let log = env.home.join("ai-requests.log");
    let body = r#"#!/bin/sh
input=$(cat)
printf '%s\n----\n' "$input" >> "LOG"
case "$input" in
  *change_units*) printf '%s
' '{"commits":[{"message":"feat: add a","files":["a.txt"]},{"message":"docs: add b","files":["b.txt"]}]}' ;;
  *conflicted_file*) printf '%s
' '{"resolved":"start\nmain and topic\nend\n","confidence":"CONF","explanation":"Kept both."}' ;;
  *staged_diff*) printf '%s
' '{"subject":"feat: add greeting","body":"Adds a friendly greeting."}' ;;
  *findings*|*senior\ engineer*) printf '%s
' '{"summary":"Looks fine.","findings":[{"severity":"medium","file":"a.txt","line":1,"title":"Typo","detail":"Hello is misspelled."}]}' ;;
  *) printf '%s
' 'This change adds a greeting file.' ;;
esac
"#
    .replace("LOG", &log.to_string_lossy().replace('\\', "/"));
    std::fs::write(&script, body).unwrap();
    let cmd = format!("sh {}", script.to_string_lossy().replace('\\', "/"));
    env.ok(&["ai", "configure", "--provider", "command", "--command", &cmd]);
    log
}

#[test]
fn ai_is_off_by_default_and_never_sends_without_configuration() {
    require_git!();
    let env = Env::new();
    assert!(env.ok(&["ai"]).contains("AI provider: off"));
    env.write("a.txt", "hello\n");
    env.ok(&["add", "a.txt"]);
    env.veyra(&["commit", "--smart", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("AI features are off"));
    assert_eq!(env.git(&["for-each-ref", "refs/heads"]), "", "no commit was made");
}

#[test]
fn smart_commit_proposes_a_message_and_needs_approval() {
    require_git!();
    let env = Env::new();
    let log = fake_ai(&env);
    env.write("a.txt", "hello\n");
    env.ok(&["add", "a.txt"]);

    // Without approval (no terminal, no --yes) nothing is committed.
    env.veyra(&["commit", "--smart"]).assert().failure().stderr(predicate::str::contains("needs approval"));
    assert_eq!(env.git(&["for-each-ref", "refs/heads"]), "", "no commit was made");

    let out = env.ok(&["commit", "--smart", "--yes"]);
    assert!(out.contains("feat: add greeting"), "{out}");
    let msg = env.git(&["log", "-1", "--format=%B"]);
    assert!(msg.starts_with("feat: add greeting\n\nAdds a friendly greeting."), "{msg}");
    assert!(msg.contains("Assisted-by: local model via veyra ai"), "{msg}");
    let sent = std::fs::read_to_string(&log).unwrap();
    assert!(sent.contains("+hello"), "the staged diff is what gets sent: {sent}");
    env.assert_git_clean_and_valid();
}

#[test]
fn secrets_are_never_sent_and_dry_run_sends_nothing() {
    require_git!();
    let env = Env::new();
    let log = fake_ai(&env);
    env.write("config.txt", &format!("token = ghp_{}\n", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"));
    env.ok(&["add", "config.txt"]);
    env.veyra(&["ai", "explain", "--staged"]).assert().failure().stderr(predicate::str::contains("nothing was sent"));
    assert!(!log.exists(), "nothing reached the provider");

    env.write("config.txt", "token = (from the environment)\n");
    env.ok(&["add", "config.txt"]);
    let out = env.ok(&["commit", "--smart", "--dry-run"]);
    assert!(out.contains("Would send to: local command"), "{out}");
    assert!(out.contains("<staged_diff>"), "{out}");
    assert!(!log.exists(), "a dry run sends nothing");
}

#[test]
fn split_commit_validates_the_plan_and_makes_each_commit() {
    require_git!();
    let env = Env::new();
    fake_ai(&env);
    env.commit_file("README.md", "# x\n", "init");
    env.write("a.txt", "a\n");
    env.write("b.txt", "b\n");
    env.ok(&["add", "a.txt", "b.txt"]);
    let out = env.ok(&["commit", "--split", "--yes"]);
    assert!(out.contains("Proposed: 2 commits"), "{out}");
    assert_eq!(env.git(&["log", "--format=%s", "-2"]), "docs: add b\nfeat: add a\n");
    assert_eq!(env.git(&["show", "--name-only", "--format=", "HEAD~1"]).trim(), "a.txt");
    env.assert_git_clean_and_valid();

    // A plan that doesn't cover the staged files is refused, and nothing changes.
    env.write("c.txt", "c\n");
    env.write("d.txt", "d\n");
    env.ok(&["add", "c.txt", "d.txt"]);
    env.veyra(&["commit", "--split", "--yes"]).assert().failure().stderr(predicate::str::contains("not usable"));
    assert_eq!(env.git(&["status", "--porcelain"]), "A  c.txt\nA  d.txt\n");
}

#[test]
fn ai_explain_and_review_print_the_answer() {
    require_git!();
    let env = Env::new();
    fake_ai(&env);
    env.commit_file("a.txt", "helo\n", "init");
    env.write("a.txt", "hello\n");
    assert!(env.ok(&["ai", "explain"]).contains("adds a greeting file"));
    let out = env.ok(&["ai", "review"]);
    assert!(out.contains("Typo") && out.contains("a.txt:1"), "{out}");
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["ai", "review", "--json"])).unwrap();
    assert_eq!(json["findings"][0]["severity"], "medium");
}

#[test]
fn assisted_merge_needs_approval_and_uncertain_proposals_a_human() {
    require_git!();
    let env = Env::new();
    let log = fake_ai(&env);
    env.commit_file("a.txt", "start\nbase\nend\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "start\ntopic\nend\n", "topic");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "start\nmain\nend\n", "main");

    // Low confidence: even --yes doesn't accept it.
    let script = env.home.join("fake-ai.sh");
    let s = std::fs::read_to_string(&script).unwrap();
    std::fs::write(&script, s.replace("CONF", "low")).unwrap();
    env.veyra(&["merge", "topic"]).assert().failure();
    let out = env.veyra(&["ai", "resolve", "--yes"]).output().unwrap();
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(all.contains("needs interactive approval"), "{all}");
    assert!(env.read("a.txt").unwrap().contains("<<<<<<<"));
    env.ok(&["merge", "--abort"]);

    // High confidence with --yes: resolved, staged, and undoable.
    std::fs::write(&script, s.replace("CONF", "high")).unwrap();
    let out = env.veyra(&["merge", "topic", "--assist", "--yes"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Resolved and staged a.txt"), "{stdout}");
    assert_eq!(env.read("a.txt").as_deref(), Some("start\nmain and topic\nend\n"));
    assert_eq!(env.git(&["status", "--porcelain"]), "M  a.txt\n");
    assert!(std::fs::read_to_string(&log).unwrap().contains("<ours_version>"));
    env.ok(&["undo"]);
    assert!(env.read("a.txt").unwrap().contains("<<<<<<<"), "undo brings the conflict back");
}

#[test]
fn analyze_flags_risky_migrations_and_infrastructure() {
    require_git!();
    let env = Env::new();
    env.commit_file("infra/main.tf", "resource \"aws_db_instance\" \"main\" {}\n", "infra");
    env.write(
        "db/migrations/002_cleanup.sql",
        "ALTER TABLE users DROP COLUMN email;\nCREATE INDEX idx ON orders (created_at);\n",
    );
    env.write("infra/main.tf", "resource \"aws_security_group\" \"web\" {\n  cidr_blocks = [\"0.0.0.0/0\"]\n}\n");
    env.write("src/app.py", "print('no risk here')\n");
    env.ok(&["add", "."]);

    let out = env.ok(&["analyze", "--staged"]);
    assert!(out.contains("db/migrations/002_cleanup.sql:1") && out.contains("[drop-column]"), "{out}");
    assert!(out.contains("[index-without-concurrently]"), "{out}");
    assert!(out.contains("[tf-resource-removed]") && out.contains("aws_db_instance.main"), "{out}");
    assert!(out.contains("[tf-open-ingress]"), "{out}");
    assert!(!out.contains("app.py"), "{out}");

    let only: serde_json::Value =
        serde_json::from_str(&env.ok(&["analyze", "--staged", "--migration", "--json"])).unwrap();
    assert!(only.as_array().unwrap().iter().all(|f| f["area"] == "migration"), "{only}");

    // CI gate, repository rules and disabling built-ins.
    env.veyra(&["analyze", "--staged", "--fail-on", "high"]).assert().failure();
    env.write(
        ".veyra/analyzers.toml",
        "disable = [\"index-without-concurrently\"]\n\n[[rule]]\nid = \"no-print\"\npaths = [\"src/**\"]\npattern = \"print\\\\(\"\nseverity = \"low\"\nmessage = \"use the logger\"\n",
    );
    let out = env.ok(&["analyze", "--staged"]);
    assert!(!out.contains("index-without-concurrently"), "{out}");
    assert!(out.contains("src/app.py:1") && out.contains("[no-print]"), "{out}");
}

#[test]
fn intent_suggest_keeps_only_guards_that_hold() {
    require_git!();
    let env = Env::new();
    env.commit_file("src/pay.ts", "export function charge() { return idempotencyKey(); }\n", "pay");
    let script = env.home.join("intent-ai.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{\"title\":\"Charges are idempotent\",\"kind\":\"decision\",\"objective\":\"Never double-charge\",\"constraints\":[\"Keep the idempotency key\"],\"guards\":[{\"paths\":[\"src/pay.ts\"],\"must_contain\":\"idempotencyKey\",\"must_not_contain\":null,\"message\":\"keep idempotency\"},{\"paths\":[\"src/pay.ts\"],\"must_contain\":\"retryTwice\",\"must_not_contain\":null,\"message\":\"bogus\"}]}'\n",
    )
    .unwrap();
    let cmd = format!("sh {}", script.to_string_lossy().replace('\\', "/"));
    env.ok(&["ai", "configure", "--command", &cmd]);
    let out = env.veyra(&["intent", "suggest", "src", "--yes"]).output().unwrap();
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{all}");
    assert!(all.contains("Intent recorded") && all.contains("dropped a proposed guard"), "{all}");
    let list = env.ok(&["intent", "list"]);
    assert!(list.contains("Charges are idempotent"), "{list}");
    assert!(env.ok(&["intent", "verify"]).contains("All guards of 1 intent hold"));
}

#[test]
fn concurrent_veyra_commands_serialize_through_the_journal_lock() {
    require_git!();
    let env = std::sync::Arc::new(Env::new());
    env.commit_file("a.txt", "a\n", "base");
    let threads: Vec<_> = (0..6)
        .map(|i| {
            let env = env.clone();
            std::thread::spawn(move || {
                let branch = format!("b{i}");
                let tag = format!("t{i}");
                let outs = [
                    env.veyra(&["branch", "create", &branch]).output().unwrap(),
                    env.veyra(&["tag", &tag]).output().unwrap(),
                    env.veyra(&["checkpoint", "-m", &format!("cp {i}")]).output().unwrap(),
                ];
                let err: String = outs.iter().map(|o| String::from_utf8_lossy(&o.stderr).to_string()).collect();
                (outs[0].status.success(), outs[1].status.success(), outs[2].status.success(), err)
            })
        })
        .collect();
    for t in threads {
        let (a, b, c, err) = t.join().unwrap();
        assert!(a && b && c, "every command succeeds (they queue on the lock): {err}");
    }
    let branches = env.git(&["branch", "--format=%(refname:short)"]);
    let tags = env.git(&["tag"]);
    for i in 0..6 {
        assert!(branches.contains(&format!("b{i}")), "{branches}");
        assert!(tags.contains(&format!("t{i}")), "{tags}");
    }
    // The journal stayed well-formed: every operation is recorded exactly once.
    let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let kinds: Vec<&str> = log.as_array().unwrap().iter().filter_map(|o| o["kind"].as_str()).collect();
    assert_eq!(kinds.iter().filter(|k| **k == "branch").count(), 6, "{kinds:?}");
    assert_eq!(kinds.iter().filter(|k| **k == "tag").count(), 6, "{kinds:?}");
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

#[test]
fn veyra_and_git_running_at_the_same_time_stay_consistent() {
    require_git!();
    let env = std::sync::Arc::new(Env::new());
    env.commit_file("a.txt", "0\n", "base");
    let git_env = env.clone();
    let git = std::thread::spawn(move || {
        for i in 1..=8 {
            git_env.write("g.txt", &format!("{i}\n"));
            git_env.git(&["add", "g.txt"]);
            git_env.git(&["commit", "-q", "-m", &format!("git {i}")]);
        }
    });
    let mut failures = Vec::new();
    for _ in 0..8 {
        for args in [&["status"][..], &["log", "--oneline", "-n", "3"][..], &["checkpoint"][..]] {
            let out = env.veyra(args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr).to_string();
            // A command may lose a race with Git's own index.lock; it must say so, not corrupt anything.
            if !out.status.success() && !err.contains("lock") {
                failures.push(format!("veyra {args:?}: {err}"));
            }
        }
    }
    git.join().unwrap();
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(env.git(&["rev-list", "--count", "HEAD"]).trim(), "9");
    env.git(&["fsck", "--strict", "--no-dangling"]);
    // Veyra notices what Git did and can still undo it.
    env.ok(&["status"]);
    // Undo reverts the most recent outside change (what Git did since Veyra last looked)…
    let undo = env.ok(&["undo"]);
    assert!(undo.contains("Undid"), "{undo}");
    let after_undo: u32 = env.git(&["rev-list", "--count", "HEAD"]).trim().parse().unwrap();
    assert!(after_undo < 9, "{after_undo}");
    env.git(&["fsck", "--strict", "--no-dangling"]);
    // …and redo brings it back.
    env.ok(&["redo"]);
    assert_eq!(env.git(&["rev-list", "--count", "HEAD"]).trim(), "9");
}

#[test]
fn status_reads_files_another_program_is_rewriting_without_failing() {
    require_git!();
    // An editor or build tool saving a tracked file truncates it and writes it again. Status
    // `stat`s the file and then hashes that many bytes; a rewrite in between used to fail the
    // whole command with "failed to fill whole buffer" (seen on Windows CI).
    let env = std::sync::Arc::new(Env::new());
    let (a, b) = ("a".repeat(4096), "b".repeat(4096));
    env.commit_file("busy.txt", &a, "base");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (env, stop) = (env.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                i += 1;
                env.write("busy.txt", if i.is_multiple_of(2) { &a } else { &b });
                // Hundreds of saves a second: far busier than any editor, but not a spin that
                // could outrun every retry on a loaded CI runner.
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })
    };
    let mut failures = Vec::new();
    for _ in 0..20 {
        for args in [&["status"][..], &["diff", "--stat"][..]] {
            let out = env.veyra(args).output().unwrap();
            if !out.status.success() {
                failures.push(format!("veyra {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
    assert!(failures.is_empty(), "{failures:#?}");
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

/// Three commits on main, an annotated tag on the first and a lightweight one on the second.
fn tagged_history(env: &Env) {
    env.commit_file("a.txt", "one\ntwo\nthree\n", "feat: first");
    env.git(&["tag", "-a", "v1.0.0", "-m", "release 1"]);
    env.commit_file("b.txt", "b\n", "fix(core): second");
    env.git(&["tag", "light"]);
    env.commit_file("a.txt", "one\nTWO\nthree\n", "docs: third");
}

#[test]
fn describe_shortlog_and_grep_agree_with_git() {
    require_git!();
    let env = Env::new();
    tagged_history(&env);
    assert_eq!(env.ok(&["describe"]), env.git(&["describe"]));
    assert_eq!(env.ok(&["describe", "--tags"]), env.git(&["describe", "--tags"]));
    assert_eq!(env.ok(&["describe", "HEAD~2"]), env.git(&["describe", "HEAD~2"]));
    assert_eq!(env.ok(&["describe", "--long", "HEAD~2"]), env.git(&["describe", "--long", "HEAD~2"]));
    assert_eq!(env.ok(&["shortlog", "-s"]).trim(), env.git(&["shortlog", "-s", "HEAD"]).trim());

    assert_eq!(env.ok(&["grep", "-n", "TWO"]), "a.txt:2:TWO\n");
    assert_eq!(env.ok(&["grep", "-i", "-l", "two"]), env.git(&["grep", "-i", "-l", "two"]));
    assert_eq!(env.ok(&["grep", "-c", "o"]), env.git(&["grep", "-c", "o"]));
    assert_eq!(env.ok(&["grep", "two", "v1.0.0"]).trim(), "v1.0.0:a.txt:two");
    env.veyra(&["grep", "nothing-matches-this"]).assert().failure();
}

#[test]
fn bisect_run_finds_the_first_bad_commit() {
    require_git!();
    let env = Env::new();
    for i in 0..10 {
        let content = if i >= 6 { format!("broken {i}\n") } else { format!("fine {i}\n") };
        env.commit_file("state.txt", &content, &format!("c{i}"));
    }
    env.ok(&["bisect", "start", "HEAD", "HEAD~9"]);
    let out = env.ok(&["bisect", "run", "grep", "-q", "fine", "state.txt"]);
    assert!(out.contains("is the first bad commit") && out.contains("c6"), "{out}");
    env.ok(&["bisect", "reset"]);
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "main");
    env.assert_git_clean_and_valid();
}

#[test]
fn format_patch_and_am_interoperate_with_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "one\ntwo\nthree\n", "base");
    env.commit_file("a.txt", "one\nTWO\nthree\n", "change two\n\nWith a body.");
    env.commit_file("new.txt", "hello", "add new file");
    env.ok(&["format-patch", "HEAD~2", "-o", "out"]);
    // In patch order (0001-…, 0002-…): directory listing order is arbitrary on Linux.
    let mut files: Vec<_> = std::fs::read_dir(env.repo.join("out")).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    assert_eq!(files.len(), 2, "{files:?}");

    // Git applies Veyra's patches…
    let other = env.home.join("other");
    git_in(&env, &env.home, &["clone", "-q", env.repo.to_str().unwrap(), other.to_str().unwrap()]);
    git_in(&env, &other, &["reset", "-q", "--hard", "HEAD~2"]);
    let mut am = vec!["am", "-q"];
    let paths: Vec<String> = files.iter().map(|f| f.to_string_lossy().into_owned()).collect();
    am.extend(paths.iter().map(String::as_str));
    git_in(&env, &other, &am);
    assert_eq!(git_in(&env, &other, &["log", "--format=%s|%b", "-1", "HEAD~1"]).trim(), "change two|With a body.");
    assert_eq!(std::fs::read_to_string(other.join("new.txt")).unwrap(), "hello");

    // …and Veyra applies Git's.
    let git_patches = git_in(&env, &other, &["format-patch", "--stdout", "HEAD~2"]);
    std::fs::write(env.home.join("git.mbox"), git_patches).unwrap();
    env.ok(&["reset", "--hard", "HEAD~2", "--yes"]);
    std::fs::remove_dir_all(env.repo.join("out")).unwrap();
    let out = env.ok(&["am", env.home.join("git.mbox").to_str().unwrap()]);
    assert!(out.contains("Applied") && out.contains("add new file"), "{out}");
    assert_eq!(env.git(&["log", "--format=%an|%s", "-2"]), "Test User|add new file\nTest User|change two\n");
    assert_eq!(env.read("new.txt").as_deref(), Some("hello"));
    env.assert_git_clean_and_valid();
}

#[test]
fn apply_takes_git_diffs_and_can_reverse_them() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "one\ntwo\nthree\n", "base");
    env.write("a.txt", "zero\none\nTWO\nthree\n");
    env.write("b.txt", "new\n");
    env.git(&["add", "-N", "b.txt"]);
    let diff = env.git(&["diff"]);
    std::fs::write(env.home.join("p.diff"), &diff).unwrap();
    env.git(&["checkout", "--", "a.txt"]);
    env.git(&["rm", "-q", "--cached", "b.txt"]);
    std::fs::remove_file(env.repo.join("b.txt")).unwrap();

    let p = env.home.join("p.diff");
    env.ok(&["apply", "--check", p.to_str().unwrap()]);
    env.ok(&["apply", "--index", p.to_str().unwrap()]);
    assert_eq!(env.read("a.txt").as_deref(), Some("zero\none\nTWO\nthree\n"));
    assert_eq!(env.git(&["status", "--porcelain"]), "M  a.txt\nA  b.txt\n");
    env.ok(&["apply", "--index", "-R", p.to_str().unwrap()]);
    assert_eq!(env.git(&["status", "--porcelain"]), "");
    // A patch whose context doesn't match is refused, with nothing written.
    env.commit_file("a.txt", "something else\n", "diverge");
    env.veyra(&["apply", p.to_str().unwrap()]).assert().failure();
    assert_eq!(env.read("a.txt").as_deref(), Some("something else\n"));
}

#[test]
fn archives_list_the_same_files_as_git_archive() {
    require_git!();
    let env = Env::new();
    env.commit_file("src/main.rs", "fn main() {}\n", "a");
    env.commit_file("README.md", "# x\n", "b");
    let tar = env.home.join("v.tar");
    env.ok(&["archive", "-o", tar.to_str().unwrap(), "--prefix", "proj"]);
    let mut cmd = Command::new("tar");
    let listing = cmd.arg("-tf").arg(env.home.join("v.tar")).output().expect("tar is installed");
    let mut ours: Vec<String> = String::from_utf8_lossy(&listing.stdout).lines().map(str::to_owned).collect();
    ours.sort();
    assert_eq!(ours, vec!["proj/README.md", "proj/src/main.rs"]);
    // Git reads the commit id from the pax header, like with `git archive`.
    let mut get = Command::new("git");
    env.apply(&mut get);
    let out =
        get.arg("get-tar-commit-id").stdin(std::fs::File::open(env.home.join("v.tar")).unwrap()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), env.git(&["rev-parse", "HEAD"]).trim());

    env.ok(&["archive", "-o", env.home.join("v.tgz").to_str().unwrap()]);
    let listing = Command::new("tar").arg("-tzf").arg(env.home.join("v.tgz")).output().unwrap();
    assert!(listing.status.success(), "{}", String::from_utf8_lossy(&listing.stderr));
    assert!(String::from_utf8_lossy(&listing.stdout).contains("src/main.rs"));
    env.ok(&["archive", "--format", "zip", "-o", env.home.join("v.zip").to_str().unwrap()]);
    assert!(std::fs::read(env.home.join("v.zip")).unwrap().starts_with(b"PK\x03\x04"));
}

#[test]
fn bundles_round_trip_through_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "1\n", "one");
    env.ok(&["tag", "-a", "v1", "-m", "v1"]);
    env.commit_file("a.txt", "2\n", "two");
    let full = env.home.join("full.bundle");
    env.ok(&["bundle", "create", full.to_str().unwrap()]);
    git_in(&env, &env.repo, &["bundle", "verify", full.to_str().unwrap()]);
    let clone = env.home.join("from-bundle");
    git_in(&env, &env.home, &["clone", "-q", full.to_str().unwrap(), clone.to_str().unwrap()]);
    assert_eq!(git_in(&env, &clone, &["log", "--format=%s"]), "two\none\n");

    // Incremental bundle with a prerequisite, unbundled by Veyra into the clone's history.
    env.commit_file("a.txt", "3\n", "three");
    let inc = env.home.join("inc.bundle");
    let out = env.ok(&["bundle", "create", inc.to_str().unwrap(), "v1..main"]);
    assert!(out.contains("prerequisite"), "{out}");
    let heads = env.ok(&["bundle", "list-heads", inc.to_str().unwrap()]);
    assert!(heads.contains("refs/heads/main"), "{heads}");
    let mut cmd = env.veyra(&["bundle", "unbundle", inc.to_str().unwrap()]);
    let out = cmd.current_dir(&clone).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let head = env.git(&["rev-parse", "HEAD"]);
    assert_eq!(git_in(&env, &clone, &["cat-file", "-t", head.trim()]).trim(), "commit");
    git_in(&env, &clone, &["fsck", "--no-dangling"]);
}

#[test]
fn notes_ls_remote_and_plumbing_match_git() {
    require_git!();
    let env = Env::new();
    let bare = bare_origin(&env);
    tagged_history(&env);
    env.ok(&["push", "-u", "origin", "main", "--tags"]);

    env.ok(&["notes", "add", "-m", "reviewed by A"]);
    assert_eq!(env.git(&["notes", "show"]), "reviewed by A\n");
    env.ok(&["notes", "append", "-m", "and B"]);
    assert_eq!(env.git(&["notes", "show"]), "reviewed by A\n\nand B\n");
    env.ok(&["notes", "remove"]);
    assert!(env.veyra(&["notes", "show"]).output().unwrap().stdout.is_empty());

    let ours = env.ok(&["remote", "refs", "origin"]);
    let theirs = git_in(&env, &env.repo, &["ls-remote", bare.to_str().unwrap()]);
    let sorted = |s: &str| {
        let mut v: Vec<String> = s.lines().map(str::to_owned).collect();
        v.sort();
        v
    };
    assert_eq!(sorted(&ours), sorted(&theirs));

    assert_eq!(env.ok(&["write-tree"]), env.git(&["write-tree"]));
    assert_eq!(env.ok(&["merge-base", "HEAD", "HEAD~2"]), env.git(&["merge-base", "HEAD", "HEAD~2"]));
    env.ok(&["merge-base", "--is-ancestor", "HEAD~2", "HEAD"]);
    env.veyra(&["merge-base", "--is-ancestor", "HEAD", "HEAD~2"]).assert().failure();
    let fmt = "%(refname:short) %(objecttype) %(subject)";
    assert_eq!(
        env.ok(&["for-each-ref", "--format", fmt, "refs/tags/"]),
        env.git(&["for-each-ref", "--format", fmt, "refs/tags/"])
    );
    let tree = env.git(&["rev-parse", "HEAD^{tree}"]);
    let made = env.ok(&["commit-tree", tree.trim(), "-p", "HEAD", "-m", "plumbing"]);
    assert_eq!(env.git(&["cat-file", "-t", made.trim()]).trim(), "commit");
    env.ok(&["update-ref", "refs/heads/plumbed", made.trim()]);
    assert_eq!(env.git(&["log", "-1", "--format=%s", "plumbed"]).trim(), "plumbing");
    env.ok(&["undo"]);
    assert!(env.git(&["branch", "--list", "plumbed"]).is_empty(), "update-ref is undoable");
    env.assert_git_clean_and_valid();
}

#[test]
fn release_notes_prepare_and_verify() {
    require_git!();
    let env = Env::new();
    tagged_history(&env);
    env.commit_file("c.txt", "c\n", "feat!: new api");
    let notes = env.ok(&["release", "notes"]);
    assert!(notes.contains("### ⚠ Breaking changes") && notes.contains("new api"), "{notes}");
    assert!(notes.contains("### Bug fixes") && notes.contains("**core:** second"), "{notes}");
    assert!(!notes.contains("first"), "only changes since v1.0.0: {notes}");

    env.write("dirty.txt", "x");
    env.ok(&["add", "dirty.txt"]);
    let out = env.veyra(&["release", "prepare", "v2.0.0"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("FAIL  clean working tree"));
    env.ok(&["commit", "-m", "chore: dirty"]);
    let out = env.ok(&["release", "prepare", "v2.0.0"]);
    assert!(out.contains("Tagged v2.0.0"), "{out}");
    assert!(env.git(&["tag", "-n20", "v2.0.0"]).contains("new api"));
    let v = env.ok(&["release", "verify", "v2.0.0"]);
    assert!(v.contains("not signed") && v.contains("Commits in this release: 4"), "{v}");
}

/// One raw HTTP request; returns (status code, body).
fn http(port: u16, request: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = out.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default();
    (status, body)
}

struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn serve_is_local_token_protected_read_only_and_serves_the_data() {
    require_git!();
    use std::io::BufRead;
    let env = Env::new();
    env.commit_file("a.txt", "one\n", "feat: first");
    env.commit_file("a.txt", "two\n", "fix: second\n\nAssisted-by: test-model");
    let port = 17000 + (std::process::id() % 2000) as u16;
    let mut cmd = env.veyra(&["serve", "--no-open", "--port", &port.to_string()]);
    let mut child = KillOnDrop(cmd.stdout(std::process::Stdio::piped()).spawn().unwrap());
    let mut line = String::new();
    std::io::BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let url = line.split_whitespace().last().unwrap().to_owned();
    let port: u16 = url.split(':').nth(2).unwrap().split('/').next().unwrap().parse().unwrap();
    let token = url.split("token=").nth(1).unwrap().trim().to_owned();
    let get = |path: &str, host: &str, tok: Option<&str>| {
        let auth = tok.map(|t| format!("X-Veyra-Token: {t}\r\n")).unwrap_or_default();
        http(port, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{auth}Connection: close\r\n\r\n"))
    };
    let host = format!("127.0.0.1:{port}");

    // The page itself loads without a token; data never does.
    assert_eq!(get("/", &host, None).0, 200);
    assert_eq!(get("/api/summary", &host, None).0, 403);
    assert_eq!(get("/api/summary", &host, Some("wrong")).0, 403);
    // DNS rebinding: a foreign Host is refused even with the token.
    assert_eq!(get("/api/summary", &format!("evil.example:{port}"), Some(&token)).0, 421);
    // Read-only.
    let (status, _) = http(
        port,
        &format!("POST /api/summary HTTP/1.1\r\nHost: {host}\r\nX-Veyra-Token: {token}\r\nContent-Length: 0\r\n\r\n"),
    );
    assert_eq!(status, 405);

    let (status, body) = get("/api/summary", &host, Some(&token));
    assert_eq!(status, 200, "{body}");
    let summary: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(summary["branch"], "main");
    assert_eq!(summary["undo"]["kind"], "commit");

    let log: serde_json::Value = serde_json::from_str(&get("/api/log", &host, Some(&token)).1).unwrap();
    assert_eq!(log["commits"][0]["summary"], "fix: second");
    assert_eq!(log["commits"][0]["assisted"][0], "test-model");
    let id = log["commits"][0]["id"].as_str().unwrap().to_owned();
    let commit: serde_json::Value =
        serde_json::from_str(&get(&format!("/api/commit/{id}"), &host, Some(&token)).1).unwrap();
    assert_eq!(commit["signature"]["status"], "unsigned");
    assert_eq!(commit["files"][0]["path"], "a.txt");
    let diff = get(&format!("/api/diff/{id}?path=a.txt"), &host, Some(&token)).1;
    assert!(diff.contains("-one") && diff.contains("+two"), "{diff}");
    let journal: serde_json::Value = serde_json::from_str(&get("/api/journal", &host, Some(&token)).1).unwrap();
    assert!(journal["operations"].as_array().unwrap().iter().any(|o| o["kind"] == "commit"));
    for endpoint in ["checkpoints", "intents", "branches", "impact?scope=uncommitted"] {
        let (status, body) = get(&format!("/api/{endpoint}"), &host, Some(&token));
        assert_eq!(status, 200, "{endpoint}: {body}");
    }
    // Nothing the viewer did changed the repository.
    env.assert_git_clean_and_valid();
}

/// Git with a non-interactive editor (for `git rebase --continue`, `git commit --no-edit`, …).
fn git_quiet(env: &Env, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    cmd.env("GIT_EDITOR", "true").env("GIT_SEQUENCE_EDITOR", "true").current_dir(&env.repo).args(args).output().unwrap()
}

/// topic: two commits on top of base, the first conflicting with main's change to a.txt.
fn diverged_topic(env: &Env) -> String {
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "topic\n", "topic change");
    env.commit_file("b.txt", "b\n", "add b");
    let topic = env.git(&["rev-parse", "HEAD"]).trim().to_owned();
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "main\n", "main change");
    env.ok(&["switch", "topic"]);
    topic
}

#[test]
fn a_rebase_started_by_veyra_is_continued_or_aborted_by_git() {
    require_git!();
    let env = Env::new();
    let topic = diverged_topic(&env);

    env.veyra(&["rebase", "main"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
    assert!(env.repo.join(".git/rebase-merge/head-name").exists(), "Git's own state directory");
    assert!(env.git(&["status"]).contains("rebas"), "git status knows a rebase is in progress");

    // Git aborts it…
    let out = git_quiet(&env, &["rebase", "--abort"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(env.git(&["rev-parse", "HEAD"]).trim(), topic);
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "topic");

    // …or continues it after the conflict is resolved.
    env.veyra(&["rebase", "main"]).assert().failure();
    env.write("a.txt", "main and topic\n");
    env.git(&["add", "a.txt"]);
    let out = git_quiet(&env, &["rebase", "--continue"]);
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(env.git(&["log", "--format=%s", "-3"]), "add b\ntopic change\nmain change\n");
    assert_eq!(env.git(&["log", "-1", "--format=%an", "HEAD~1"]).trim(), "Test User");
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "topic");
    assert!(!env.repo.join(".git/rebase-merge").exists());
    env.assert_git_clean_and_valid();
    assert!(!env.ok(&["status"]).contains("rebasing"));
}

#[test]
fn a_rebase_started_by_git_is_continued_or_aborted_by_veyra() {
    require_git!();
    let env = Env::new();
    let topic = diverged_topic(&env);

    let out = git_quiet(&env, &["rebase", "main"]);
    assert!(!out.status.success(), "expected a conflict");
    assert!(env.ok(&["status"]).contains("rebasing onto"), "veyra status sees Git's rebase");

    env.ok(&["rebase", "--abort"]);
    assert_eq!(env.git(&["rev-parse", "HEAD"]).trim(), topic);
    assert!(!env.repo.join(".git/rebase-merge").exists());

    assert!(!git_quiet(&env, &["rebase", "main"]).status.success());
    env.write("a.txt", "main and topic\n");
    env.ok(&["add", "a.txt"]);
    let out = env.ok(&["rebase", "--continue"]);
    assert!(out.contains("Successfully rebased"), "{out}");
    assert_eq!(
        env.git(&["log", "--format=%s|%an", "-3"]),
        "add b|Test User\ntopic change|Test User\nmain change|Test User\n"
    );
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "topic");
    env.assert_git_clean_and_valid();

    // An interactive Git rebase stopped at `edit` continues in Veyra too.
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    let out = cmd
        .env("GIT_SEQUENCE_EDITOR", awk_editor(&env, "first-edit", r#"NR == 1 { sub(/^pick/, "edit") } { print }"#))
        .current_dir(&env.repo)
        .args(["rebase", "-i", "HEAD~2"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    env.write("c.txt", "c\n");
    env.ok(&["add", "c.txt"]);
    env.ok(&["rebase", "--continue"]);
    assert_eq!(
        env.git(&["show", "--name-only", "--format=%s", "HEAD~1"])
            .lines()
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>(),
        vec!["topic change", "a.txt", "c.txt"]
    );
    env.assert_git_clean_and_valid();
}

#[test]
fn bisect_sessions_are_shared_with_git() {
    require_git!();
    let env = Env::new();
    for i in 0..10 {
        let content = if i >= 6 { format!("broken {i}\n") } else { format!("fine {i}\n") };
        env.commit_file("state.txt", &content, &format!("c{i}"));
    }
    let first_bad = env.git(&["rev-parse", "HEAD~3"]).trim().to_owned();
    // Veyra starts; Git sees the session and finishes it.
    env.ok(&["bisect", "start", "HEAD", "HEAD~9"]);
    assert!(env.git(&["bisect", "log"]).contains("git bisect bad"));
    for _ in 0..6 {
        let content = env.read("state.txt").unwrap();
        let verdict = if content.starts_with("fine") { "good" } else { "bad" };
        let out = git_quiet(&env, &["bisect", verdict]);
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if text.contains("is the first bad commit") {
            assert!(text.contains(&first_bad), "{text}");
            break;
        }
    }
    git_quiet(&env, &["bisect", "reset"]);
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "main");

    // Git starts; Veyra finishes and resets.
    assert!(git_quiet(&env, &["bisect", "start", "HEAD", "HEAD~9"]).status.success());
    let out = env.ok(&["bisect", "run", "grep", "-q", "fine", "state.txt"]);
    assert!(out.contains("is the first bad commit") && out.contains(&first_bad), "{out}");
    env.ok(&["bisect", "reset"]);
    assert_eq!(env.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "main");
    assert!(env.git(&["for-each-ref", "refs/bisect"]).is_empty());
    assert!(!env.repo.join(".git/BISECT_START").exists());
}

/// main and topic both change a.txt; topic also adds b.txt in a second commit.
fn pick_fixture(env: &Env) {
    env.commit_file("a.txt", "base\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "t1\n", "t1");
    env.commit_file("b.txt", "t2\n", "t2");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "m\n", "m");
}

#[test]
fn multi_commit_cherry_picks_are_shared_with_git() {
    require_git!();
    let env = Env::new();
    pick_fixture(&env);
    let main = env.git(&["rev-parse", "HEAD"]).trim().to_owned();

    // Veyra stops on the first commit; the second is remembered in Git's sequencer.
    let out = env.veyra(&["cherry-pick", "topic~1", "topic"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 commit still to apply"));
    assert!(env.repo.join(".git/sequencer/todo").exists());
    env.write("a.txt", "resolved\n");
    env.git(&["add", "a.txt"]);
    let out = git_quiet(&env, &["cherry-pick", "--continue"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(env.git(&["log", "--format=%s", "-3"]), "t2\nt1\nm\n", "git applied the rest");

    // Git stops; Veyra continues with the rest.
    git_quiet(&env, &["reset", "--hard", &main]);
    assert!(!git_quiet(&env, &["cherry-pick", "topic~1", "topic"]).status.success());
    env.write("a.txt", "resolved\n");
    env.ok(&["add", "a.txt"]);
    env.ok(&["cherry-pick", "--continue"]);
    assert_eq!(env.git(&["log", "--format=%s", "-3"]), "t2\nt1\nm\n");
    assert!(!env.repo.join(".git/sequencer").exists());
    env.assert_git_clean_and_valid();

    // --skip drops the stopped commit and applies the rest; --abort rewinds the whole sequence.
    git_quiet(&env, &["reset", "--hard", &main]);
    env.veyra(&["cherry-pick", "topic~1", "topic"]).assert().failure();
    env.ok(&["cherry-pick", "--skip"]);
    assert_eq!(env.git(&["log", "--format=%s", "-2"]), "t2\nm\n");
    git_quiet(&env, &["reset", "--hard", &main]);
    assert!(!git_quiet(&env, &["cherry-pick", "topic~1", "topic"]).status.success());
    env.ok(&["cherry-pick", "--abort"]);
    assert_eq!(env.git(&["rev-parse", "HEAD"]).trim(), main);
    env.assert_git_clean_and_valid();
}

/// A source repository with history in two directories, served over file:// with filters allowed.
fn filterable_source(env: &Env) -> (PathBuf, String) {
    let src = env.home.join("src");
    std::fs::create_dir_all(&src).unwrap();
    git_in(env, &src, &["init", "-q", "-b", "main"]);
    git_in(env, &src, &["config", "uploadpack.allowFilter", "true"]);
    git_in(env, &src, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    for i in 1..=4 {
        std::fs::create_dir_all(src.join("app")).unwrap();
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("app/main.txt"), format!("app {i}\n")).unwrap();
        std::fs::write(src.join("docs/guide.txt"), format!("docs {i}\n")).unwrap();
        git_in(env, &src, &["add", "."]);
        git_in(env, &src, &["commit", "-q", "-m", &format!("c{i}")]);
    }
    let url = format!("file://{}", src.to_string_lossy().replace('\\', "/"));
    (src, url)
}

/// Is `rev` present locally, without letting Git fetch it on demand?
fn has_object_locally(env: &Env, dir: &std::path::Path, rev: &str) -> bool {
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    cmd.env("GIT_NO_LAZY_FETCH", "1").current_dir(dir).args(["cat-file", "-e", rev]).output().unwrap().status.success()
}

#[test]
fn shallow_clones_and_unshallow() {
    require_git!();
    let env = Env::new();
    let (_src, url) = filterable_source(&env);
    let dest = env.home.join("shallow");
    let out = env.ok(&["clone", "--depth", "2", &url, dest.to_str().unwrap()]);
    assert!(out.contains("Shallow clone"), "{out}");
    assert_eq!(git_in(&env, &dest, &["rev-list", "--count", "HEAD"]).trim(), "2");
    assert!(dest.join(".git/shallow").exists());
    let mut log = env.veyra(&["log", "--oneline"]);
    let log = String::from_utf8_lossy(&log.current_dir(&dest).output().unwrap().stdout).to_string();
    assert_eq!(log.lines().count(), 2, "{log}");
    // The parent of the oldest commit is missing, so that is like a root commit.
    let dir = dest.to_str().unwrap();
    for args in [&["--", "app"][..], &["HEAD~1..", "--", "app"], &["HEAD^!"], &["HEAD~1^@"]] {
        assert_logs_like_git_in(&env, dir, args);
    }
    let stat =
        env.veyra(&["--json", "log", "--stat"]).current_dir(&dest).assert().success().get_output().stdout.clone();
    let stat: serde_json::Value = serde_json::from_slice(&stat).unwrap();
    assert_eq!((&stat[1]["stat"]["files_changed"], &stat[1]["parents"]), (&2.into(), &serde_json::json!([])), "{stat}");
    git_in(&env, &dest, &["fsck", "--no-dangling"]);

    let mut unshallow = env.veyra(&["fetch", "--unshallow"]);
    assert!(unshallow.current_dir(&dest).output().unwrap().status.success());
    assert_eq!(git_in(&env, &dest, &["rev-list", "--count", "HEAD"]).trim(), "4");
}

#[test]
fn partial_clones_fetch_missing_objects_on_demand() {
    require_git!();
    let env = Env::new();
    let (src, url) = filterable_source(&env);
    let dest = env.home.join("partial");
    let out = env.ok(&["clone", "--filter=blob:none", &url, dest.to_str().unwrap()]);
    assert!(out.contains("Partial clone"), "{out}");
    assert_eq!(git_in(&env, &dest, &["config", "remote.origin.promisor"]).trim(), "true");
    assert_eq!(std::fs::read_to_string(dest.join("app/main.txt")).unwrap(), "app 4\n");
    assert!(has_object_locally(&env, &dest, "HEAD:app/main.txt"));
    assert!(!has_object_locally(&env, &dest, "HEAD~1:app/main.txt"), "older blobs were left out");

    // Veyra fetches what it needs: a diff against the previous commit.
    let veyra = |args: &[&str]| {
        let out = env.veyra(args).current_dir(&dest).output().unwrap();
        assert!(out.status.success(), "veyra {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let diff = veyra(&["diff", "HEAD~1", "HEAD"]);
    assert!(diff.contains("-app 3") && diff.contains("+app 4"), "{diff}");
    assert!(has_object_locally(&env, &dest, "HEAD~1:app/main.txt"));

    // Fetching new history keeps the clone partial; backfill downloads what HEAD needs.
    std::fs::write(src.join("docs/guide.txt"), "docs 5\n").unwrap();
    git_in(&env, &src, &["commit", "-q", "-am", "c5"]);
    veyra(&["fetch"]);
    assert!(!has_object_locally(&env, &dest, "origin/main:docs/guide.txt"), "the filter still applies");
    veyra(&["pull"]);
    assert_eq!(std::fs::read_to_string(dest.join("docs/guide.txt")).unwrap(), "docs 5\n");
    git_in(&env, &dest, &["fsck", "--no-dangling"]);
    assert_eq!(git_in(&env, &dest, &["status", "--porcelain"]), "");

    // Which commits change a path: that needs the trees, which this filter leaves out.
    let dest = env.home.join("treeless");
    env.ok(&["clone", "--filter=tree:0", &url, dest.to_str().unwrap()]);
    assert!(!has_object_locally(&env, &dest, "HEAD~2^{tree}"));
    assert_eq!(logged_in(&env, dest.to_str().unwrap(), &["--", "docs"]), ["c5", "c4", "c3", "c2", "c1"]);
    assert_eq!(logged_in(&env, dest.to_str().unwrap(), &["HEAD~2..", "--", "app/main.txt"]), ["c4"]);
}

#[test]
fn partial_and_sparse_clone_downloads_only_the_scope() {
    require_git!();
    let env = Env::new();
    let (_src, url) = filterable_source(&env);
    let dest = env.home.join("scoped");
    env.ok(&["clone", "--filter=blob:none", "--sparse", "app", &url, dest.to_str().unwrap()]);
    assert!(dest.join("app/main.txt").exists());
    assert!(!dest.join("docs").exists());
    assert!(has_object_locally(&env, &dest, "HEAD:app/main.txt"));
    assert!(!has_object_locally(&env, &dest, "HEAD:docs/guide.txt"), "blobs outside the scope stay on the server");
    // Widening the scope fetches the newly needed blobs.
    let out = env.veyra(&["sparse", "add", "docs"]).current_dir(&dest).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(dest.join("docs/guide.txt")).unwrap(), "docs 4\n");
}

/// main and topic change the same line of a.txt.
fn conflicting_branches(env: &Env) {
    env.commit_file("a.txt", "one\nbase\nthree\n", "base");
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("a.txt", "one\ntopic\nthree\n", "topic");
    env.ok(&["switch", "main"]);
    env.commit_file("a.txt", "one\nmain\nthree\n", "main");
}

#[test]
fn merge_strategy_ours_and_favour_options() {
    require_git!();
    let env = Env::new();
    conflicting_branches(&env);
    let main_tree = env.git(&["rev-parse", "HEAD^{tree}"]);
    env.ok(&["merge", "-s", "ours", "topic"]);
    assert_eq!(env.git(&["rev-parse", "HEAD^{tree}"]), main_tree, "-s ours keeps our tree");
    assert_eq!(env.git(&["log", "-1", "--format=%p"]).split_whitespace().count(), 2);
    env.ok(&["undo"]);

    env.ok(&["merge", "-X", "theirs", "topic"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("one\ntopic\nthree\n"));
    env.ok(&["undo"]);
    env.ok(&["merge", "-X", "ours", "topic"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("one\nmain\nthree\n"));
    env.assert_git_clean_and_valid();
    env.veyra(&["merge", "-s", "frobnicate", "topic"]).assert().failure();
}

#[test]
fn octopus_merges_several_branches_or_nothing() {
    require_git!();
    let env = Env::new();
    env.commit_file("base.txt", "base\n", "base");
    for b in ["b1", "b2", "b3"] {
        env.ok(&["switch", "-c", b, "main"]);
        env.commit_file(&format!("{b}.txt"), "x\n", b);
    }
    env.ok(&["switch", "main"]);
    let out = env.ok(&["merge", "b1", "b2", "b3"]);
    assert!(out.contains("Merge"), "{out}");
    // (As in Git, `main` isn't a parent: each branch has all of its commits.)
    assert_eq!(env.git(&["log", "-1", "--format=%p"]).split_whitespace().count(), 3);
    assert_eq!(env.git(&["log", "-1", "--format=%s"]).trim(), "Merge branches 'b1', 'b2' and 'b3'");
    for b in ["b1", "b2", "b3"] {
        assert!(env.read(&format!("{b}.txt")).is_some());
    }
    env.assert_git_clean_and_valid();

    // A conflicting head stops the whole octopus before anything changes.
    let before = env.git(&["rev-parse", "HEAD"]);
    for (b, content) in [("c1", "one\n"), ("c2", "two\n")] {
        env.ok(&["switch", "-c", b, "main"]);
        env.commit_file("same.txt", content, b);
    }
    env.ok(&["switch", "main"]);
    env.veyra(&["merge", "c1", "c2"]).assert().failure().stderr(predicate::str::contains("octopus"));
    assert_eq!(env.git(&["rev-parse", "HEAD"]), before);
    env.assert_git_clean_and_valid();
}

#[test]
fn subtree_merges_into_a_directory() {
    require_git!();
    let env = Env::new();
    env.commit_file("app.txt", "app\n", "app");
    // An unrelated project history on branch `lib`.
    env.git(&["switch", "-q", "--orphan", "lib"]); // empties the index and removes tracked files
    env.write("lib.txt", "lib 1\n");
    env.write("util/helper.txt", "help\n");
    env.git(&["add", "."]);
    env.git(&["commit", "-q", "-m", "lib 1"]);
    env.git(&["switch", "-q", "main"]);

    // First merge: named directory (unrelated histories).
    env.ok(&["merge", "-X", "subtree=vendor/lib", "lib"]);
    assert_eq!(env.read("vendor/lib/lib.txt").as_deref(), Some("lib 1\n"));
    assert_eq!(env.read("app.txt").as_deref(), Some("app\n"));
    assert!(env.read("lib.txt").is_none(), "nothing lands at the top level");

    // Later merges find the directory on their own.
    env.git(&["switch", "-q", "lib"]);
    env.write("lib.txt", "lib 2\n");
    env.git(&["commit", "-q", "-am", "lib 2"]);
    env.git(&["switch", "-q", "main"]);
    env.commit_file("app.txt", "app 2\n", "app 2");
    env.ok(&["merge", "-s", "subtree", "lib"]);
    assert_eq!(env.read("vendor/lib/lib.txt").as_deref(), Some("lib 2\n"));
    assert_eq!(env.read("app.txt").as_deref(), Some("app 2\n"));
    env.assert_git_clean_and_valid();
}

fn worktree_files(dir: &std::path::Path) -> Vec<String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn non_cone_sparse_patterns_agree_with_git() {
    require_git!();
    let env = Env::new();
    for f in [
        "README.md",
        "top.txt",
        "docs/guide.md",
        "docs/img/logo.png",
        "docs/drafts/wip.md",
        "src/a/test_x.rs",
        "src/a/x.rs",
        "notes/n.md",
    ] {
        env.write(f, "x\n");
    }
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "files"]);

    let patterns = ["/*", "!/*/", "/docs/", "!/docs/drafts/", "*.md", "!*.png", "src/**/test_*.rs"];
    let mut args = vec!["sparse", "set", "--no-cone"];
    args.extend(patterns);
    env.ok(&args);
    let ours = worktree_files(&env.repo);
    assert_eq!(
        ours,
        vec!["README.md", "docs/drafts/wip.md", "docs/guide.md", "notes/n.md", "src/a/test_x.rs", "top.txt"]
    );
    assert_eq!(env.git(&["config", "core.sparseCheckoutCone"]).trim(), "false");
    // Git applying the same patterns changes nothing.
    env.git(&["sparse-checkout", "reapply"]);
    assert_eq!(worktree_files(&env.repo), ours);
    assert_eq!(env.git(&["status", "--porcelain"]), "");

    // Patterns set by Git are honoured by Veyra (checkout of another commit keeps them).
    let mut gitargs = vec!["sparse-checkout", "set", "--no-cone"];
    gitargs.extend(["/*", "!/*/", "/src/"]);
    env.git(&gitargs);
    let git_view = worktree_files(&env.repo);
    env.commit_file("src/a/new.rs", "n\n", "more");
    env.write("docs/guide.md", "changed but hidden\n");
    assert!(env.ok(&["sparse", "list"]).contains("/src/"));
    env.ok(&["switch", "-c", "other"]);
    let mut expected = git_view.clone();
    expected.push("src/a/new.rs".into());
    expected.sort();
    expected.retain(|f| f != "docs/guide.md");
    let mut now = worktree_files(&env.repo);
    now.retain(|f| f != "docs/guide.md");
    assert_eq!(now, expected);
}

fn doctor_objects_check(env: &Env, dir: &std::path::Path) -> (bool, serde_json::Value) {
    let out = env.veyra(&["doctor", "--full", "--json"]).current_dir(dir).output().unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let check = doc["checks"].as_array().unwrap().iter().find(|c| c["name"] == "Objects").unwrap().clone();
    (out.status.success(), check)
}

/// Make a stored object file writable (Git stores them read-only).
fn writable(path: &std::path::Path) {
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(path, perms).unwrap();
}

#[test]
fn doctor_full_finds_corrupt_and_missing_objects() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "alpha\n", "one");
    env.commit_file("b.txt", "beta\n", "two");
    env.git(&["gc", "-q"]);
    env.commit_file("c.txt", "gamma\n", "three");
    let (ok, check) = doctor_objects_check(&env, &env.repo);
    assert!(ok, "{check}");
    assert_eq!(check["status"], "pass", "{check}");
    // (`git gc` may also write a cruft pack.)
    let evidence = check["evidence"].as_str().unwrap().to_owned();
    assert!(!evidence.contains(" 0 packs") && evidence.contains("verified"), "{check}");

    // A loose object whose content hashes to another id.
    let blob = env.git(&["rev-parse", "HEAD:c.txt"]).trim().to_owned();
    let commit = env.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let loose = |id: &str| env.repo.join(".git/objects").join(&id[..2]).join(&id[2..]);
    let original = std::fs::read(loose(&blob)).unwrap();
    writable(&loose(&blob));
    std::fs::copy(loose(&commit), loose(&blob)).unwrap();
    let (ok, check) = doctor_objects_check(&env, &env.repo);
    assert!(!ok);
    assert_eq!(check["status"], "fail");
    let evidence = check["evidence"].as_str().unwrap();
    assert!(evidence.contains(&format!("corrupt {blob}: content hashes to {commit}")), "{evidence}");
    let mut fsck = Command::new("git");
    env.apply(&mut fsck);
    assert!(!fsck.current_dir(&env.repo).args(["fsck", "--full"]).output().unwrap().status.success());

    // A reachable object that's gone.
    std::fs::remove_file(loose(&blob)).unwrap();
    let (ok, check) = doctor_objects_check(&env, &env.repo);
    assert!(!ok);
    assert!(check["evidence"].as_str().unwrap().contains(&format!("missing {blob}")), "{check}");
    std::fs::write(loose(&blob), &original).unwrap();
    assert!(doctor_objects_check(&env, &env.repo).0);

    // A damaged pack.
    let pack = std::fs::read_dir(env.repo.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "pack"))
        .unwrap();
    let mut bytes = std::fs::read(&pack).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    writable(&pack);
    std::fs::write(&pack, &bytes).unwrap();
    let (ok, check) = doctor_objects_check(&env, &env.repo);
    assert!(!ok);
    assert!(check["evidence"].as_str().unwrap().contains("bad pack"), "{check}");
}

#[test]
fn doctor_full_accepts_objects_a_partial_clone_left_behind() {
    require_git!();
    let env = Env::new();
    let (_src, url) = filterable_source(&env);
    let dest = env.home.join("partial");
    env.ok(&["clone", "--filter=blob:none", &url, dest.to_str().unwrap()]);
    let (ok, check) = doctor_objects_check(&env, &dest);
    assert!(ok, "{check}");
    assert!(check["evidence"].as_str().unwrap().contains("on the promisor remote"), "{check}");

    // A tree filter leaves older trees behind too; that's not a broken repository either.
    let trees = env.home.join("treeless");
    env.ok(&["clone", "--filter=tree:0", &url, trees.to_str().unwrap()]);
    assert_eq!(std::fs::read_to_string(trees.join("docs/guide.txt")).unwrap(), "docs 4\n");
    let (ok, check) = doctor_objects_check(&env, &trees);
    assert!(ok, "{check}");
    // Older trees arrive when history needs them.
    assert!(!has_object_locally(&env, &trees, "HEAD~3^{tree}"));
    let diff = env.veyra(&["diff", "--name-only", "HEAD~3", "HEAD"]).current_dir(&trees).output().unwrap();
    assert!(diff.status.success(), "{}", String::from_utf8_lossy(&diff.stderr));
    assert_eq!(String::from_utf8_lossy(&diff.stdout), "app/main.txt\ndocs/guide.txt\n");
    git_in(&env, &trees, &["fsck", "--no-dangling"]);
}

#[test]
fn reftable_repositories_are_refused_with_the_way_out() {
    require_git!();
    let env = Env::new();
    let dir = env.home.join("reftable");
    let mut init = Command::new("git");
    env.apply(&mut init);
    let made = init.args(["init", "-q", "--ref-format=reftable"]).arg(&dir).output().unwrap();
    if !made.status.success() {
        eprintln!("skipping: this git can't create reftable repositories");
        return;
    }
    env.veyra(&["status"]).current_dir(&dir).assert().failure().stderr(
        predicate::str::contains("reftable").and(predicate::str::contains("git refs migrate --ref-format=files")),
    );
    git_in(&env, &dir, &["refs", "migrate", "--ref-format=files"]);
    env.veyra(&["status"]).current_dir(&dir).assert().success();
}

fn git_lfs_available() -> bool {
    Command::new("git").args(["lfs", "version"]).output().is_ok_and(|o| o.status.success())
}

#[test]
fn git_lfs_files_round_trip_through_veyra() {
    require_git!();
    if !git_lfs_available() {
        eprintln!("skipping: git-lfs not installed");
        return;
    }
    let env = Env::new();
    // Filters go in the (test) global config so the clone below has them too; hooks go here.
    env.git(&["lfs", "install"]);
    env.git(&["lfs", "track", "*.bin"]);
    env.ok(&["add", ".gitattributes"]);
    env.write("asset.bin", "binary payload\n");
    env.ok(&["add", "asset.bin"]);
    env.ok(&["commit", "-m", "lfs asset"]);
    let stored = env.git(&["cat-file", "-p", "HEAD:asset.bin"]);
    assert!(stored.starts_with("version https://git-lfs.github.com/spec/v1"), "stored as a pointer: {stored}");
    assert!(env.git(&["lfs", "ls-files"]).contains("asset.bin"));
    assert_eq!(env.ok(&["status", "--porcelain"]), "");
    env.assert_git_clean_and_valid();

    // Veyra's push runs the pre-push hook, which uploads the content.
    let bare = env.home.join("remote.git");
    git_in(&env, &env.home, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    env.ok(&["remote", "add", "origin", bare.to_str().unwrap()]);
    env.ok(&["push", "-u", "origin", "main"]);
    assert!(bare.join("lfs/objects").is_dir(), "the pre-push hook uploaded the LFS object");

    // A fresh clone checks the real content out through the smudge filter.
    let clone = env.home.join("clone");
    env.ok(&["clone", bare.to_str().unwrap(), clone.to_str().unwrap()]);
    assert_eq!(std::fs::read_to_string(clone.join("asset.bin")).unwrap(), "binary payload\n");
    assert_eq!(git_in(&env, &clone, &["status", "--porcelain"]), "");
}

#[test]
fn rewrite_hooks_run_like_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let old = env.git(&["rev-parse", "HEAD"]).trim().to_owned();
    install_hook(&env, "post-rewrite", "echo \"$1\" > .git/rewrite-args\ncat > .git/rewrite-input");
    env.ok(&["commit", "--amend", "-m", "c1 amended"]);
    let new = env.git(&["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(std::fs::read_to_string(env.repo.join(".git/rewrite-args")).unwrap().trim(), "amend");
    assert_eq!(std::fs::read_to_string(env.repo.join(".git/rewrite-input")).unwrap(), format!("{old} {new}\n"));

    // pre-rebase can veto a rebase before anything changes.
    env.ok(&["switch", "-c", "topic"]);
    env.commit_file("t.txt", "t\n", "t");
    env.ok(&["switch", "main"]);
    env.commit_file("m.txt", "m\n", "m");
    env.ok(&["switch", "topic"]);
    let before = env.git(&["rev-parse", "HEAD"]);
    install_hook(&env, "pre-rebase", "echo \"$1\" > .git/pre-rebase-args\nexit 1");
    env.veyra(&["rebase", "main"]).assert().failure().stderr(predicate::str::contains("pre-rebase hook failed"));
    assert_eq!(env.git(&["rev-parse", "HEAD"]), before);
    assert_eq!(std::fs::read_to_string(env.repo.join(".git/pre-rebase-args")).unwrap().trim(), "main");
    install_hook(&env, "pre-rebase", "exit 0");
    env.ok(&["rebase", "main"]);
    env.assert_git_clean_and_valid();
}

#[test]
fn semantic_diff_and_impact_cover_more_languages() {
    require_git!();
    let env = Env::new();
    env.write("include/geo.h", "#pragma once\nint area(int w, int h);\n");
    env.write("src/geo.cpp", "#include \"geo.h\"\nint area(int w, int h) { return w * h; }\nint perimeter(int w, int h) { return 2 * (w + h); }\n");
    env.write("src/main.c", "#include \"../include/geo.h\"\nint main(void) { return area(1, 2); }\n");
    env.write("lib/billing.rb", "class Invoice\n  def total(a)\n    a\n  end\n\n  def due\n    1\n  end\nend\n");
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "base"]);

    env.write("src/geo.cpp", "#include \"geo.h\"\nint area(int w, int h) { return w * h * 1; }\nint perimeter(int w, int h) { return 2 * (w + h); }\n");
    env.write(
        "lib/billing.rb",
        "class Invoice\n  def total(a, tax)\n    a + tax\n  end\n\n  def due\n    1\n  end\nend\n",
    );
    let out = env.ok(&["diff", "--semantic"]);
    assert!(out.contains("function area"), "{out}");
    assert!(!out.contains("perimeter"), "{out}");
    assert!(out.contains("Invoice::total"), "{out}");
    assert!(!out.contains("due"), "{out}");
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["diff", "--functions", "--json"])).unwrap();
    let languages: Vec<&str> = json.as_array().unwrap().iter().filter_map(|f| f["language"].as_str()).collect();
    assert!(languages.contains(&"C++") && languages.contains(&"Ruby"), "{json}");
    env.ok(&["commit", "-am", "tweak"]);

    // A header change reaches every file that includes it.
    env.write("include/geo.h", "#pragma once\nint area(int w, int h, int scale);\n");
    let out = env.ok(&["impact"]);
    assert!(out.contains("src/main.c") && out.contains("src/geo.cpp"), "{out}");
    assert!(out.contains("imports include/geo.h"), "{out}");
}

#[test]
fn split_commit_can_split_one_file_by_hunk() {
    require_git!();
    let env = Env::new();
    fake_ai(&env);
    let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    env.commit_file("a.txt", &lines, "init");
    let changed = lines.replace("line 2\n", "line two\n").replace("line 19\n", "line nineteen\n");
    env.write("a.txt", &changed);
    env.write("b.txt", "b\n");
    env.ok(&["add", "a.txt", "b.txt"]);
    // This plan sends the second hunk of a.txt with b.txt, and the first hunk on its own.
    let script = env.home.join("fake-ai.sh");
    let s = std::fs::read_to_string(&script).unwrap();
    let plan = r#"{"commits":[{"message":"fix: line two","changes":["a.txt#1"]},{"message":"feat: b and nineteen","changes":["b.txt","a.txt#2"]}]}"#;
    let old_plan = s.lines().find(|l| l.contains("\"commits\"")).unwrap().to_owned();
    std::fs::write(&script, s.replace(&old_plan, &format!("' '{plan}' ;;"))).unwrap();

    let out = env.ok(&["commit", "--split", "--yes"]);
    assert!(out.contains("Proposed: 2 commits") && out.contains("a.txt#2"), "{out}");
    assert_eq!(env.git(&["log", "--format=%s", "-2"]), "feat: b and nineteen\nfix: line two\n");
    // The first commit has only the first hunk; the second completes the file.
    let first = env.git(&["show", "HEAD~1:a.txt"]);
    assert_eq!(first, lines.replace("line 2\n", "line two\n"));
    assert_eq!(env.git(&["show", "--name-only", "--format=", "HEAD~1"]).trim(), "a.txt");
    assert_eq!(env.git(&["show", "HEAD:a.txt"]), changed);
    env.assert_git_clean_and_valid();
}

#[test]
fn analyzer_plugins_run_only_once_trusted() {
    require_git!();
    let env = Env::new();
    env.write(
        "tools/plugin.sh",
        "#!/bin/sh\ninput=$(cat)\nprintf '%s' \"$input\" > .git/plugin-input\ncase \"$input\" in\n  *TODO*) echo '{\"findings\":[{\"severity\":\"high\",\"rule\":\"todo\",\"path\":\"src/a.txt\",\"line\":2,\"message\":\"No TODOs in src\"}]}' ;;\n  *) echo '{\"findings\":[]}' ;;\nesac\n",
    );
    env.write(
        ".veyra/analyzers.toml",
        "[[plugin]]\nid = \"todo-check\"\ncommand = [\"sh\", \"tools/plugin.sh\"]\npaths = [\"src/**\"]\n",
    );
    env.write("src/a.txt", "one\n");
    env.ok(&["add", "."]);
    env.ok(&["commit", "-m", "base"]);
    env.write("src/a.txt", "one\nTODO two\n");
    env.write("docs/b.txt", "TODO elsewhere\n");
    env.ok(&["add", "."]);

    // Committed, but not trusted here: it doesn't run, and says how to trust it.
    let out = env.veyra(&["analyze", "--fail-on", "high"]).output().unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("isn't trusted here") && stderr.contains("--trust-plugin todo-check"), "{stderr}");
    assert!(!env.repo.join(".git/plugin-input").exists(), "the plugin never ran");

    // Trusted: it runs on the files it asked for, and its findings count.
    env.veyra(&["analyze", "--trust-plugin", "todo-check", "--fail-on", "high"]).assert().failure();
    let input: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(env.repo.join(".git/plugin-input")).unwrap()).unwrap();
    assert_eq!(input["version"], 1);
    let sent: Vec<&str> = input["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(sent, vec!["src/a.txt"], "only files matching its paths");
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["analyze", "--json"])).unwrap();
    assert_eq!(json[0]["rule"], "todo-check/todo", "{json}");
    assert_eq!(json[0]["area"], "plugin");

    // A changed definition (say, from a pull) is not trusted until reviewed again.
    env.write(
        ".veyra/analyzers.toml",
        "[[plugin]]\nid = \"todo-check\"\ncommand = [\"sh\", \"tools/plugin.sh\", \"--more\"]\npaths = [\"src/**\"]\n",
    );
    let out = env.veyra(&["analyze", "--json"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "[]");
    assert!(String::from_utf8_lossy(&out.stderr).contains("isn't trusted here"));
    // And a broken trusted plugin fails --fail-on instead of passing silently.
    env.write("tools/plugin.sh", "#!/bin/sh\nexit 3\n");
    env.ok(&["analyze", "--trust-plugin", "todo-check", "--no-plugins"]);
    let out = env.veyra(&["analyze", "--fail-on", "high"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("plugin todo-check failed (exit code 3)"));
}

#[test]
fn attest_run_keeps_argument_boundaries() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    // A script in a directory with a space, given an argument with a space and a backslash.
    env.write("my tools/check.sh", "printf '%s|%s' \"$1\" \"$2\" > .git/attest-args\n");
    env.ok(&["attest", "run", "--", "sh", "my tools/check.sh", r"C:\Program Files\x", "it's"]);
    assert_eq!(std::fs::read_to_string(env.repo.join(".git/attest-args")).unwrap(), r"C:\Program Files\x|it's");
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["attest", "list", "--json"])).unwrap();
    let predicate = &list["attestations"][0]["statement"]["predicate"];
    assert_eq!(predicate["success"], true, "{predicate}");
    assert_eq!(predicate["argv"][2], r"C:\Program Files\x");

    // One word is still a shell line.
    env.ok(&["attest", "run", "--", "true && exit 0"]);
    // A command that can't start isn't recorded as a failed test.
    env.veyra(&["attest", "run", "--", "definitely-not-a-command-xyz", "--version"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("could not be started").and(predicate::str::contains("nothing was attested")));
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["attest", "list", "--json"])).unwrap();
    assert_eq!(list["attestations"].as_array().unwrap().len(), 2);
}

#[test]
fn discard_points_to_staged_changes_and_commit_messages_drop_a_bom() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.write("a.txt", "changed\n");
    env.ok(&["add", "a.txt"]);
    // -F with a UTF-8 BOM (Windows PowerShell 5.1's `Set-Content -Encoding utf8`).
    std::fs::write(env.home.join("msg.txt"), "\u{feff}feat: change a\n").unwrap();
    env.ok(&["commit", "-F", env.home.join("msg.txt").to_str().unwrap()]);
    assert_eq!(env.git(&["log", "-1", "--format=%s"]), "feat: change a\n");

    // Undoing the commit leaves its changes staged, and says so.
    let out = env.veyra(&["undo"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("still staged"), "{}", String::from_utf8_lossy(&out.stderr));
    // discard finds nothing in the worktree, and points at the staged change.
    let out = env.veyra(&["discard", "a.txt", "--yes"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("nothing to restore"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1 path has staged changes") && stderr.contains("veyra restore --staged --worktree a.txt"),
        "{stderr}"
    );
    env.ok(&["restore", "--staged", "--worktree", "a.txt", "--yes"]);
    assert_eq!(env.read("a.txt").as_deref(), Some("a\n"));
}

/// A `git` command in `env`'s repository, for feeding stdin.
fn git_cmd(env: &Env, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    env.apply(&mut cmd);
    cmd.current_dir(&env.repo).args(args);
    cmd
}

/// The raw message bytes of HEAD, as stored in the commit object.
fn head_message_in(env: &Env, dir: &std::path::Path) -> String {
    let raw = git_in(env, dir, &["cat-file", "commit", "HEAD"]);
    raw.split_once("\n\n").map(|(_, m)| m.to_owned()).unwrap_or_default()
}

#[test]
fn commit_file_dash_reads_the_message_from_stdin_like_git() {
    require_git!();
    let veyra = Env::new();
    let git = Env::new();
    veyra.commit_file("base.txt", "base\n", "c1");
    git.write("base.txt", "base\n");
    git.git(&["add", "base.txt"]);
    git.git(&["commit", "-m", "c1"]);

    let messages = [
        // Trailing whitespace and trailing blank lines.
        "fix: subject  \n\nbody line\t\n\n\n\n",
        // Leading blank lines, several paragraphs, a run of blank lines, a '#' line (kept, as
        // `-F` without an editor only cleans whitespace) and no final newline.
        "\n\nfeat: several paragraphs\n\nfirst paragraph\nstill first\n\n\n\nsecond paragraph\n# not a comment here",
    ];
    for (i, (msg, flag)) in messages.iter().zip(["-F", "--file=-"]).enumerate() {
        let path = format!("f{i}.txt");
        let args: Vec<&str> = if flag == "-F" { vec!["commit", "-F", "-"] } else { vec!["commit", flag] };
        veyra.write(&path, "x\n");
        veyra.ok(&["add", &path]);
        assert_cmd::Command::from_std(veyra.veyra(&args)).write_stdin(*msg).assert().success();
        git.write(&path, "x\n");
        git.git(&["add", &path]);
        assert_cmd::Command::from_std(git_cmd(&git, &args)).write_stdin(*msg).assert().success();
        assert_eq!(head_message_in(&veyra, &veyra.repo), head_message_in(&git, &git.repo), "message {i} ({flag})");
    }
    veyra.assert_git_clean_and_valid();

    // An empty (or blank) message on stdin aborts the commit, as in git.
    for empty in ["", "\n  \n\t\n"] {
        veyra.write("e.txt", empty);
        veyra.ok(&["add", "e.txt"]);
        let before = veyra.git(&["rev-parse", "HEAD"]);
        assert_cmd::Command::from_std(veyra.veyra(&["commit", "-F", "-"]))
            .write_stdin(empty)
            .assert()
            .failure()
            .stderr(predicate::str::contains("empty commit message"));
        assert_eq!(veyra.git(&["rev-parse", "HEAD"]), before);
        git.write("e.txt", empty);
        git.git(&["add", "e.txt"]);
        assert_cmd::Command::from_std(git_cmd(&git, &["commit", "-F", "-"]))
            .write_stdin(empty)
            .assert()
            .failure()
            .stderr(predicate::str::contains("empty commit message"));
    }

    // Other commit flags still apply: -a stages tracked changes, --assisted-by adds its trailer.
    veyra.ok(&["commit", "-m", "stage e"]);
    veyra.write("base.txt", "changed\n");
    assert_cmd::Command::from_std(veyra.veyra(&["commit", "-a", "-F", "-", "--assisted-by", "Test Model"]))
        .write_stdin("chore: from stdin\n")
        .assert()
        .success();
    assert_eq!(head_message_in(&veyra, &veyra.repo), "chore: from stdin\n\nAssisted-by: Test Model\n");
    veyra.assert_git_clean_and_valid();

    // The staged-secret check still runs on a message read from stdin.
    let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    veyra.write("config.ts", &format!("export const token = '{token}';\n"));
    veyra.ok(&["add", "config.ts"]);
    let before = veyra.git(&["rev-parse", "HEAD"]);
    assert_cmd::Command::from_std(veyra.veyra(&["commit", "-F", "-"]))
        .write_stdin("add config\n")
        .assert()
        .failure()
        .stderr(predicate::str::contains("commit blocked"));
    assert_eq!(veyra.git(&["rev-parse", "HEAD"]), before);
}

#[test]
fn commit_refuses_message_and_file_together_like_git() {
    require_git!();
    let veyra = Env::new();
    let git = Env::new();
    for env in [&veyra, &git] {
        env.write("base.txt", "base\n");
        env.git(&["add", "base.txt"]);
        env.git(&["commit", "-m", "c1"]);
        env.write("staged.txt", "x\n");
        env.git(&["add", "staged.txt"]);
    }
    let vfile = outside_file(&veyra, "msg.txt", "from the file\n");
    let gfile = outside_file(&git, "msg.txt", "from the file\n");

    // Each case once per tool, with that tool's message file in place of `{f}`.
    let cases: [&[&str]; 6] = [
        &["commit", "-m", "from -m", "-F", "{f}"],
        &["commit", "-F", "{f}", "-m", "from -m"],
        &["commit", "-m", "from -m", "-F", "-"],
        &["commit", "--file=-", "--message=from -m"],
        &["commit", "-m", "a", "-m", "b", "--file", "{f}"],
        &["commit", "--amend", "-m", "from -m", "-F", "{f}"],
    ];
    for case in cases {
        for (env, file, is_veyra) in [(&veyra, &vfile, true), (&git, &gfile, false)] {
            let args: Vec<&str> = case.iter().map(|a| if *a == "{f}" { file.as_str() } else { a }).collect();
            let before = env.git(&["rev-parse", "HEAD"]);
            let status = env.git(&["status", "--porcelain"]);
            let assert = run_with_stdin(env, is_veyra, &args, "from stdin\n").failure();
            if is_veyra {
                // A usage error (exit 2) that names both options.
                assert.code(2).stderr(predicate::str::contains("--message").and(predicate::str::contains("--file")));
            }
            assert_eq!(env.git(&["rev-parse", "HEAD"]), before, "{case:?} made a commit (veyra: {is_veyra})");
            assert_eq!(env.git(&["status", "--porcelain"]), status, "{case:?} changed the index");
        }
    }
    // Either option alone still commits.
    veyra.ok(&["commit", "-F", &vfile]);
    assert_eq!(head_message_in(&veyra, &veyra.repo), "from the file\n");
    veyra.assert_git_clean_and_valid();
}

fn ignored_add_fixture(env: &Env) {
    env.write(".gitignore", "ign/\n*.log\n");
    env.git(&["add", ".gitignore"]);
    env.git(&["commit", "-m", "init"]);
    env.write("ign/a.md", "x\n");
    env.write("d/k.txt", "k\n");
    env.write("d/x.log", "x\n");
    env.write("b.txt", "b\n");
}

/// Run `veyra add <paths>` in `veyra_env` and `git add <paths>` in `git_env`; both must agree on
/// the exit status and on what ends up staged. Returns veyra's stderr.
fn add_matches_git(paths: &[&str], expect_fail: bool) -> String {
    let (v, g) = (Env::new(), Env::new());
    ignored_add_fixture(&v);
    ignored_add_fixture(&g);
    let mut vargs = vec!["add"];
    vargs.extend_from_slice(paths);
    let vout = v.veyra(&vargs).output().unwrap();
    let mut gcmd = Command::new("git");
    g.apply(&mut gcmd);
    let gout = gcmd.current_dir(&g.repo).args(&vargs).output().unwrap();
    assert_eq!(vout.status.success(), !expect_fail, "veyra: {}", String::from_utf8_lossy(&vout.stderr));
    assert_eq!(vout.status.success(), gout.status.success(), "exit status differs from git for {paths:?}");
    assert_eq!(
        v.git(&["status", "--porcelain"]),
        g.git(&["status", "--porcelain"]),
        "staged state differs from git for {paths:?}"
    );
    String::from_utf8_lossy(&vout.stderr).into_owned()
}

#[test]
fn add_stages_ok_paths_and_reports_ignored_ones_like_git() {
    require_git!();
    let err = add_matches_git(&["b.txt", "ign/a.md"], true);
    assert!(err.contains("ign/a.md") && err.contains("--force"), "{err}");
}

#[test]
fn add_of_only_ignored_paths_fails_like_git() {
    require_git!();
    add_matches_git(&["ign/a.md"], true);
    add_matches_git(&["ign"], true);
}

#[test]
fn add_of_directory_silently_skips_ignored_files_inside_like_git() {
    require_git!();
    add_matches_git(&["d"], false);
    add_matches_git(&["d", "b.txt"], false);
    add_matches_git(&["d/*"], false);
}

#[test]
fn add_with_a_missing_path_still_stages_nothing_like_git() {
    require_git!();
    add_matches_git(&["b.txt", "nope", "ign/a.md"], true);
}

// ------------------------------------------------------------------------------------------
// `-F <file>` / `--file` / `-F -` on tag, notes and merge, checked against git.

/// A message file with everything git's clean-up touches: leading and trailing blank lines,
/// trailing whitespace, a run of blank lines, a `#` line and CRLF line endings.
const MESSY_MESSAGE: &str = "\n\nsubject  \r\n\r\nbody\t\n# hash line\n\n\n\nmore\n\n\n";

/// Write `content` next to (not inside) `env`'s repository and return its absolute path.
fn outside_file(env: &Env, name: &str, content: &str) -> String {
    let path = env.repo.parent().unwrap().join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_owned()
}

/// Run `args` through git (`veyra == false`) or veyra in `env`'s repository with `stdin`.
fn run_with_stdin(env: &Env, veyra: bool, args: &[&str], stdin: &str) -> assert_cmd::assert::Assert {
    let cmd = if veyra { env.veyra(args) } else { git_cmd(env, args) };
    assert_cmd::Command::from_std(cmd).write_stdin(stdin.to_owned()).assert()
}

/// The message of an object as stored (everything after the header's blank line).
fn object_message(env: &Env, kind: &str, rev: &str) -> String {
    let raw = env.git(&["cat-file", kind, rev]);
    raw.split_once("\n\n").map(|(_, m)| m.to_owned()).unwrap_or_default()
}

/// A tag object's bytes after its `tagger` line: the blank separator line (if any) and the
/// message, so an empty message is compared with its separator too.
fn tag_body(env: &Env, rev: &str) -> String {
    let raw = env.git(&["cat-file", "tag", rev]);
    let start = raw.find("\ntagger ").expect("an annotated tag has a tagger") + 1;
    let after = &raw[start..];
    after[after.find('\n').unwrap() + 1..].to_owned()
}

#[test]
fn tag_file_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let file = outside_file(&env, "msg.txt", MESSY_MESSAGE);
    let empty = outside_file(&env, "empty.txt", "");

    // -F implies an annotated tag, like -m; with -a it is the same.
    let cases: [(&[&str], &str); 4] = [
        (&["-F", &file], ""),
        (&[&format!("--file={file}")], ""),
        (&["-a", "--file", &file], ""),
        (&["-F", "-"], MESSY_MESSAGE),
    ];
    for (i, (flags, stdin)) in cases.iter().enumerate() {
        let (g, v) = (format!("g{i}"), format!("v{i}"));
        let mut git_args = vec!["tag", g.as_str()];
        git_args.extend_from_slice(flags);
        let mut veyra_args = vec!["tag", v.as_str()];
        veyra_args.extend_from_slice(flags);
        run_with_stdin(&env, false, &git_args, stdin).success();
        run_with_stdin(&env, true, &veyra_args, stdin).success();
        assert_eq!(env.git(&["cat-file", "-t", &v]), "tag\n", "case {i}: veyra made an annotated tag");
        assert_eq!(tag_body(&env, &v), tag_body(&env, &g), "case {i} ({flags:?})");
    }
    // An empty message file still makes an annotated tag with an empty message.
    env.git(&["tag", "ge", "-F", &empty]);
    env.ok(&["tag", "ve", "-F", &empty]);
    assert_eq!(env.git(&["cat-file", "-t", "ve"]), "tag\n");
    assert_eq!(tag_body(&env, "ve"), tag_body(&env, "ge"));

    // -m together with -F is refused, as in git, and no tag is made.
    run_with_stdin(&env, false, &["tag", "gx", "-m", "x", "-F", &file], "").failure();
    run_with_stdin(&env, true, &["tag", "vx", "-m", "x", "-F", &file], "").failure();
    assert_eq!(env.git(&["tag", "--list", "vx"]), "");
    // A missing file is an error, and no tag is made.
    run_with_stdin(&env, true, &["tag", "vm", "-F", "does-not-exist.txt"], "")
        .failure()
        .stderr(predicate::str::contains("does-not-exist.txt"));
    assert_eq!(env.git(&["tag", "--list", "vm"]), "");
    env.assert_git_clean_and_valid();
}

#[test]
fn notes_file_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let file = outside_file(&env, "msg.txt", MESSY_MESSAGE);
    let second = outside_file(&env, "second.txt", "second file  \n\n");
    let note = |r: &str| env.git(&["notes", "--ref", r, "show"]);

    // Each step runs through git on refs/notes/g and through veyra on refs/notes/v; the notes
    // must stay identical. Several -m / -F become paragraphs in command-line order.
    let steps: [(&[&str], &str); 8] = [
        (&["add", "-F", &file], ""),
        (&["add", "-f", "-F", "-"], MESSY_MESSAGE),
        (&["append", "--file", &second], ""),
        (&["append", "-F", "-"], "from stdin\n"),
        (&["add", "-f", "-m", "first", "-F", &file], ""),
        (&["add", "-f", "-F", &file, "-m", "last"], ""),
        (&["add", "-f", "-F", &second, "-F", &file], ""),
        (&["append", "-m", "m1", "-F", &second, "-m", "m2"], ""),
    ];
    for (i, (args, stdin)) in steps.iter().enumerate() {
        let mut git_args = vec!["notes", "--ref", "g"];
        git_args.extend_from_slice(args);
        let mut veyra_args = vec!["notes", "--ref", "v"];
        veyra_args.extend_from_slice(args);
        run_with_stdin(&env, false, &git_args, stdin).success();
        run_with_stdin(&env, true, &veyra_args, stdin).success();
        assert_eq!(note("v"), note("g"), "step {i} ({args:?})");
    }
    // Adding over an existing note without -f fails in both, and leaves the note alone.
    let before = note("v");
    run_with_stdin(&env, false, &["notes", "--ref", "g", "add", "-F", &file], "").failure();
    run_with_stdin(&env, true, &["notes", "--ref", "v", "add", "-F", &file], "").failure();
    assert_eq!(note("v"), before);
    env.assert_git_clean_and_valid();
}

#[test]
fn merge_file_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.ok(&["switch", "-c", "side"]);
    env.commit_file("s.txt", "s\n", "side");
    env.ok(&["switch", "main"]);
    env.commit_file("b.txt", "b\n", "c2");
    let file = outside_file(&env, "msg.txt", MESSY_MESSAGE);
    let second = outside_file(&env, "second.txt", "second file  \n\n");

    // Each case merges `side` into a fresh branch off main, once with git and once with veyra.
    let cases: [&[&str]; 5] = [
        &["-F", &file],
        &[&format!("--file={file}")],
        &["-m", "first", "-F", &file],
        &["-F", &file, "-m", "last"],
        &["-F", &second, "--file", &file],
    ];
    for (i, flags) in cases.iter().enumerate() {
        let (g, v) = (format!("g{i}"), format!("v{i}"));
        env.git(&["switch", "-q", "-c", &g, "main"]);
        let mut args = vec!["merge", "--no-ff"];
        args.extend_from_slice(flags);
        args.push("side");
        env.git(&args);
        env.git(&["switch", "-q", "-c", &v, "main"]);
        env.ok(&args);
        assert_eq!(env.git(&["rev-list", "--parents", "-n1", &v]).split_whitespace().count(), 3, "case {i}");
        assert_eq!(object_message(&env, "commit", &v), object_message(&env, "commit", &g), "case {i} ({flags:?})");
    }

    // `-F -` reads standard input (git itself reads a file named `-` here; the result for the
    // same text must be what git makes from a file).
    env.git(&["switch", "-q", "-c", "gs", "main"]);
    env.git(&["merge", "--no-ff", "-F", &file, "side"]);
    env.git(&["switch", "-q", "-c", "vs", "main"]);
    run_with_stdin(&env, true, &["merge", "--no-ff", "-F", "-", "side"], MESSY_MESSAGE).success();
    assert_eq!(object_message(&env, "commit", "vs"), object_message(&env, "commit", "gs"));

    // An empty message is refused before anything changes.
    let empty = outside_file(&env, "empty.txt", "\n  \n");
    env.git(&["switch", "-q", "-c", "ve", "main"]);
    let before = env.git(&["rev-parse", "HEAD"]);
    run_with_stdin(&env, true, &["merge", "--no-ff", "-F", &empty, "side"], "")
        .failure()
        .stderr(predicate::str::contains("empty"));
    assert_eq!(env.git(&["rev-parse", "HEAD"]), before);
    env.assert_git_clean_and_valid();
}

// ------------------------------------------------------------------------------------------
// `-m <text>` on tag, notes and merge: the same clean-up as a message file, and repeated `-m`
// (one paragraph each), checked against git.

#[test]
fn tag_message_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");

    // Git cleans a tag's -m text like a message file: `#` lines go, trailing whitespace and
    // surplus blank lines too. Repeated -m become paragraphs; an empty -m adds nothing.
    let cases: [&[&str]; 8] = [
        &["-m", "# c"],
        &["-m", "a  "],
        &["-m", MESSY_MESSAGE],
        &["-m", ""],
        &["-m", "x", "-m", "y"],
        &["-m", "  a  ", "-m", "", "-m", "# c", "-m", "b\n\n\n"],
        &["-a", "-m", "x", "--message", "y"],
        &["-m", "# only", "-m", "  "],
    ];
    for (i, flags) in cases.iter().enumerate() {
        let (g, v) = (format!("g{i}"), format!("v{i}"));
        let mut git_args = vec!["tag", g.as_str()];
        git_args.extend_from_slice(flags);
        let mut veyra_args = vec!["tag", v.as_str()];
        veyra_args.extend_from_slice(flags);
        run_with_stdin(&env, false, &git_args, "").success();
        run_with_stdin(&env, true, &veyra_args, "").success();
        assert_eq!(env.git(&["cat-file", "-t", &v]), "tag\n", "case {i}: veyra made an annotated tag");
        assert_eq!(tag_body(&env, &v), tag_body(&env, &g), "case {i} ({flags:?})");
    }
    // `tag create` takes repeated -m the same way.
    env.ok(&["tag", "create", "vc", "-m", "x  ", "-m", "# c", "-m", "y"]);
    env.git(&["tag", "gc", "-m", "x  ", "-m", "# c", "-m", "y"]);
    assert_eq!(tag_body(&env, "vc"), tag_body(&env, "gc"));
    // -m together with -F is still refused.
    let file = outside_file(&env, "msg.txt", "from file\n");
    run_with_stdin(&env, true, &["tag", "vx", "-m", "x", "-m", "y", "-F", &file], "").failure();
    assert_eq!(env.git(&["tag", "--list", "vx"]), "");
    env.assert_git_clean_and_valid();
}

#[test]
fn notes_message_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    // `notes list` names the note blob, so equal lists mean equal notes (or no note in both).
    let list = |r: &str| env.git(&["notes", "--ref", r, "list"]);

    // Git trims each -m like a message file but keeps `#` lines in notes.
    let steps: [&[&str]; 9] = [
        &["add", "-m", "a  "],
        &["add", "-f", "-m", "# c", "-m", "x  ", "-m", MESSY_MESSAGE],
        &["append", "-m", "p", "-m", "", "-m", "q  "],
        &["append", "-m", "  "],
        &["add", "-f", "-m", "\n\n  lead\n\n\n"],
        &["append", "-m", "\n\nmore\t\n\n"],
        &["add", "-f", "-m", ""],
        &["append", "-m", " \n "],
        &["add", "-m", "back"],
    ];
    for (i, args) in steps.iter().enumerate() {
        let mut git_args = vec!["notes", "--ref", "g"];
        git_args.extend_from_slice(args);
        let mut veyra_args = vec!["notes", "--ref", "v"];
        veyra_args.extend_from_slice(args);
        run_with_stdin(&env, false, &git_args, "").success();
        run_with_stdin(&env, true, &veyra_args, "").success();
        assert_eq!(list("v"), list("g"), "step {i} ({args:?})");
    }
    assert_eq!(env.git(&["notes", "--ref", "v", "show"]), "back\n");
    env.assert_git_clean_and_valid();
}

#[test]
fn merge_message_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.ok(&["switch", "-c", "side"]);
    env.commit_file("s.txt", "s\n", "side");
    env.ok(&["switch", "main"]);
    env.commit_file("b.txt", "b\n", "c2");
    let file = outside_file(&env, "msg.txt", MESSY_MESSAGE);

    // Repeated -m become paragraphs; merge keeps `#` lines given with -m, like commit -m.
    let cases: [&[&str]; 5] = [
        &["-m", "x", "-m", "y"],
        &["-m", "# c", "-m", "x  ", "-m", "\n\ny\n\n\n"],
        &["-m", MESSY_MESSAGE],
        &["-m", "a", "-F", &file, "-m", "b", "-m", ""],
        &["--message", "x", "--message=y"],
    ];
    for (i, flags) in cases.iter().enumerate() {
        let (g, v) = (format!("g{i}"), format!("v{i}"));
        env.git(&["switch", "-q", "-c", &g, "main"]);
        let mut args = vec!["merge", "--no-ff"];
        args.extend_from_slice(flags);
        args.push("side");
        env.git(&args);
        env.git(&["switch", "-q", "-c", &v, "main"]);
        env.ok(&args);
        assert_eq!(env.git(&["rev-list", "--parents", "-n1", &v]).split_whitespace().count(), 3, "case {i}");
        assert_eq!(object_message(&env, "commit", &v), object_message(&env, "commit", &g), "case {i} ({flags:?})");
    }

    // A message that is empty after clean-up is refused before anything changes (git refuses
    // too, but only after merging, leaving the merge in progress).
    for flags in [&["-m", ""][..], &["-m", "  \n", "-m", ""]] {
        env.git(&["switch", "-q", "-C", "ve", "main"]);
        let before = env.git(&["rev-parse", "HEAD"]);
        let mut args = vec!["merge", "--no-ff"];
        args.extend_from_slice(flags);
        args.push("side");
        run_with_stdin(&env, true, &args, "").failure().stderr(predicate::str::contains("empty"));
        assert_eq!(env.git(&["rev-parse", "HEAD"]), before, "{flags:?}");
    }
    env.assert_git_clean_and_valid();
}

/// HEAD's tree, parents and raw message, for comparing what git and veyra committed.
fn head_commit_shape(env: &Env) -> String {
    env.git(&["log", "-1", "--format=%T%n%P%n%B"])
}

/// Run `args` through git, put HEAD back to where it was (keeping the index), then run them
/// through veyra. Both must succeed; returns each one's stdout and the commit each made.
fn commit_both(env: &Env, args: &[&str]) -> [(String, String); 2] {
    let base = env.git(&["rev-parse", "HEAD"]);
    let git_out = git_cmd(env, args).output().unwrap();
    assert!(git_out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&git_out.stderr));
    let git_made = head_commit_shape(env);
    env.git(&["reset", "-q", "--soft", base.trim()]);
    let veyra_out = env.veyra(args).output().unwrap();
    assert!(veyra_out.status.success(), "veyra {args:?}: {}", String::from_utf8_lossy(&veyra_out.stderr));
    let veyra_made = head_commit_shape(env);
    [
        (String::from_utf8_lossy(&git_out.stdout).into_owned(), git_made),
        (String::from_utf8_lossy(&veyra_out.stdout).into_owned(), veyra_made),
    ]
}

#[test]
fn commit_quiet_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    // (arguments, whether to stage the change first)
    let cases: [(&[&str], bool); 5] = [
        (&["commit", "-q", "-m", "quiet"], true),
        (&["commit", "--quiet", "-m", "quiet"], true),
        (&["commit", "-qam", "bundled"], false),
        (&["commit", "--amend", "-q", "-m", "amended"], true),
        (&["commit", "-q", "--allow-empty", "-m", "empty"], false),
    ];
    for (i, (args, stage)) in cases.iter().enumerate() {
        if i != 4 {
            env.write("a.txt", &format!("change {i}\n"));
        }
        if *stage {
            env.git(&["add", "a.txt"]);
        }
        let [(git_out, git_made), (veyra_out, veyra_made)] = commit_both(&env, args);
        assert_eq!(git_out, "", "git prints no summary with {args:?}");
        assert_eq!(veyra_out, "", "veyra prints no summary with {args:?}");
        assert_eq!(veyra_made, git_made, "case {i} ({args:?})");
    }
    // Without -q the summary is still printed.
    env.write("a.txt", "loud\n");
    env.ok(&["add", "a.txt"]);
    assert!(env.ok(&["commit", "-m", "loud"]).contains("] loud"));
    env.assert_git_clean_and_valid();
}

#[test]
fn commit_short_no_verify_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    install_hook(&env, "pre-commit", "exit 1");
    install_hook(&env, "commit-msg", "exit 1");
    env.write("a.txt", "b\n");
    env.git(&["add", "a.txt"]);
    git_cmd(&env, &["commit", "-m", "blocked"]).assert().failure();
    env.veyra(&["commit", "-m", "blocked"]).assert().failure();
    for (i, flag) in ["-n", "--no-verify"].iter().enumerate() {
        env.write("a.txt", &format!("bypass {i}\n"));
        env.git(&["add", "a.txt"]);
        let msg = format!("bypass {i}");
        let [(_, git_made), (_, veyra_made)] = commit_both(&env, &["commit", flag, "-m", &msg]);
        assert_eq!(veyra_made, git_made, "{flag}");
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn notes_long_message_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let list = |r: &str| env.git(&["notes", "--ref", r, "list"]);
    let steps: [&[&str]; 4] = [
        &["add", "--message", "first  "],
        &["add", "-f", "--message=second", "-m", "third"],
        &["append", "--message", "x"],
        &["append", "--message=y", "-F", "-"],
    ];
    for (i, args) in steps.iter().enumerate() {
        let mut git_args = vec!["notes", "--ref", "g"];
        git_args.extend_from_slice(args);
        let mut veyra_args = vec!["notes", "--ref", "v"];
        veyra_args.extend_from_slice(args);
        run_with_stdin(&env, false, &git_args, "from stdin\n").success();
        run_with_stdin(&env, true, &veyra_args, "from stdin\n").success();
        assert_eq!(list("v"), list("g"), "step {i} ({args:?})");
    }
    assert_eq!(env.git(&["notes", "--ref", "v", "show"]), "second\n\nthird\n\nx\n\ny\n\nfrom stdin\n");
    env.assert_git_clean_and_valid();
}

#[test]
fn stash_short_keep_index_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.commit_file("b.txt", "b\n", "c2");
    let state = |env: &Env| {
        (
            env.git(&["status", "--porcelain"]),
            env.git(&["rev-parse", "stash@{0}^{tree}", "stash@{0}^2^{tree}"]),
            env.read("a.txt"),
            env.read("b.txt"),
        )
    };
    for args in [&["stash", "push", "-k"][..], &["stash", "-k"], &["stash", "push", "--keep-index"]] {
        let mut after = Vec::new();
        for veyra in [false, true] {
            env.write("a.txt", "staged\n");
            env.git(&["add", "a.txt"]);
            env.write("b.txt", "unstaged\n");
            run_with_stdin(&env, veyra, args, "").success();
            after.push(state(&env));
            env.git(&["stash", "drop", "-q"]);
            env.git(&["reset", "-q", "--hard"]);
        }
        assert_eq!(after[1], after[0], "{args:?}");
        assert_eq!(after[0].0, "M  a.txt\n", "the staged change stays staged");
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn grep_name_only_option_matches_git() {
    require_git!();
    let env = Env::new();
    tagged_history(&env);
    assert_eq!(env.ok(&["grep", "--name-only", "o"]), env.git(&["grep", "--name-only", "o"]));
    assert_eq!(env.ok(&["grep", "--name-only", "o"]), env.ok(&["grep", "-l", "o"]));
}

#[test]
fn worktree_add_short_detach_option_matches_git() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "base");
    let (g, v) = (env.home.join("g-wt"), env.home.join("v-wt"));
    env.git(&["worktree", "add", "-d", g.to_str().unwrap()]);
    env.ok(&["worktree", "add", "-d", v.to_str().unwrap()]);
    for dir in [&g, &v] {
        assert_eq!(git_in(&env, dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD\n", "{}", dir.display());
        assert_eq!(git_in(&env, dir, &["rev-parse", "HEAD"]), env.git(&["rev-parse", "HEAD"]));
    }
    assert_eq!(env.git(&["branch", "--list"]), "* main\n", "no branch is created for a detached worktree");
}

#[test]
fn ls_remote_tag_and_branch_option_spellings_match_git() {
    require_git!();
    let env = Env::new();
    bare_origin(&env);
    tagged_history(&env);
    env.ok(&["push", "-u", "origin", "main", "--tags"]);
    let sorted = |s: String| {
        let mut v: Vec<String> = s.lines().map(str::to_owned).collect();
        v.sort();
        v
    };
    for flag in ["-t", "--tags", "-b", "--branches", "--heads"] {
        let theirs = sorted(env.git(&["ls-remote", flag, "origin"]));
        assert!(!theirs.is_empty(), "{flag}");
        assert_eq!(sorted(env.ok(&["ls-remote", flag, "origin"])), theirs, "ls-remote {flag}");
        assert_eq!(sorted(env.ok(&["remote", "refs", flag, "origin"])), theirs, "remote refs {flag}");
    }
}

// ------------------------------------------------------------------------------------------
// `core.commentChar` / `core.commentString`: which lines message clean-up drops as comments,
// and the comment prefix of the text Veyra writes for the editor and in MERGE_MSG, checked
// against git.

/// The comment settings tried: none (`#`), a fixed character, `auto` (git picks a character
/// for each commit message; `#` everywhere else, even after an earlier fixed value), a
/// multi-character `core.commentString`, and both keys set (the last one read wins).
const COMMENT_CONFIGS: [&[(&str, &str)]; 7] = [
    &[],
    &[("core.commentChar", ";")],
    &[("core.commentChar", "auto")],
    &[("core.commentChar", ";"), ("core.commentChar", "auto")],
    &[("core.commentString", "//")],
    &[("core.commentChar", ";"), ("core.commentString", "@")],
    &[("core.commentString", "@"), ("core.commentChar", "; ")],
];

/// A message with lines that each of `COMMENT_CONFIGS` may or may not treat as comments.
const COMMENTED_MESSAGE: &str =
    "subject\n# hash line\n; semi line\n;; double\n@ at line\n// slashes\n  # indented\nbody\n";

/// Replace the repository's comment settings with `settings`, written in order.
fn set_comment_config(env: &Env, settings: &[(&str, &str)]) {
    for key in ["core.commentChar", "core.commentString"] {
        git_cmd(env, &["config", "--unset-all", key]).output().unwrap(); // exit 5 if unset
    }
    for (key, value) in settings {
        env.git(&["config", "--add", key, value]);
    }
}

/// `git` (`veyra == false`) or `veyra` with `args` in `env`'s repository.
fn tool(env: &Env, veyra: bool, args: &[&str]) -> Command {
    if veyra { env.veyra(args) } else { git_cmd(env, args) }
}

/// An editor that keeps a copy of the file it is given (`<file>.captured`) and then adds
/// `COMMENTED_MESSAGE`'s lines above what is there, keeping the template's comment lines.
fn prepending_editor(env: &Env) -> String {
    let script = env.home.join("prepend.sh");
    let lines: String = COMMENTED_MESSAGE.lines().map(|l| format!("{l}\\n")).collect();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncp \"$1\" \"$1.captured\"\n{{ printf '{lines}'; cat \"$1\"; }} > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n"
        ),
    )
    .unwrap();
    format!("sh {}", script.to_string_lossy().replace('\\', "/"))
}

/// The "Please enter the commit message" lines of a captured commit template: the comment
/// prefix Veyra writes there must be git's (the rest of git's template lists the status).
fn template_footer(env: &Env) -> Vec<String> {
    let text = std::fs::read_to_string(env.repo.join(".git/COMMIT_EDITMSG.captured")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|l| l.contains("Please enter the commit message")).expect("a footer");
    lines[at..at + 2].iter().map(|l| (*l).to_owned()).collect()
}

fn run_ok(mut cmd: Command, what: &str) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{what} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn tag_message_cleanup_follows_core_comment_char() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let file = outside_file(&env, "msg.txt", COMMENTED_MESSAGE);
    for (i, config) in COMMENT_CONFIGS.iter().enumerate() {
        set_comment_config(&env, config);
        for (j, flags) in [["-m", COMMENTED_MESSAGE], ["-F", file.as_str()]].iter().enumerate() {
            let (g, v) = (format!("g{i}-{j}"), format!("v{i}-{j}"));
            for (veyra, name) in [(false, &g), (true, &v)] {
                let mut args = vec!["tag", name.as_str()];
                args.extend_from_slice(flags);
                run_ok(tool(&env, veyra, &args), &format!("{args:?} (veyra: {veyra})"));
            }
            assert_eq!(tag_body(&env, &v), tag_body(&env, &g), "{config:?} {flags:?}");
        }
    }
    env.assert_git_clean_and_valid();
}

#[test]
fn commit_editor_cleanup_follows_core_comment_char() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    let editor = prepending_editor(&env);
    // Messages to amend: with `auto`, git picks a character no line of the message begins
    // with, ignoring a trailing block of `#` and blank lines.
    let amended = [
        "first\n# keep hash\n; keep semi\n@ keep at\n",
        "first\n# x\n# trailing\n",
        "first # mid\n; b\n\n# trailing\n",
        "first\n# x\nb\n# y\n",
    ];
    for config in COMMENT_CONFIGS.iter() {
        set_comment_config(&env, config);
        // A new commit, from an empty template.
        let mut results = Vec::new();
        for veyra in [false, true] {
            env.git(&["checkout", "-q", "-B", "work", "main"]);
            env.write("b.txt", "b\n");
            env.git(&["add", "b.txt"]);
            let mut cmd = tool(&env, veyra, &["commit"]);
            cmd.env("GIT_EDITOR", &editor);
            run_ok(cmd, &format!("commit (veyra: {veyra})"));
            results.push((object_message(&env, "commit", "HEAD"), template_footer(&env)));
        }
        assert_eq!(results[1], results[0], "commit, {config:?}");
        // --amend, from the old message.
        for message in amended {
            let mut results = Vec::new();
            for veyra in [false, true] {
                env.git(&["checkout", "-q", "-B", "work", "main"]);
                env.write("m.txt", message);
                env.git(&["add", "m.txt"]);
                env.git(&["commit", "-q", "--cleanup=verbatim", "-m", message]);
                let mut cmd = tool(&env, veyra, &["commit", "--amend"]);
                cmd.env("GIT_EDITOR", &editor);
                run_ok(cmd, &format!("commit --amend (veyra: {veyra})"));
                results.push((object_message(&env, "commit", "HEAD"), template_footer(&env)));
            }
            assert_eq!(results[1], results[0], "commit --amend of {message:?}, {config:?}");
        }
    }
    env.git(&["checkout", "-q", "main"]);
    env.assert_git_clean_and_valid();
}

#[test]
fn merge_and_cherry_pick_messages_follow_core_comment_char() {
    require_git!();
    let env = Env::new();
    env.commit_file("c.txt", "base\n", "base");
    env.ok(&["switch", "-c", "side"]);
    env.commit_file("c.txt", "side\n", "side\n\n# hash\n; semi\n@ at\n");
    env.ok(&["switch", "main"]);
    env.commit_file("c.txt", "main\n", "main");
    let editor = prepending_editor(&env);
    for (i, config) in COMMENT_CONFIGS.iter().enumerate() {
        set_comment_config(&env, config);
        // finish: how the stopped merge or cherry-pick is committed.
        let finishes: [(&str, &[&str]); 5] = [
            ("merge", &["commit"]),
            ("merge", &["commit", "--no-edit"]),
            ("cherry-pick", &["cherry-pick", "--continue"]),
            ("cherry-pick", &["commit"]),
            ("cherry-pick", &["commit", "-m", COMMENTED_MESSAGE]),
        ];
        for (start, finish) in finishes {
            let mut results = Vec::new();
            for veyra in [false, true] {
                env.git(&["checkout", "-q", "-B", "work", "main"]);
                let out = tool(&env, veyra, &[start, "side"]).output().unwrap();
                assert!(!out.status.success(), "{start} stops on the conflict (veyra: {veyra})");
                let merge_msg = std::fs::read_to_string(env.repo.join(".git/MERGE_MSG")).unwrap();
                env.write("c.txt", "resolved\n");
                env.git(&["add", "c.txt"]);
                let mut cmd = tool(&env, veyra, finish);
                cmd.env("GIT_EDITOR", &editor);
                run_ok(cmd, &format!("{finish:?} after {start} (veyra: {veyra})"));
                results.push((merge_msg, object_message(&env, "commit", "HEAD")));
            }
            assert_eq!(results[1], results[0], "{start} then {finish:?}, config {i}: {config:?}");
        }
    }
    env.git(&["checkout", "-q", "main"]);
    env.assert_git_clean_and_valid();
}

#[test]
fn rebase_messages_and_todo_follow_core_comment_char() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "base");
    env.commit_file("x.txt", "x\n", "X\n\n# hash\n; semi\n");
    let editor = prepending_editor(&env);
    // Reword the commit, and add a comment line written with the configured prefix.
    for (i, config) in COMMENT_CONFIGS.iter().enumerate() {
        set_comment_config(&env, config);
        let prefix = match config.last() {
            Some((_, "auto")) | None => "#",
            Some((_, value)) => value,
        };
        let seq = awk_editor(
            &env,
            &format!("reword{i}"),
            &format!(r#"NR == 1 {{ sub(/^pick/, "reword"); print; print "{prefix} a note"; next }} {{ print }}"#),
        );
        let mut results = Vec::new();
        for veyra in [false, true] {
            env.git(&["checkout", "-q", "-B", "work", "main"]);
            let mut cmd = tool(&env, veyra, &["rebase", "-i", "HEAD~1"]);
            cmd.env("GIT_SEQUENCE_EDITOR", &seq).env("GIT_EDITOR", &editor);
            run_ok(cmd, &format!("rebase -i (veyra: {veyra})"));
            results.push((object_message(&env, "commit", "HEAD"), template_footer(&env)));
        }
        assert_eq!(results[1], results[0], "reword, {config:?}");
    }
    // With `;` as the comment character, a `#` line in the todo list is not a comment (git
    // refuses it), and the help text Veyra writes is commented with `;`.
    set_comment_config(&env, &[("core.commentChar", ";")]);
    let capture = env.home.join("todo-capture.sh");
    std::fs::write(&capture, "#!/bin/sh\ncp \"$1\" \"$1.captured\"\n").unwrap();
    env.git(&["checkout", "-q", "-B", "work", "main"]);
    env.veyra(&["rebase", "-i", "HEAD~1"])
        .env("GIT_SEQUENCE_EDITOR", format!("sh {}", capture.to_string_lossy().replace('\\', "/")))
        .assert()
        .success();
    let todo = std::fs::read_to_string(env.repo.join(".git/veyra/rebase-todo.captured")).unwrap();
    let comments: Vec<&str> = todo.lines().filter(|l| !l.is_empty() && !l.starts_with("pick ")).collect();
    assert!(!comments.is_empty() && comments.iter().all(|l| l.starts_with(';')), "{todo}");
    let hash = awk_editor(&env, "hash", r##"NR == 1 { print "# not a comment" } { print }"##);
    for veyra in [false, true] {
        env.git(&["checkout", "-q", "-B", "work", "main"]);
        let out = tool(&env, veyra, &["rebase", "-i", "HEAD~1"]).env("GIT_SEQUENCE_EDITOR", &hash).output().unwrap();
        assert!(!out.status.success(), "a `#` line is refused (veyra: {veyra})");
        if !veyra {
            env.git(&["rebase", "--abort"]);
        }
    }
    env.git(&["checkout", "-q", "main"]);
    env.assert_git_clean_and_valid();
}

/// Tracked and edited: `src/[id]`, `src/i`, `src/a`, `src/b`. Untracked: the same under `new/`,
/// plus `new/[id]/deep/q.tsx`. Every tool under test starts from here.
fn bracket_worktree(env: &Env) {
    env.git(&["reset", "-q", "--hard", "base"]);
    env.git(&["clean", "-qfdx"]);
    for dir in ["[id]", "i", "a", "b"] {
        env.write(&format!("src/{dir}/page.tsx"), "edited\n");
        env.write(&format!("new/{dir}/page.tsx"), "new\n");
    }
    env.write("new/[id]/deep/q.tsx", "new\n");
}

fn bracket_env() -> Env {
    let env = Env::new();
    for dir in ["[id]", "i", "a", "b"] {
        env.write(&format!("src/{dir}/page.tsx"), "original\n");
    }
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "base"]);
    env.git(&["tag", "base"]);
    env
}

/// `src/[id]/page.tsx` is a file name (every Next.js dynamic route) as well as a wildcard: Git
/// matches a pathspec literally (a file, or a directory and all below it) or as a pattern.
#[test]
fn bracketed_paths_match_literally_and_as_wildcards_like_git() {
    require_git!();
    let env = bracket_env();
    let cases: &[&[&str]] = &[
        // Literal names, also matching the wildcard's `src/i/page.tsx`.
        &["add", "src/[id]/page.tsx"],
        &["add", "./src/[id]/page.tsx"],
        &["add", "src/../src/[id]/page.tsx"],
        &["add", "new/[id]/page.tsx"],
        // Directories.
        &["add", "src/[id]"],
        &["add", "src/[id]/"],
        &["add", "new/[id]"],
        // Real wildcards.
        &["add", "src/[ab]/page.tsx"],
        &["add", "new/[ab]/*.tsx"],
        &["add", "./src/[!i]/*.tsx"],
        &["add", "*.tsx"],
        // The other commands that take paths.
        &["restore", "src/[id]/page.tsx"],
        &["restore", "src/[id]"],
        &["restore", "src/[ab]/page.tsx"],
        &["checkout", "--", "src/[id]"],
        &["checkout", "src/[id]"],
        &["rm", "-q", "--cached", "-f", "src/[id]/page.tsx"],
        &["rm", "-q", "--cached", "-f", "src/[ab]/page.tsx"],
        &["rm", "-q", "--cached", "-f", "-r", "src/[id]"],
        &["rm", "-q", "--cached", "-f", "src/[id]"], // refused without -r
        &["clean", "-f", "-d", "new/[id]"],
        // Nothing matches.
        &["add", "src/[xy]/page.tsx"],
        &["add", "src/[ab]"],
        &["add", "src/nope"],
        &["restore", "src/[xy]/page.tsx"],
        &["rm", "-q", "--cached", "src/[xy]/page.tsx"],
    ];
    for args in cases {
        let mut results = Vec::new();
        for veyra in [false, true] {
            bracket_worktree(&env);
            // `veyra rm` has no -q.
            let args: Vec<&str> = args.iter().copied().filter(|a| !(veyra && *a == "-q")).collect();
            let out = tool(&env, veyra, &args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!err.contains(".gitignore"), "nothing is ignored here, {args:?}: {err}");
            if !out.status.success() && !args.contains(&"--cached") {
                assert!(err.contains("did not match any"), "{args:?} (veyra: {veyra}): {err}");
            }
            results.push((out.status.success(), env.git(&["status", "--porcelain", "-uall"])));
        }
        assert_eq!(results[1], results[0], "{args:?}");
    }

    // From inside a bracketed directory.
    for args in [["add", "page.tsx"], ["add", "*.tsx"], ["add", "../[id]/page.tsx"], ["add", "../[ab]/*.tsx"]] {
        let mut results = Vec::new();
        for veyra in [false, true] {
            bracket_worktree(&env);
            run_ok(
                {
                    let mut cmd = tool(&env, veyra, &args);
                    cmd.current_dir(env.repo.join("src").join("[id]"));
                    cmd
                },
                &format!("{args:?} in src/[id] (veyra: {veyra})"),
            );
            results.push(env.git(&["status", "--porcelain", "-uall"]));
        }
        assert_eq!(results[1], results[0], "{args:?} in src/[id]");
    }

    // An absolute path.
    bracket_worktree(&env);
    env.ok(&["add", env.repo.join("src").join("[id]").to_str().unwrap()]);
    assert_eq!(env.git(&["diff", "--cached", "--name-only"]), "src/[id]/page.tsx\n");

    // Unstaging, and the read-only commands.
    bracket_worktree(&env);
    env.git(&["add", "-A"]);
    env.ok(&["restore", "--staged", "src/[id]"]);
    assert_eq!(env.git(&["diff", "--name-only"]), "src/[id]/page.tsx\n");
    env.ok(&["reset", "new/[id]"]);
    assert_eq!(env.git(&["ls-files", "new"]), "new/a/page.tsx\nnew/b/page.tsx\nnew/i/page.tsx\n");
    for args in [["diff", "--name-only", "--", "src/[id]"], ["diff", "--name-only", "--", "src/[ab]/page.tsx"]] {
        bracket_worktree(&env);
        assert_eq!(env.ok(&args), env.git(&args), "{args:?}");
    }
    assert_eq!(env.ok(&["grep", "-l", "edited", "--", "src/[id]"]), "src/[id]/page.tsx\n");
    bracket_worktree(&env);
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

/// Paths Veyra finds itself (here: every tracked change) are names, never wildcards.
#[test]
fn commit_a_and_add_u_stage_bracketed_paths() {
    require_git!();
    let env = bracket_env();
    // `[id]` read as a wildcard would take these untracked files along.
    env.git(&["rm", "-q", "-r", "src/i", "src/a"]);
    env.git(&["commit", "-qm", "fewer files"]);
    env.git(&["tag", "-f", "base"]);

    for args in [&["add", "-u"][..], &["commit", "-qam", "edit"][..]] {
        let mut results = Vec::new();
        for veyra in [false, true] {
            bracket_worktree(&env);
            std::fs::remove_dir_all(env.repo.join("src/b")).unwrap();
            run_ok(tool(&env, veyra, args), &format!("{args:?} (veyra: {veyra})"));
            results.push((env.git(&["status", "--porcelain", "-uall"]), env.git(&["rev-parse", "HEAD^{tree}"])));
        }
        assert_eq!(results[1], results[0], "{args:?}");
        assert!(results[1].0.contains("?? src/i/page.tsx"), "untracked files stay untracked: {}", results[1].0);
    }
}

#[test]
fn ignored_bracketed_paths_are_refused_unless_forced() {
    require_git!();
    let env = bracket_env();
    let ignore = || {
        bracket_worktree(&env);
        std::fs::remove_dir_all(env.repo.join("new/i")).unwrap();
        env.write(".git/info/exclude", "/new/\\[id\\]/\n");
    };
    for path in ["new/[id]/page.tsx", "new/[id]"] {
        ignore();
        env.veyra(&["add", path])
            .assert()
            .failure()
            .stderr(predicate::str::contains("are ignored by .gitignore").and(predicate::str::contains(path)));
        assert_eq!(env.git(&["diff", "--cached", "--name-only"]), "", "{path}");
    }
    // Forced, also when the name matches another file as a wildcard.
    for sibling in [false, true] {
        let mut results = Vec::new();
        for veyra in [false, true] {
            ignore();
            if sibling {
                env.write("new/i/page.tsx", "new\n");
            }
            run_ok(tool(&env, veyra, &["add", "-f", "new/[id]/page.tsx"]), "add -f");
            results.push(env.git(&["diff", "--cached", "--name-only"]));
        }
        assert_eq!(results[1], results[0], "sibling: {sibling}");
        assert!(results[1].contains("new/[id]/page.tsx"), "{}", results[1]);
    }
}

#[test]
fn an_ignored_file_named_twice_is_added_once() {
    require_git!();
    let env = Env::new();
    env.commit_file("a.txt", "a\n", "c1");
    env.write(".git/info/exclude", "*.log\n");
    for (name, other) in [("x.log", "./x.log"), ("[x].log", "./[x].log")] {
        env.write(name, "log\n");
        env.ok(&["add", "-f", name, other, name]);
    }
    assert_eq!(env.git(&["ls-files"]), "[x].log\na.txt\nx.log\n");
    env.ok(&["commit", "-m", "logs"]);
    env.assert_git_clean_and_valid();
}

/// Every file in `dir` (without `.git`) with its exact bytes, line endings visible.
fn exact_files(dir: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut std::collections::BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() == ".git" {
                continue;
            }
            let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if path.is_symlink() {
                // Links are not followed, but whether one leads to a directory is part of it: on
                // Windows that depends on how it was made.
                let target = std::fs::read_link(&path).unwrap().to_string_lossy().into_owned();
                out.insert(name, format!("link to {target}{}", if path.is_dir() { " (directory)" } else { "" }));
            } else if path.is_dir() {
                walk(root, &path, out);
            } else {
                let bytes = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
                out.insert(name, bytes.replace('\r', "<CR>"));
            }
        }
    }
    let mut out = Default::default();
    walk(dir, dir, &mut out);
    out
}

/// A repository with `core.autocrlf=true` whose branches differ in their `.gitattributes`:
/// - `main`: none, `side`: none, plus a file
/// - `feat`: adds a root `.gitattributes` together with the files it governs
/// - `changed`: on top of `feat`, different rules (and changed files)
/// - `removed`: on top of `feat`, `.gitattributes` deleted (and a changed file)
/// - `nested`: `sub/.gitattributes` governing `sub/` only
fn attributes_env() -> Env {
    let env = Env::new();
    env.git(&["config", "core.autocrlf", "true"]);
    let commit = |msg: &str| {
        env.git(&["-c", "core.safecrlf=false", "add", "-A"]);
        env.git(&["commit", "-qm", msg]);
    };
    env.write("sub/s.txt", "s1\ns2\n");
    env.write("other/o.txt", "o1\no2\n");
    commit("base");
    env.git(&["switch", "-qc", "side"]);
    env.write("side.txt", "a\nb\n");
    commit("side");
    env.git(&["switch", "-qc", "feat", "main"]);
    env.write(".gitattributes", "gen/** text eol=lf\n");
    env.write("gen/a.txt", "one\ntwo\n");
    env.write("plain.txt", "x\ny\n");
    commit("feat");
    env.git(&["switch", "-qc", "changed"]);
    env.write(".gitattributes", "gen/** text eol=crlf\n*.txt text eol=lf\n");
    env.write("gen/a.txt", "one\ntwo\nthree\n");
    env.write("plain.txt", "x\ny\nz\n");
    env.write("new.txt", "n\nm\n");
    commit("changed");
    env.git(&["switch", "-qc", "removed", "feat"]);
    env.git(&["rm", "-q", ".gitattributes"]);
    env.write("gen/a.txt", "one\nTWO\n");
    commit("removed");
    env.git(&["switch", "-qc", "nested", "main"]);
    env.write("sub/.gitattributes", "*.txt text eol=lf\n");
    env.write("sub/deep/d.txt", "d\ne\n");
    env.write("sub/s.txt", "s1\nS2\n");
    env.write("other/o.txt", "o1\nO2\n");
    commit("nested");
    env.git(&["switch", "-q", "main"]);
    env
}

/// Check out a new branch `work` at `from`, with every file written afresh by Git: a file that is
/// the same in two branches isn't rewritten between them, so it can keep earlier line endings.
fn fresh_work_branch(env: &Env, from: &str) {
    env.git(&["reset", "-q", "--hard"]); // also ends a `revert --no-commit`
    env.git(&["switch", "-q", "-f", "--detach", from]);
    env.git(&["clean", "-qfdx"]);
    env.git(&["rm", "-rqf", "."]);
    env.git(&["reset", "-q", "--hard"]);
    env.git(&["switch", "-q", "-C", "work"]);
}

/// One command that writes the working tree, run on a branch by Git and by Veyra.
struct Checkout {
    from: &'static str,
    /// Uncommitted files written before the command runs.
    edits: &'static [(&'static str, &'static str)],
    /// Run by Git in both cases, after `edits`.
    before: &'static [&'static [&'static str]],
    /// Git's spelling; `sparse-checkout` is `sparse` in Veyra.
    command: &'static [&'static str],
}

/// Run `case` with Git and with Veyra from the same state; both must leave the same bytes in
/// every file and the same `git status`.
fn assert_writes_the_files_git_writes(env: &Env, case: &Checkout) {
    let mut results = Vec::new();
    for veyra in [false, true] {
        fresh_work_branch(env, case.from);
        for (path, content) in case.edits {
            env.write(path, content);
        }
        for args in case.before {
            env.git(args);
        }
        let mut command = case.command.to_vec();
        if veyra && command[0] == "sparse-checkout" {
            command[0] = "sparse";
        }
        run_ok(tool(env, veyra, &command), &format!("{:?} on {} (veyra: {veyra})", case.command, case.from));
        results.push((exact_files(&env.repo), env.git(&["status", "--porcelain"])));
    }
    assert_eq!(
        results[1], results[0],
        "left: veyra, right: git, for {:?} on {} with {:?}",
        case.command, case.from, case.edits
    );
}

#[test]
fn checkout_uses_the_attributes_of_the_tree_being_checked_out() {
    require_git!();
    let env = attributes_env();
    let cases: &[(&str, &[&str])] = &[
        // `.gitattributes` arrives together with the files it governs …
        ("main", &["switch", "feat"]),
        ("main", &["switch", "--detach", "feat"]),
        ("main", &["checkout", "feat"]),
        ("main", &["merge", "--ff-only", "feat"]),
        ("side", &["merge", "-m", "true merge", "feat"]),
        ("main", &["reset", "--hard", "feat"]),
        ("side", &["cherry-pick", "feat"]),
        ("removed", &["revert", "--no-commit", "HEAD"]),
        ("feat", &["rebase", "side"]),
        ("side", &["rebase", "feat"]),
        // … changes between the branches …
        ("feat", &["switch", "changed"]),
        ("changed", &["switch", "feat"]),
        ("feat", &["reset", "--hard", "changed"]),
        ("changed", &["rebase", "side"]),
        // … goes away …
        ("feat", &["switch", "removed"]),
        ("feat", &["merge", "--ff-only", "removed"]),
        ("feat", &["switch", "side"]),
        // … or sits in a subdirectory.
        ("main", &["switch", "nested"]),
        ("nested", &["switch", "main"]),
        ("side", &["merge", "-m", "true merge", "nested"]),
        ("main", &["reset", "--hard", "nested"]),
    ];
    for (from, command) in cases {
        assert_writes_the_files_git_writes(&env, &Checkout { from, edits: &[], before: &[], command });
    }
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

#[test]
fn uncommitted_attributes_matter_to_a_checkout_as_much_as_in_git() {
    require_git!();
    let env = attributes_env();
    const LF_EVERYWHERE: (&str, &str) = (".gitattributes", "*.txt text eol=lf\n");
    const DIRTY: (&str, &str) = (".gitattributes", "gen/** text eol=crlf\n");
    const STASH: &[&[&str]] = &[&["add", "-A"], &["-c", "core.safecrlf=false", "stash", "-q"]];
    let cases = [
        // An untracked `.gitattributes` is a fall-back where the checked-out state has none.
        Checkout { from: "main", edits: &[LF_EVERYWHERE], before: &[], command: &["switch", "side"] },
        // A changed or deleted one is not consulted: the index's is.
        Checkout { from: "feat", edits: &[DIRTY, ("gen/a.txt", "z\n")], before: &[], command: &["reset", "--hard"] },
        Checkout { from: "feat", edits: &[DIRTY, ("gen/a.txt", "z\n")], before: &[], command: &["stash"] },
        // A stash that holds both the attributes and files they govern.
        Checkout {
            from: "main",
            edits: &[LF_EVERYWHERE, ("gen/a.txt", "1\n2\n"), ("sub/s.txt", "s\ns\n")],
            before: STASH,
            command: &["stash", "pop"],
        },
        Checkout {
            from: "main",
            edits: &[LF_EVERYWHERE, ("gen/a.txt", "1\n2\n")],
            before: &[&["stash", "-q", "-u"]],
            command: &["stash", "pop"],
        },
        // `restore` follows the files on disk, as they are once it is done, then the index.
        Checkout { from: "main", edits: &[], before: &[], command: &["restore", "--source=feat", "."] },
        Checkout { from: "main", edits: &[], before: &[], command: &["restore", "--source=nested", "."] },
        Checkout { from: "feat", edits: &[], before: &[], command: &["restore", "--source=changed", "."] },
        Checkout {
            from: "feat",
            edits: &[],
            before: &[],
            command: &["restore", "--source=changed", "gen/a.txt", "plain.txt"],
        },
        Checkout { from: "feat", edits: &[], before: &[], command: &["restore", "--source=removed", "."] },
        Checkout { from: "feat", edits: &[DIRTY, ("gen/a.txt", "z\n")], before: &[], command: &["restore", "."] },
        Checkout {
            from: "feat",
            edits: &[DIRTY, ("gen/a.txt", "z\n")],
            before: &[],
            command: &["restore", "gen/a.txt"],
        },
        Checkout {
            from: "feat",
            edits: &[("gen/a.txt", "z\n")],
            before: &[&["-c", "alias.remove=!rm .gitattributes", "remove"]],
            command: &["restore", "gen/a.txt"],
        },
        // Files that come back into a sparse checkout.
        Checkout {
            from: "feat",
            edits: &[],
            before: &[&["sparse-checkout", "set", "sub"]],
            command: &["sparse-checkout", "disable"],
        },
    ];
    for case in &cases {
        assert_writes_the_files_git_writes(&env, case);
        let _ = git_cmd(&env, &["stash", "clear"]).output();
    }
}

#[test]
fn conflicted_attributes_are_read_the_way_git_reads_them() {
    require_git!();
    let env = attributes_env();
    for (name, eol) in [("ours", "lf"), ("theirs", "crlf")] {
        env.git(&["switch", "-q", "-f", "-c", name, "main"]);
        env.write(".gitattributes", &format!("gen/** text eol={eol}\n"));
        env.write(&format!("gen/{name}.txt"), "one\ntwo\n");
        env.git(&["add", "-A"]);
        env.git(&["commit", "-qm", name]);
    }
    for (from, other) in [("ours", "theirs"), ("theirs", "ours")] {
        let mut results = Vec::new();
        for veyra in [false, true] {
            fresh_work_branch(&env, from);
            let out = tool(&env, veyra, &["merge", other]).output().unwrap();
            assert!(!out.status.success(), "conflicts (veyra: {veyra})");
            let mut files = exact_files(&env.repo);
            // The conflict markers name our side by its branch in Veyra, and `HEAD` in Git.
            let attributes = files.get_mut(".gitattributes").unwrap();
            *attributes = attributes.replace("<<<<<<< work", "<<<<<<< HEAD");
            results.push((files, env.git(&["status", "--porcelain"])));
            env.git(&["merge", "--abort"]);
        }
        assert_eq!(results[1], results[0], "left: veyra, right: git, for merging {other} into {from}");
    }
}

#[test]
fn pull_clone_and_worktree_add_use_the_checked_out_attributes() {
    require_git!();
    let env = attributes_env();
    // `origin/feat` is one commit ahead of `work`.
    let origin = env.home.join("origin");
    git_in(&env, &env.home, &["clone", "-q", "--bare", env.repo.to_str().unwrap(), origin.to_str().unwrap()]);
    git_in(&env, &origin, &["config", "uploadpack.allowFilter", "true"]);
    env.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    let pull: &[&[&str]] = &[&["fetch", "-q", "origin"], &["branch", "-q", "--set-upstream-to=origin/feat", "work"]];
    assert_writes_the_files_git_writes(
        &env,
        &Checkout { from: "main", edits: &[], before: pull, command: &["pull", "--ff-only"] },
    );

    // The clones take `core.autocrlf` from the user's configuration.
    env.git(&["config", "--global", "core.autocrlf", "true"]);
    for branch in ["feat", "nested"] {
        git_in(&env, &origin, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")]);
        let expected = env.home.join(format!("git-{branch}"));
        git_in(&env, &env.home, &["clone", "-q", origin.to_str().unwrap(), expected.to_str().unwrap()]);
        let expected = exact_files(&expected);

        let cloned = env.home.join(format!("veyra-{branch}"));
        env.ok(&["clone", origin.to_str().unwrap(), cloned.to_str().unwrap()]);
        assert_eq!(exact_files(&cloned), expected, "clone of {branch}");

        // Partial and sparse clones write their files along another path.
        let url = format!("file://{}", origin.to_string_lossy().replace('\\', "/"));
        let partial = env.home.join(format!("partial-{branch}"));
        env.ok(&["clone", "--filter=blob:none", &url, partial.to_str().unwrap()]);
        assert_eq!(exact_files(&partial), expected, "partial clone of {branch}");
        let governed = if branch == "feat" { "gen" } else { "sub" };
        let sparse = env.home.join(format!("sparse-{branch}"));
        env.ok(&["clone", "--sparse", governed, &url, sparse.to_str().unwrap()]);
        let mut in_scope = expected.clone();
        in_scope.retain(|path, _| !path.contains('/') || path.starts_with(governed));
        assert_eq!(exact_files(&sparse), in_scope, "sparse clone of {branch}");

        let linked = env.home.join(format!("linked-{branch}"));
        env.ok(&["worktree", "add", linked.to_str().unwrap(), branch]);
        assert_eq!(exact_files(&linked), expected, "worktree add of {branch}");
    }
}

#[test]
fn undo_and_checkpoint_restore_bring_back_the_exact_line_endings() {
    require_git!();
    let env = attributes_env();
    // Undo and redo across every kind of `.gitattributes` change.
    for (from, command) in [
        ("main", &["switch", "feat"] as &[&str]),
        ("feat", &["switch", "changed"]),
        ("changed", &["switch", "feat"]),
        ("feat", &["switch", "removed"]),
        ("removed", &["switch", "feat"]),
        ("main", &["switch", "nested"]),
        ("nested", &["switch", "main"]),
        ("feat", &["reset", "--hard", "changed"]),
        ("main", &["merge", "--ff-only", "feat"]),
    ] {
        fresh_work_branch(&env, from);
        let before = exact_files(&env.repo);
        env.ok(command);
        let after = exact_files(&env.repo);
        assert_ne!(after, before);
        env.ok(&["undo"]);
        assert_eq!(exact_files(&env.repo), before, "undo {command:?} on {from}");
        assert_eq!(env.git(&["status", "--porcelain"]), "", "undo {command:?} on {from}");
        env.ok(&["redo"]);
        assert_eq!(exact_files(&env.repo), after, "redo {command:?} on {from}");
        assert_eq!(env.git(&["status", "--porcelain"]), "", "redo {command:?} on {from}");
    }

    // Uncommitted attributes, and files written under them, that a reset throws away.
    fresh_work_branch(&env, "feat");
    env.write(".gitattributes", "gen/** text eol=crlf\r\nnotes/** text eol=lf\r\n");
    env.write("gen/a.txt", "my\r\nedit\r\n");
    env.write("notes/n.txt", "unix\nnotes\n");
    let before = exact_files(&env.repo);
    env.ok(&["reset", "--hard"]);
    assert_eq!(env.read("gen/a.txt").as_deref(), Some("one\ntwo\n"));
    env.ok(&["undo"]);
    assert_eq!(exact_files(&env.repo), before);

    // Attributes deleted from disk but still in the index governed the files, too.
    fresh_work_branch(&env, "feat");
    std::fs::remove_file(env.repo.join(".gitattributes")).unwrap();
    env.write("gen/a.txt", "unix\nedit\n");
    let before = exact_files(&env.repo);
    env.ok(&["reset", "--hard", "main"]);
    env.ok(&["undo"]);
    assert_eq!(exact_files(&env.repo), before);

    // One file from a checkpoint, taken when there were other attributes (or none) than now.
    fresh_work_branch(&env, "main");
    env.write("other/o.txt", "dos\r\nedit\r\n");
    env.ok(&["checkpoint", "-m", "before the damage"]);
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let id = list[0]["id"].as_str().unwrap().to_owned();
    env.write(".gitattributes", "* text eol=lf\n");
    env.write("other/o.txt", "ruined\n");
    env.ok(&["checkpoint", "restore", &id, "other/o.txt"]);
    assert_eq!(env.read("other/o.txt").as_deref(), Some("dos\r\nedit\r\n"));
    assert_eq!(env.read(".gitattributes").as_deref(), Some("* text eol=lf\n"), "only the named file is restored");
}

/// Tracked: `d/e/f`, `d/e/g`, `d/h`, `k` and `sub/s` in `base`; `gone` is a commit later, without
/// `d`. `ROOT` in the arguments stands for the repository's directory.
fn missing_parents_env() -> Env {
    let env = Env::new();
    for path in ["d/e/f", "d/e/g", "d/h", "k", "sub/s"] {
        env.write(path, &format!("{path}\n"));
    }
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "base"]);
    env.git(&["tag", "base"]);
    env.git(&["switch", "-qc", "gone"]);
    env.git(&["rm", "-qr", "d"]);
    env.git(&["commit", "-qm", "gone"]);
    env.git(&["switch", "-q", "main"]);
    env
}

/// Run `args` with Git and with Veyra in `dir`, each time after `setup`, and check that both give
/// the same success, output of `git status` and files (and output, if `args` is a `diff`).
fn assert_same_as_git(env: &Env, dir: &str, args: &[&str], setup: &dyn Fn(&Env)) {
    let root = env.repo.to_str().unwrap();
    let results = [false, true].map(|veyra| {
        env.git(&["reset", "-q", "--hard"]);
        env.git(&["clean", "-qfdx"]);
        env.git(&["switch", "-q", "main"]);
        setup(env);
        // `veyra reset` and `veyra clean` have no -q.
        let without_q = veyra && args[0] != "rm";
        let args: Vec<String> =
            args.iter().filter(|a| !(without_q && **a == "-q")).map(|a| a.replace("ROOT", root)).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = tool(env, veyra, &args).current_dir(env.repo.join(dir)).output().unwrap();
        let stdout = if args[0] == "diff" { String::from_utf8(out.stdout).unwrap() } else { String::new() };
        let status = env.git(&["status", "--porcelain", "-uall"]);
        (
            out.status.success(),
            status,
            exact_files(&env.repo),
            stdout,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    });
    let [git, veyra] = &results;
    assert_eq!(
        (veyra.0, &veyra.1, &veyra.2, &veyra.3),
        (git.0, &git.1, &git.2, &git.3),
        "left: veyra, right: git, for {args:?} in {dir:?}\nveyra said: {}\ngit said: {}",
        veyra.4,
        git.4
    );
}

/// A path keeps its meaning when the directories it is in no longer exist, however it is spelled.
#[test]
fn paths_in_deleted_directories_work_like_in_git() {
    require_git!();
    let env = missing_parents_env();
    let deleted = |env: &Env| std::fs::remove_dir_all(env.repo.join("d")).unwrap();
    let staged = |env: &Env| drop(env.git(&["rm", "-rq", "d"]));
    let gone = |env: &Env| drop(env.git(&["switch", "-q", "gone"]));
    let spellings = [
        ("", "d/e/f"),
        ("", "./d/e/f"),
        ("", "sub/../d/x/../e/f"),
        ("", "d/e"),
        ("", "d/e/"),
        ("", "d/e/*"),
        ("", "ROOT/d/e/f"),
        ("sub", "../d/e/f"),
        ("sub", "ROOT/d/e"),
    ];
    for (dir, path) in spellings {
        assert_same_as_git(&env, dir, &["add", path], &deleted);
        assert_same_as_git(&env, dir, &["restore", "--source=HEAD~1", path], &gone);
    }
    for (dir, path) in [("", "d/e/f"), ("sub", "../d/e")] {
        assert_same_as_git(&env, dir, &["restore", path], &deleted);
        assert_same_as_git(&env, dir, &["checkout", "--", path], &deleted);
        assert_same_as_git(&env, dir, &["rm", "-q", "-r", "--cached", path], &deleted);
        assert_same_as_git(&env, dir, &["diff", "--name-only", "--", path], &deleted);
        assert_same_as_git(&env, dir, &["diff", "--cached", "--name-only", "--", path], &staged);
        assert_same_as_git(&env, dir, &["restore", "--staged", path], &staged);
        assert_same_as_git(&env, dir, &["reset", "-q", "--", path], &staged);
        assert_same_as_git(&env, dir, &["restore", "--source=HEAD~1", "--staged", path], &gone);
    }
    // Without `--`, and with Veyra's `-C` (here relative, like the paths).
    assert_same_as_git(&env, "", &["checkout", "d/e/f"], &deleted);
    assert_same_as_git(&env, "", &["-C", ".", "add", "d/e/f"], &deleted);
    assert_same_as_git(&env, "", &["-C", "sub", "restore", "../d/e/f"], &deleted);
    // A file in the place of one of the directories.
    let replaced = |env: &Env| {
        std::fs::remove_dir_all(env.repo.join("d")).unwrap();
        env.write("d", "now a file\n");
    };
    assert_same_as_git(&env, "", &["rm", "-q", "--cached", "d/e/f"], &replaced);
    env.git(&["fsck", "--strict", "--no-dangling"]);

    // Commands Git has no counterpart for, or that need no file on disk.
    env.git(&["reset", "-q", "--hard", "base"]);
    env.ok(&["checkpoint", "-m", "all there"]);
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let id = list[0]["id"].as_str().unwrap().to_owned();
    deleted(&env);
    assert!(env.ok(&["blame", "d/e/f"]).contains("d/e/f"));
    env.ok(&["checkpoint", "restore", &id, "d/e/f"]);
    assert_eq!(env.git(&["status", "--porcelain"]), " D d/e/g\n D d/h\n");
    // A restore can be undone, and leaves no directory behind that wasn't there.
    deleted(&env);
    env.ok(&["restore", "d/e/f"]);
    assert_eq!(env.read("d/e/f").as_deref(), Some("d/e/f\n"));
    env.ok(&["undo"]);
    assert!(!env.repo.join("d").exists());
}

/// Make `link` a link to the directory `target` (a junction on Windows, which needs no privilege).
fn link_dir(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap().status.success());
}

/// The other side of it: missing directories don't make a path outside the repository look as if
/// it were inside.
#[test]
fn paths_outside_the_repository_are_refused_also_if_missing() {
    require_git!();
    let env = missing_parents_env();
    let outside = env.home.join("outside");
    std::fs::create_dir_all(outside.join("dir")).unwrap();
    link_dir(&outside, &env.repo.join("link"));
    let dangling = env.home.join("dangling");
    std::fs::create_dir_all(&dangling).unwrap();
    link_dir(&dangling, &env.repo.join("broken"));
    std::fs::remove_dir(&dangling).unwrap();
    let before = env.git(&["status", "--porcelain"]);

    let home = env.home.to_str().unwrap();
    let sibling = format!("{}-other/d/e/f", env.repo.to_str().unwrap());
    let absolute = format!("{home}/missing/tools/x");
    for (dir, path) in [
        ("", "../missing/tools/x"),
        ("", "../x"),
        ("", "d/../../missing/tools/x"),
        ("", "missing/../../tools/x"),
        ("sub", "../../missing/tools/x"),
        ("", &absolute),
        ("", &sibling),
        ("", "link/x"),
        ("", "link/dir/x"),
        ("", "link/missing/tools/x"),
        ("sub", "../link/missing/tools/x"),
        ("", "broken/x"),
        ("", "broken/missing/tools/x"),
    ] {
        for command in [&["add"] as &[&str], &["restore"], &["checkout", "--"], &["rm", "--cached"], &["mv", "k"]] {
            let args = [command, &[path]].concat();
            let out = env.veyra(&args).current_dir(env.repo.join(dir)).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?} in {dir:?}");
            let why = if path.starts_with("broken") { "through a broken link" } else { "outside the repository" };
            assert!(err.contains(why), "{args:?} in {dir:?}: {err}");
            assert!(err.contains(path) && !err.contains(r"\\?\"), "{args:?} in {dir:?}: {err}");
        }
    }
    // `-C .` makes the paths relative to a relative directory.
    env.veyra(&["-C", ".", "add", "../k"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("outside the repository"));
    assert_eq!(env.git(&["status", "--porcelain"]), before);
    assert_eq!(exact_files(&outside), Default::default());
    assert!(!dangling.exists());
}

/// Make a symbolic link to `target` (with `/`, relative to where the link is), as Git makes it.
#[cfg(unix)]
fn symlink(target: &str, link: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &str, link: &std::path::Path) -> std::io::Result<()> {
    let to_directory = link.parent().unwrap().join(target).is_dir();
    let target = target.replace('/', "\\");
    if to_directory {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

fn unlink(link: &std::path::Path) {
    assert!(link.is_symlink());
    std::fs::remove_file(link).or_else(|_| std::fs::remove_dir(link)).unwrap(); // Windows: like directories
}

/// The links [`links_env`] works with, with what they lead to: a file, a directory, nothing, and a
/// file and a directory outside the repository.
const LINKS: [(&str, &str); 5] = [
    ("to-file", "f"),
    ("to-dir", "dir"),
    ("broken", "no/where"),
    ("to-outside-file", "../home/outside/f"),
    ("to-outside-dir", "../home/outside/dir"),
];

fn make_links(env: &Env) {
    for (link, target) in LINKS {
        symlink(target, &env.repo.join(link)).unwrap();
    }
}

/// Tracked: `f`, `dir/x` and `sub/s` in `main`; the branch `links` adds [`LINKS`]. `None` if this
/// machine doesn't allow symbolic links (Windows without developer mode).
fn links_env() -> Option<Env> {
    let env = Env::new();
    if symlink("nowhere", &env.home.join("probe")).is_err() {
        eprintln!("skipping: symbolic links are not permitted here");
        return None;
    }
    env.git(&["config", "core.symlinks", "true"]);
    std::fs::create_dir_all(env.home.join("outside/dir")).unwrap();
    std::fs::write(env.home.join("outside/f"), "outside f\n").unwrap();
    std::fs::write(env.home.join("outside/dir/x"), "outside x\n").unwrap();
    for path in ["f", "dir/x", "sub/s"] {
        env.write(path, &format!("{path}\n"));
    }
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "base"]);
    env.git(&["switch", "-qc", "links"]);
    make_links(&env);
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "links"]);
    env.git(&["switch", "-q", "main"]);
    Some(env)
}

/// A symbolic link named on the command line is the link, wherever it leads: Git tracks links, it
/// doesn't follow them.
#[test]
fn naming_a_symbolic_link_acts_on_the_link_like_in_git() {
    require_git!();
    let Some(env) = links_env() else { return };
    let outside = exact_files(&env.home.join("outside"));
    let new = |env: &Env| make_links(env);
    let tracked = |env: &Env| drop(env.git(&["switch", "-q", "links"]));
    let deleted = |env: &Env| {
        tracked(env);
        for (link, _) in LINKS {
            unlink(&env.repo.join(link));
        }
    };
    let changed = |env: &Env| {
        deleted(env);
        for (link, _) in LINKS {
            symlink("./sub", &env.repo.join(link)).unwrap();
        }
    };
    let staged = |env: &Env| {
        new(env);
        env.git(&["add", "-A"]);
    };
    let ignored = |env: &Env| {
        new(env);
        env.write(".gitignore", "to-*\nbroken\n");
    };
    for (i, (link, _)) in LINKS.into_iter().enumerate() {
        for (dir, path) in
            [("", "NAME"), ("", "./sub/../NAME"), ("sub", "../NAME"), ("", "ROOT/NAME"), ("sub", "ROOT/NAME")]
        {
            let path = path.replace("NAME", link);
            assert_same_as_git(&env, dir, &["add", &path], &new);
            assert_same_as_git(&env, dir, &["restore", &path], &changed);
        }
        let up = format!("../{link}");
        let (dir, path) = if i % 2 == 0 { ("", link) } else { ("sub", up.as_str()) };
        assert_same_as_git(&env, dir, &["add", path], &changed);
        assert_same_as_git(&env, dir, &["add", path], &deleted);
        assert_same_as_git(&env, dir, &["add", path], &ignored);
        assert_same_as_git(&env, dir, &["add", "-f", path], &ignored);
        assert_same_as_git(&env, dir, &["restore", path], &deleted);
        assert_same_as_git(&env, dir, &["restore", "--source=links", path], &staged);
        assert_same_as_git(&env, dir, &["restore", "--staged", path], &staged);
        assert_same_as_git(&env, dir, &["checkout", "--", path], &changed);
        assert_same_as_git(&env, dir, &["checkout", path], &changed);
        assert_same_as_git(&env, dir, &["reset", "-q", "--", path], &staged);
        assert_same_as_git(&env, dir, &["diff", "--", path], &changed);
        assert_same_as_git(&env, dir, &["diff", "--cached", "--", path], &staged);
        assert_same_as_git(&env, dir, &["rm", "-q", path], &tracked);
        assert_same_as_git(&env, dir, &["rm", "-q", path], &changed);
        assert_same_as_git(&env, dir, &["rm", "-q", "--cached", path], &tracked);
        assert_same_as_git(&env, dir, &["clean", "-q", "-f", "--", path], &new);
        assert_same_as_git(&env, "", &["mv", link, "moved"], &tracked);
        assert_same_as_git(&env, "", &["mv", &format!("{link}/"), "moved"], &tracked);
        assert_same_as_git(&env, "sub", &["mv", &up, "."], &tracked);
        // A link in the way is one thing that exists, never a directory to move into.
        assert_same_as_git(&env, "", &["mv", "f", link], &tracked);
        assert_same_as_git(&env, "", &["mv", "-f", "f", link], &tracked);
        assert_same_as_git(&env, "", &["mv", "-f", "f", link], &new);
    }
    assert_same_as_git(&env, "", &["mv", "-f", "to-dir", "to-outside-dir"], &tracked);
    // A link with a wildcard in its name, and links a wildcard selects.
    let odd = |env: &Env| {
        new(env);
        symlink("../home/outside/dir", &env.repo.join("[id]")).unwrap();
    };
    for pattern in ["[id]", "ROOT/[id]", "to-*", "ROOT/to-*"] {
        assert_same_as_git(&env, "", &["add", pattern], &odd);
    }
    env.git(&["fsck", "--strict", "--no-dangling"]);
    assert_eq!(exact_files(&env.home.join("outside")), outside);

    // Commands without a counterpart in Git: the same, and a deleted link can be brought back.
    env.git(&["reset", "-q", "--hard"]);
    env.git(&["clean", "-qfdx"]);
    env.git(&["switch", "-q", "links"]);
    let before = exact_files(&env.repo);
    for (link, _) in LINKS {
        env.ok(&["rm", link]);
        assert!(!env.repo.join(link).is_symlink());
        env.ok(&["undo"]);
        assert_eq!(exact_files(&env.repo), before, "{link}");
        assert!(env.ok(&["blame", link]).contains("Test User"), "{link}");
    }
    env.assert_git_clean_and_valid();
    // Searching doesn't look into the files links lead to, nor at the links.
    for args in [
        &["grep", "outside"] as &[&str],
        &["grep", "outside", "--", "to-outside-file"],
        &["grep", "--cached", "outside"],
    ] {
        assert_eq!(git_cmd(&env, args).output().unwrap().status.code(), Some(1), "{args:?}");
        env.veyra(args).assert().code(1).stdout("");
    }
    // Hashing reads through a link, like in Git.
    for link in ["to-file", "to-outside-file"] {
        assert_eq!(env.ok(&["hash-object", link]), env.git(&["hash-object", link]), "{link}");
    }
}

/// What is below a link isn't in the repository under that name.
#[test]
fn a_path_through_a_symbolic_link_is_refused_like_in_git() {
    require_git!();
    let Some(env) = links_env() else { return };
    env.git(&["switch", "-q", "links"]);
    env.write("dir/x", "changed\n");
    env.write("dir/new", "new\n");
    let (before, status) = (exact_files(&env.repo), env.git(&["status", "--porcelain"]));
    let outside = exact_files(&env.home.join("outside"));
    let absolute = format!("{}/to-dir/x", env.repo.to_str().unwrap());
    for (dir, path, why) in [
        ("", "to-dir/x", "beyond a symbolic link"),
        ("", "to-dir/new", "beyond a symbolic link"),
        ("", "to-dir/missing/x", "beyond a symbolic link"),
        ("", "to-dir/", "beyond a symbolic link"),
        ("sub", "../to-dir/x", "beyond a symbolic link"),
        ("", &absolute, "beyond a symbolic link"),
        ("", "to-outside-dir/x", "outside the repository"),
        ("", "to-outside-dir/", "outside the repository"),
        ("", "to-outside-dir/missing/x", "outside the repository"),
        ("", "broken/x", "through a broken link"),
    ] {
        for command in [
            &["add"] as &[&str],
            &["restore"],
            &["checkout", "--"],
            &["rm", "--cached", "-r"],
            &["restore", "--staged"],
            &["diff", "--"],
            &["mv", "f"],
        ] {
            let args = [command, &[path]].concat();
            let out = env.veyra(&args).current_dir(env.repo.join(dir)).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success() && err.contains(why), "{args:?} in {dir:?}: {err}");
            assert_eq!(env.git(&["status", "--porcelain"]), status, "{args:?} in {dir:?}");
        }
        if command_fails_in_git(&env, dir, path) {
            continue;
        }
        panic!("git add accepts {path}");
    }
    assert_eq!(exact_files(&env.repo), before);
    assert_eq!(exact_files(&env.home.join("outside")), outside);

    // The current directory may be reached through one: it is the directory that counts.
    let through = |env: &Env| {
        env.git(&["switch", "-q", "links"]);
        env.write("dir/x", "changed\n");
        env.write("dir/new", "new\n");
        symlink("../dir", &env.repo.join("sub/up")).unwrap();
        env.write("new", "the parent of dir\n");
        env.write("sub/new", "the parent of the link\n");
    };
    assert_same_as_git(&env, "to-dir", &["add", "x"], &through);
    assert_same_as_git(&env, "to-dir", &["add", "."], &through);
    assert_same_as_git(&env, "", &["-C", "sub/up", "add", "../new"], &through);
}

fn command_fails_in_git(env: &Env, dir: &str, path: &str) -> bool {
    !git_cmd(env, &["add", path]).current_dir(env.repo.join(dir)).output().unwrap().status.success()
}

/// The way to the repository may lead through a link: only what is in it counts.
#[test]
fn a_repository_reached_through_a_link_works_like_any_other() {
    require_git!();
    let Some(env) = links_env() else { return };
    let alias = env.home.join("alias");
    link_dir(&env.repo, &alias);
    for (link, _) in LINKS {
        for (dir, path) in
            [("", link.to_owned()), ("sub", format!("../{link}")), ("", format!("{}/{link}", alias.display()))]
        {
            env.git(&["reset", "-q", "--hard"]);
            env.git(&["clean", "-qfdx"]);
            make_links(&env);
            env.veyra(&["add", &path]).current_dir(alias.join(dir)).assert().success();
            let staged = env.git(&["diff", "--cached", "--name-status"]);
            assert_eq!(staged, format!("A\t{link}\n"), "{path} in {dir:?}");
            assert_eq!(env.git(&["diff", "--name-only"]), "", "{path} in {dir:?}: not what is on disk");
        }
    }
    let below = format!("{}/to-dir/x", alias.display());
    env.veyra(&["add", &below]).assert().failure().stderr(predicate::str::contains("beyond a symbolic link"));
}

/// Tracked files whose directory was replaced by a link are gone. The files the link leads to are
/// not theirs, so nothing may read, change or delete them.
#[test]
fn files_beyond_a_link_in_the_place_of_a_directory_are_left_alone() {
    require_git!();
    let Some(env) = links_env() else { return };
    let outside_dir = env.home.join("outside");
    let outside = exact_files(&outside_dir);
    env.git(&["switch", "-qc", "without"]);
    env.git(&["rm", "-rq", "dir"]);
    env.git(&["commit", "-qm", "without dir"]);
    env.git(&["switch", "-q", "main"]);
    let replaced = |env: &Env| {
        std::fs::remove_dir_all(env.repo.join("dir")).unwrap();
        symlink("../home/outside/dir", &env.repo.join("dir")).unwrap();
    };
    for args in [
        &["add", "dir"] as &[&str],
        &["add", "."],
        &["add", "-u"],
        &["rm", "-q", "-r", "--cached", "dir"],
        &["rm", "-q", "-r", "dir"],
        &["restore", "dir"],
        &["restore", "."],
        &["diff", "--", "dir"],
        &["mv", "dir", "moved"],
    ] {
        assert_same_as_git(&env, "", args, &replaced);
        assert_eq!(exact_files(&outside_dir), outside, "{args:?}");
    }
    for args in [&["rm", "-rf", "dir"] as &[&str], &["reset", "--hard", "without"], &["reset", "--hard"]] {
        env.git(&["reset", "-q", "--hard"]);
        env.git(&["clean", "-qfdx"]);
        replaced(&env);
        let before = (exact_files(&env.repo), env.git(&["status", "--porcelain"]));
        let out = env.veyra(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(exact_files(&outside_dir), outside, "{args:?}");
        env.ok(&["undo"]);
        assert_eq!((exact_files(&env.repo), env.git(&["status", "--porcelain"])), before, "undo of {args:?}");
        assert_eq!(exact_files(&outside_dir), outside, "undo of {args:?}");
    }

    // The same for the permissions of the file a link in the place of a file leads to.
    env.git(&["reset", "-q", "--hard"]);
    env.git(&["clean", "-qfdx"]);
    let secret = outside_dir.join("f");
    let mut permissions = std::fs::metadata(&secret).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&secret, permissions.clone()).unwrap();
    std::fs::remove_file(env.repo.join("f")).unwrap();
    symlink("../home/outside/f", &env.repo.join("f")).unwrap();
    env.ok(&["restore", "f"]);
    assert_eq!(env.read("f").as_deref(), Some("f\n"));
    assert_eq!(std::fs::metadata(&secret).unwrap().permissions(), permissions);
    env.assert_git_clean_and_valid();
    // Windows can't delete read-only files, so the temporary directory would stay.
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&secret, permissions).unwrap();
}

/// Git takes a junction as a directory and tracks the files in it. Veyra takes it as a link: it must
/// not touch what is outside the repository, and not drop those files without a word either.
#[cfg(windows)]
#[test]
fn a_junction_is_a_link_that_is_not_followed_out_of_the_repository() {
    require_git!();
    let env = missing_parents_env();
    let outside = env.home.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("x"), "outside x\n").unwrap();
    link_dir(&outside, &env.repo.join("out"));
    env.git(&["add", "out"]);
    env.git(&["commit", "-qm", "out/x, as Git has it"]);
    std::fs::write(outside.join("x"), "changed\n").unwrap();
    let before = exact_files(&outside);
    for args in [
        &["add", "out"] as &[&str],
        &["restore", "out"],
        &["diff", "--", "out"],
        &["rm", "-rf", "out"],
        &["add", "out/x"],
    ] {
        // (Snapshots can't hold `out` and `out/x`, so some commands stop there.)
        let refused = predicate::str::contains("outside the repository")
            .or(predicate::str::contains("a parent directory is also a file"));
        env.veyra(args).assert().failure().stderr(refused);
        assert_eq!(exact_files(&outside), before, "{args:?}");
        assert_eq!(env.git(&["status", "--porcelain"]), " M out/x\n", "{args:?}");
    }
    // One that Git doesn't track anything in can be removed, but only the junction.
    env.git(&["rm", "-q", "-r", "--cached", "out"]);
    env.git(&["commit", "-qm", "without"]);
    env.ok(&["clean", "-f", "--", "out"]);
    assert!(!env.repo.join("out").exists());
    assert_eq!(exact_files(&outside), before);
}

/// 2001-09-09, long before any index the tests write.
fn long_ago() -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)
}

fn set_mtime(path: &std::path::Path, mtime: std::time::SystemTime) {
    std::fs::File::options().write(true).open(path).unwrap().set_modified(mtime).unwrap();
}

/// `git status` that doesn't refresh the index.
fn git_status(env: &Env) -> String {
    env.git(&["--no-optional-locks", "status", "--porcelain"])
}

impl Env {
    /// Write `content` to `path` with the modification time [`long_ago`].
    fn write_long_ago(&self, path: &str, content: &str) {
        self.write(path, content);
        set_mtime(&self.repo.join(path), long_ago());
    }

    /// Make the index as old as the files written with [`Env::write_long_ago`], so that their
    /// entries are racy: they could have been edited since, in the same tick of the clock.
    fn make_index_racy(&self) {
        set_mtime(&self.repo.join(".git/index"), long_ago());
    }
}

/// `f` was edited without changing its size or modification time, right after it was staged. Only
/// the index being no newer than `f` gives that away.
fn racily_clean_env() -> Env {
    let env = Env::new();
    // The change time can't be set, and must not give the edit away.
    env.git(&["config", "core.trustCTime", "false"]);
    for path in ["old", "staged", "gone"] {
        env.write(path, &format!("{path}\n"));
    }
    env.write_long_ago("f", "aaaa\n");
    env.write_long_ago("same", "same\n");
    env.write_long_ago("empty", "");
    env.git(&["add", "."]);
    env.git(&["commit", "-qm", "one"]);
    env.git(&["switch", "-qc", "side"]);
    env.write("onside", "side\n");
    env.git(&["add", "."]);
    env.git(&["commit", "-qm", "two"]);
    env.git(&["switch", "-q", "main"]);
    env.write("staged", "changed\n");
    env.ok(&["add", "staged"]);
    env.write("new", "new\n");
    env.make_index_racy();
    env.write_long_ago("f", "cccc\n");
    assert!(git_status(&env).contains(" M f\n"), "{}", git_status(&env));
    env
}

/// The size recorded in the index for `path`.
fn index_size(env: &Env, path: &str) -> String {
    let debug = env.git(&["ls-files", "--debug", "--", path]);
    let size = debug.lines().find_map(|l| l.trim().strip_prefix("size: ")).unwrap();
    size.split_whitespace().next().unwrap().to_owned()
}

#[test]
fn writing_the_index_does_not_hide_a_racily_clean_edit() {
    require_git!();
    let writers: &[&[&str]] = &[
        &["add", "new"],
        &["restore", "--staged", "staged"],
        &["unstage", "staged"],
        &["reset", "HEAD"],
        &["rm", "--cached", "gone"],
        &["mv", "old", "moved"],
        &["switch", "side"],
        &["merge", "side"],
        &["undo"],
    ];
    let mut hidden = Vec::new();
    for args in writers {
        let env = racily_clean_env();
        if args[0] == "merge" {
            env.git(&["reset", "-q", "staged"]);
            env.write("staged", "staged\n");
            // Git has marked the entry of `f`. Start over.
            env.write_long_ago("f", "aaaa\n");
            env.git(&["status"]);
            env.make_index_racy();
            env.write_long_ago("f", "cccc\n");
        }
        env.ok(args);
        let index_time = std::fs::metadata(env.repo.join(".git/index")).unwrap().modified().unwrap();
        assert!(index_time > long_ago(), "{args:?} should write the index");
        assert_eq!(env.read("f").as_deref(), Some("cccc\n"), "{args:?}");
        if !git_status(&env).contains(" M f\n") {
            hidden.push(format!("git status after {args:?}"));
        }
        // An unchanged racy file is not marked: a content check finds nothing to mark.
        assert_eq!(index_size(&env, "same"), "5", "{args:?}");
        assert_eq!(env.git(&["diff-files", "--name-only", "--", "same", "empty"]), "", "{args:?}");
        if !env.ok(&["status", "--short"]).lines().any(|l| l.ends_with("M f")) {
            hidden.push(format!("veyra status after {args:?}"));
        }
        env.ok(&["commit", "-a", "-m", "all"]);
        if env.git(&["show", "HEAD:f"]) != "cccc\n" {
            hidden.push(format!("commit -a after {args:?}"));
        }
        env.git(&["fsck", "--strict", "--no-dangling"]);
    }
    assert!(hidden.is_empty(), "the edit of f is hidden from:\n{}", hidden.join("\n"));
}

#[test]
fn only_racy_entries_are_read_again_when_the_index_is_written() {
    require_git!();
    let env = Env::new();
    env.git(&["config", "core.trustCTime", "false"]);
    // A clean filter shows which files are read.
    let log = env.home.join("cleaned").to_string_lossy().replace('\\', "/");
    env.git(&["config", "filter.log.clean", &format!("echo %f >> '{log}'; cat")]);
    env.git(&["config", "filter.log.smudge", "cat"]);
    env.write(".gitattributes", "*.x filter=log\n");
    env.write("settled.x", "settled\n");
    set_mtime(&env.repo.join("settled.x"), long_ago() - std::time::Duration::from_secs(100));
    env.write_long_ago("racy.x", "racy\n");
    env.git(&["add", "."]);
    env.make_index_racy();
    std::fs::remove_file(&log).unwrap();
    env.write("new", "new\n");
    env.ok(&["add", "new"]);
    let cleaned = std::fs::read_to_string(&log).unwrap();
    assert!(cleaned.contains("racy.x"), "{cleaned}");
    assert!(!cleaned.contains("settled.x"), "{cleaned}");
    // Now nothing is racy any more.
    std::fs::remove_file(&log).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    env.write("new2", "new2\n");
    env.ok(&["add", "new2"]);
    assert!(!std::path::Path::new(&log).exists(), "{:?}", std::fs::read_to_string(&log));
}

/// Git marks an entry whose edit would be hidden with the size 0. If the file is then emptied, the
/// size matches again, but it isn't clean.
#[test]
fn an_emptied_file_is_not_mistaken_for_an_entry_git_marked() {
    require_git!();
    let env = racily_clean_env();
    env.git(&["add", "new"]);
    assert_eq!(index_size(&env, "f"), "0");
    env.write_long_ago("f", "");
    assert!(git_status(&env).contains(" M f\n"), "{}", git_status(&env));
    let status = env.ok(&["status", "--short"]);
    assert!(status.lines().any(|l| l.ends_with("M f")), "{status}");
    assert!(!status.contains("empty"), "{status}");
    env.ok(&["commit", "-a", "-m", "all"]);
    assert_eq!(env.git(&["show", "HEAD:f"]), "");
    env.assert_git_clean_and_valid();
}

#[test]
fn writing_the_index_keeps_entries_that_are_not_plain_files() {
    require_git!();
    let env = racily_clean_env();
    // A submodule, and entries Git was told not to look at.
    env.git(&["init", "-q", "sub"]);
    env.git(&["-C", "sub", "commit", "-q", "--allow-empty", "-m", "sub"]);
    env.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
    env.git(&["update-index", "--assume-unchanged", "old"]);
    env.git(&["update-index", "--skip-worktree", "gone"]);
    std::fs::remove_file(env.repo.join("gone")).unwrap();
    let before = (env.git(&["ls-files", "-v"]), env.git(&["ls-files", "-s"]));
    env.make_index_racy();
    env.write_long_ago("f", "dddd\n");
    env.write("new", "new\n");
    env.ok(&["add", "new"]);
    env.git(&["rm", "-q", "--cached", "new"]);
    assert_eq!((env.git(&["ls-files", "-v"]), env.git(&["ls-files", "-s"])), before);
    assert!(git_status(&env).contains(" M f\n"), "{}", git_status(&env));
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

/// The same for a symbolic link that was replaced by one with a target of the same length.
#[cfg(unix)]
#[test]
fn writing_the_index_does_not_hide_a_racily_clean_link() {
    require_git!();
    let env = Env::new();
    env.git(&["config", "core.trustCTime", "false"]);
    // The new link has another inode.
    env.git(&["config", "core.checkStat", "minimal"]);
    let link = |target: &str| {
        let path = env.repo.join("link");
        let _ = std::fs::remove_file(&path);
        symlink(target, &path).unwrap();
        assert!(Command::new("touch").args(["-h", "-t", "200109090000.00"]).arg(&path).status().unwrap().success());
    };
    link("aaaa");
    env.git(&["add", "link"]);
    env.git(&["commit", "-qm", "one"]);
    set_mtime(&env.repo.join(".git/index"), long_ago() - std::time::Duration::from_secs(7 * 86400));
    link("cccc");
    assert_eq!(git_status(&env), " M link\n");
    env.write("new", "new\n");
    env.ok(&["add", "new"]);
    assert!(git_status(&env).contains(" M link\n"), "{}", git_status(&env));
}

/// Undo puts back an edit that wasn't staged: the index must not say that the file it just wrote is
/// what is staged. (An index much newer than the file rules out that only the time saves it.)
#[test]
fn undo_does_not_record_an_unstaged_edit_as_staged() {
    require_git!();
    let env = Env::new();
    env.commit_file("f", "aaaa\n", "one");
    env.write("f", "cccc\n");
    env.ok(&["restore", "f"]);
    // Undo writes the file in another second, so its time differs from the one in the index.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    env.ok(&["undo"]);
    assert_eq!(env.read("f").as_deref(), Some("cccc\n"));
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(1000);
    set_mtime(&env.repo.join(".git/index"), future);
    assert_eq!(git_status(&env), " M f\n");
    let status = env.ok(&["status", "--short"]);
    assert!(status.lines().any(|l| l.ends_with("M f")), "{status}");
}

/// Undo of an operation in a conflicted merge restores a saved copy of the index, which makes it
/// newer than the entries in it.
#[test]
fn undo_to_a_conflicted_index_does_not_hide_a_racily_clean_edit() {
    require_git!();
    let env = Env::new();
    env.git(&["config", "core.trustCTime", "false"]);
    env.write("c", "base\n");
    env.write_long_ago("f", "aaaa\n");
    env.git(&["add", "."]);
    env.git(&["commit", "-qm", "base"]);
    env.git(&["switch", "-qc", "side"]);
    env.commit_file("c", "side\n", "side");
    env.git(&["switch", "-q", "main"]);
    env.commit_file("c", "main\n", "main");
    env.veyra(&["merge", "side"]).assert().failure();
    env.make_index_racy();
    env.write_long_ago("f", "cccc\n");
    let before = (git_status(&env), env.git(&["ls-files", "-s"]));
    assert_eq!(before.0, "UU c\n M f\n");
    env.write("c", "resolved\n");
    env.ok(&["add", "c"]);
    env.ok(&["undo"]);
    assert_eq!((git_status(&env), env.git(&["ls-files", "-s"])), before);
}

/// [`links_env`] on the branch `links`, with a "private" file outside the repository and the tracked
/// link `secret.rs` to it. Returns the text of that file: a marker, and what the secret scan finds.
fn private_file_env() -> Option<(Env, String)> {
    let env = links_env()?;
    let private = format!("fn outside_only() {{}}\nlet t = \"ghp_{}\";\n", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    std::fs::write(env.home.join("outside/s.rs"), &private).unwrap();
    std::fs::write(env.home.join("outside/dir/x"), &private).unwrap();
    env.git(&["switch", "-q", "links"]);
    symlink("../home/outside/s.rs", &env.repo.join("secret.rs")).unwrap();
    env.git(&["add", "secret.rs"]);
    env.git(&["commit", "-qm", "a link to a private file"]);
    Some((env, private))
}

/// Everything a command says, whether it succeeds or not.
fn all_output(env: &Env, args: &[&str]) -> String {
    let out = env.veyra(args).output().unwrap();
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn security_scan_does_not_read_through_links() {
    require_git!();
    let Some((env, private)) = private_file_env() else { return };
    symlink("../home/outside/s.rs", &env.repo.join("untracked.rs")).unwrap();
    for scope in
        [&["security", "scan"] as &[&str], &["security", "scan", "--staged"], &["security", "scan", "--rev", "HEAD"]]
    {
        assert!(env.ok(scope).contains("No potential secrets found"), "{scope:?}");
    }

    // A tracked directory that is now a link, also if the link itself is ignored; and a junction.
    std::fs::write(env.repo.join(".git/info/exclude"), "/dir\n").unwrap();
    for junction in [false, true] {
        std::fs::remove_dir_all(env.repo.join("dir")).unwrap();
        if junction {
            link_dir(&env.home.join("outside").join("dir"), &env.repo.join("dir"));
        } else {
            symlink("../home/outside/dir", &env.repo.join("dir")).unwrap();
        }
        env.ok(&["security", "scan"]);
        unlink(&env.repo.join("dir"));
        env.git(&["checkout", "-q", "--", "dir"]);
    }

    // What takes the place of a link is a file, and is scanned.
    unlink(&env.repo.join("secret.rs"));
    env.write("secret.rs", &private);
    assert!(all_output(&env, &["security", "scan"]).contains("secret.rs:2"));
}

#[test]
fn intent_guards_do_not_hold_because_of_what_a_link_leads_to() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    env.ok(&["intent", "create", "--title", "t", "--guard-path", "secret.rs", "--guard-contains", "outside_only"]);
    env.ok(&["add", ".veyra"]);
    env.git(&["commit", "-qm", "intent"]);
    let verify = |scope: &[&str]| {
        let args = [&["intent", "verify", "--json"], scope].concat();
        let out = env.veyra(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let worktree = verify(&[]);
    assert_eq!(worktree["violations"].as_array().unwrap().len(), 1);
    assert_eq!(worktree, verify(&["--staged"]));
    assert_eq!(worktree, verify(&["--rev", "HEAD"]));
}

/// The text of these requests goes to an AI provider, so a cloned repository with a link in it must
/// not be able to get a private file into one.
#[test]
fn ai_requests_do_not_contain_what_links_lead_to() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    // The secret scan would also stop these requests; that isn't what is tested here.
    std::fs::write(env.home.join("outside/s.rs"), "outside_only\n").unwrap();
    std::fs::write(env.home.join("outside/dir/x"), "outside_only\n").unwrap();
    symlink("../home/outside/s.rs", &env.repo.join("untracked.rs")).unwrap();
    for path in ["secret.rs", "untracked.rs", "to-outside-dir"] {
        let said = all_output(&env, &["intent", "suggest", path, "--dry-run"]);
        assert!(!said.contains("outside_only"), "{path}: {said}");
        assert!(said.contains("symbolic links are not followed"), "{path}: {said}");
    }
    let said = env.ok(&["intent", "suggest", ".", "--dry-run"]);
    assert!(said.contains("=== f ===") && !said.contains("outside_only") && !said.contains("secret.rs"), "{said}");

    std::fs::write(env.repo.join(".git/info/exclude"), "/dir\n/untracked.rs\n").unwrap();
    env.write("f", "edited\n");
    for junction in [false, true] {
        std::fs::remove_dir_all(env.repo.join("dir")).unwrap();
        if junction {
            link_dir(&env.home.join("outside").join("dir"), &env.repo.join("dir"));
        } else {
            symlink("../home/outside/dir", &env.repo.join("dir")).unwrap();
        }
        let said = all_output(&env, &["intent", "suggest", "dir", "--dry-run"]);
        assert!(!said.contains("outside_only"), "{said}");
        for command in ["explain", "review", "risks"] {
            let said = env.ok(&["ai", command, "--dry-run"]);
            assert!(said.contains("+edited") && !said.contains("outside_only"), "{command}: {said}");
        }
        unlink(&env.repo.join("dir"));
        env.git(&["checkout", "-q", "--", "dir"]);
    }
}

#[test]
fn ai_resolve_does_not_send_what_a_conflicted_link_leads_to() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    std::fs::write(env.home.join("outside/s.rs"), "outside_only\n").unwrap();
    env.git(&["switch", "-qc", "other", "HEAD~1"]);
    symlink("f", &env.repo.join("secret.rs")).unwrap();
    env.git(&["add", "secret.rs"]);
    env.git(&["commit", "-qm", "another link"]);
    env.git(&["switch", "-q", "links"]);
    env.veyra(&["merge", "other"]).assert().failure();
    let said = all_output(&env, &["ai", "resolve", "--dry-run"]);
    assert!(!said.contains("outside_only"), "{said}");
    assert!(said.contains("resolve it by hand"), "{said}");
}

#[test]
fn policy_files_are_not_read_or_written_through_links_out_of_the_repository() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    let outside = env.home.join("outside");
    let intent = "id = \"int-out1\"\ntitle = \"outside_only\"\nkind = \"bugfix\"\ncreated = \"2026-01-01\"\n";
    std::fs::write(outside.join("intent.toml"), intent).unwrap();
    std::fs::write(outside.join("policy.toml"), "exclude_paths = [\"*\"]\n").unwrap();
    std::fs::create_dir_all(env.repo.join(".veyra/intents")).unwrap();
    symlink("../../../home/outside/intent.toml", &env.repo.join(".veyra/intents/i.toml")).unwrap();
    for name in ["secrets", "analyzers", "scopes"] {
        symlink("../../home/outside/policy.toml", &env.repo.join(format!(".veyra/{name}.toml"))).unwrap();
    }
    let before = exact_files(&outside);
    let refused = |args: &[&str]| {
        let said = all_output(&env, args);
        assert!(said.contains("leads outside the repository"), "{args:?}: {said}");
        assert!(!said.contains("outside_only"), "{args:?}: {said}");
        assert_eq!(exact_files(&outside), before, "{args:?}");
    };
    refused(&["intent", "list"]);
    refused(&["intent", "suggest", "f", "--dry-run"]);
    refused(&["security", "scan"]);
    refused(&["security", "allow", "0123456789abcdef"]);
    refused(&["analyze"]);
    refused(&["sparse", "set", "--scope", "x"]);
    std::fs::remove_dir_all(env.repo.join(".veyra")).unwrap();
    symlink("../home/outside/dir", &env.repo.join(".veyra")).unwrap();
    refused(&["intent", "create", "--title", "t"]);
    refused(&["security", "allow", "0123456789abcdef"]);
    unlink(&env.repo.join(".veyra"));

    // A link to a file in the repository still works.
    env.write("shared.toml", "exclude_paths = [\"leak.rs\"]\n");
    env.write("leak.rs", &format!("ghp_{}\n", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"));
    env.veyra(&["security", "scan"]).assert().failure();
    std::fs::create_dir(env.repo.join(".veyra")).unwrap();
    symlink("../shared.toml", &env.repo.join(".veyra/secrets.toml")).unwrap();
    env.ok(&["security", "scan"]);
}

#[test]
fn apply_takes_a_link_as_its_target_text() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    let patch = |path: &str, old: &str| {
        let text = format!("--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,1 @@\n-{old}\n+changed\n");
        std::fs::write(env.home.join("p.patch"), text).unwrap();
    };
    std::fs::write(env.home.join("outside/s.rs"), "outside_only\n").unwrap();
    std::fs::write(env.home.join("outside/dir/x"), "outside_only\n").unwrap();
    patch("secret.rs", "outside_only");
    env.veyra(&["apply", "../home/p.patch"]).assert().failure();
    std::fs::remove_dir_all(env.repo.join("dir")).unwrap();
    symlink("../home/outside/dir", &env.repo.join("dir")).unwrap();
    patch("dir/x", "outside_only");
    env.veyra(&["apply", "../home/p.patch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("beyond a symbolic link"));
    unlink(&env.repo.join("dir"));
    env.git(&["checkout", "-q", "--", "dir"]);

    // A patch for the link itself, made by Git.
    unlink(&env.repo.join("secret.rs"));
    symlink("f", &env.repo.join("secret.rs")).unwrap();
    std::fs::write(env.home.join("p.patch"), env.git(&["diff"])).unwrap();
    env.git(&["checkout", "-q", "--", "secret.rs"]);
    env.ok(&["apply", "../home/p.patch"]);
    assert_eq!(std::fs::read_link(env.repo.join("secret.rs")).unwrap(), PathBuf::from("f"));
}

#[test]
fn rerere_does_not_record_what_a_link_leads_to() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    env.git(&["config", "rerere.enabled", "true"]);
    env.git(&["switch", "-qc", "side"]);
    env.commit_file("f", "side\n", "side");
    env.git(&["switch", "-q", "links"]);
    env.commit_file("f", "links\n", "links");
    env.veyra(&["merge", "side"]).assert().failure();
    std::fs::remove_file(env.repo.join("f")).unwrap();
    symlink("../home/outside/s.rs", &env.repo.join("f")).unwrap();
    env.ok(&["add", "f"]);
    env.ok(&["commit", "-m", "merged"]);
    let recorded = exact_files(&env.repo.join(".git/rr-cache"));
    assert!(!format!("{recorded:?}").contains("postimage"), "{recorded:?}");
}

#[test]
fn submodule_add_refuses_a_linked_gitmodules() {
    require_git!();
    let Some((env, _)) = private_file_env() else { return };
    std::fs::write(env.home.join("outside/modules"), "[submodule \"outside_only\"]\n\tpath = x\n").unwrap();
    symlink("../home/outside/modules", &env.repo.join(".gitmodules")).unwrap();
    let url = env.repo.to_str().unwrap().replace('\\', "/");
    env.veyra(&["submodule", "add", &url, "sub2"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(".gitmodules is a symbolic link"));
    assert!(!env.repo.join("sub2").exists());
    assert!(!env.git(&["ls-files"]).contains(".gitmodules"));
}

/// Mark `a` and `b` in the index.
const MARK: &[&str] = &["update-index --assume-unchanged a", "update-index --skip-worktree b"];

/// Copy a repository, with its files and `.git`.
fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let copy = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &copy);
        } else {
            std::fs::copy(&path, &copy).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        }
    }
}

impl Env {
    /// Branches `main`, `other` (changes `a`, `b` and `e`) and `side` (changes `e`, adds `new`).
    fn with_branches() -> Env {
        let env = Env::new();
        // The repository gets copied, and Git's maintenance goes on in the background after a commit,
        // with files that come and go.
        env.git(&["config", "maintenance.auto", "false"]);
        env.git(&["config", "gc.auto", "0"]);
        for file in ["a", "b", "c", "d", "e"] {
            env.write(file, &format!("{file}\n"));
        }
        env.git(&["add", "."]);
        env.git(&["commit", "-qm", "1"]);
        env.steps(&["switch -qc other", "a=other a", "b=other b", "e=other e", "commit -qam other"]);
        env.steps(&["switch -qc side main", "e=side e", "new=new", "add .", "commit -qm side"]);
        env.steps(&["switch -q main", "m=m", "add m", "commit -qm 2"]);
        env
    }

    /// [`Self::with_branches`], where `a` is assumed unchanged and `b` has the skip-worktree mark.
    fn with_marks() -> Env {
        let env = Env::with_branches();
        env.steps(MARK);
        env
    }

    /// `file=content` writes a file, `!file` deletes one, anything else is a Git command.
    fn steps(&self, steps: &[&str]) {
        for step in steps {
            if let Some(file) = step.strip_prefix('!') {
                std::fs::remove_file(self.repo.join(file)).unwrap();
            } else if let Some((file, content)) = step.split_once('=').filter(|(f, _)| !f.contains(' ')) {
                self.write(file, &format!("{content}\n"));
            } else {
                self.git(&step.split(' ').collect::<Vec<_>>());
            }
        }
    }

    /// The index with its marks, what `git status` says, and the files.
    fn marked_state(&self) -> String {
        let git = |args: &[&str]| self.git(args);
        let files = format!("{:?}", exact_files(&self.repo));
        format!("{}{}{}{files}", git(&["ls-files", "-v"]), git(&["ls-files", "-s"]), git(&["status", "--short"]))
    }
}

/// What Veyra does to entries that are marked assume-unchanged (`h`) or skip-worktree (`S`) or only
/// going to be added (`git add -N`) is what Git does.
#[test]
fn index_marks_survive_what_they_survive_in_git() {
    require_git!();
    /// `n` is only going to be added.
    const N: &[&str] = &["n=n", "add -N n"];
    const STAGED: &[&str] = &["n=n", "add -N n", "c=staged", "add c"];
    /// Marked entries with staged changes.
    const MARKED: &[&str] = &[
        "update-index --no-assume-unchanged a",
        "update-index --no-skip-worktree b",
        "a=x",
        "b=x",
        "add a b",
        MARK[0],
        MARK[1],
    ];
    // What happens before, Veyra's command, and Git's if it's another one.
    let cases: &[(&[&str], &str, &str)] = &[
        (STAGED, "restore --staged c", ""),
        (STAGED, "restore --staged .", ""),
        (STAGED, "unstage c", "reset -q -- c"),
        (N, "restore --staged n", ""),
        (MARKED, "restore --staged a b", ""),
        (MARKED, "reset -- a b", ""),
        (MARKED, "reset", ""),
        (MARKED, "reset --hard", ""),
        (MARKED, "stash", ""),
        (&["c=x", "stash -q", "update-index --assume-unchanged c"], "stash pop", ""),
        (&[], "restore --source=other --staged --worktree a b", ""),
        (N, "rm --cached d", ""),
        (N, "rm --cached n", ""),
        (N, "rm --cached a", ""),
        (N, "rm d", ""),
        (STAGED, "reset -- c", ""),
        (STAGED, "reset -- n", ""),
        (STAGED, "reset", ""),
        (N, "reset HEAD~1", ""),
        (N, "reset other", ""),
        (STAGED, "reset --soft HEAD~1", ""),
        (&["c=staged", "add c"], "reset --hard", ""),
        (&["c=staged", "add c"], "reset --hard side", ""),
        (&[], "reset --hard other", ""),
        (STAGED, "switch -c topic", ""),
        (N, "switch side", ""),
        (N, "switch other", ""),
        (&["switch -qc topic HEAD~1", "n=n", "add -N n"], "merge side", ""),
        (&[], "merge side", ""),
        (&[], "merge other", ""),
        (&["e=mine", "commit -qam e"], "merge side", ""),
        (&[], "cherry-pick side", ""),
        (&[], "cherry-pick other", ""),
        (&[], "revert HEAD", ""),
        (&[], "rebase side", ""),
        (&[], "rebase other", ""),
        (&["c=x"], "stash", ""),
        (&["c=x", "stash -q"], "stash pop", ""),
        (&["c=x", "add c", "stash -q"], "stash pop --index", ""),
        (N, "mv c c2", ""),
        (N, "mv a a2", ""),
        (N, "mv b b2", ""),
        (N, "mv n n2", ""),
        (&["dir/x=x", "dir/y=y", "add dir/x", "add -N dir/y"], "mv dir to", ""),
        (STAGED, "commit -m x", ""),
        (&["n=n", "add -N n", "a=x", "b=x", "c=x"], "commit -a -m x", ""),
        (N, "add n", ""),
        (&["a=x"], "add a", ""),
        (&["n=n", "add -N n", "c=x"], "checkout -- c", ""),
        // Files whose changes the marks hide: they are in the way of another version, as any changes.
        (&["a=mine"], "switch other", ""),
        (&["b=mine"], "switch other", ""),
        (&["a=mine", "b=mine"], "switch side", ""),
        (&["update-index --assume-unchanged m", "m=mine"], "switch side", ""),
        (&["!b"], "switch other", ""),
        (&["!a"], "switch other", ""),
        (&["a=mine"], "reset --hard other", ""),
        (&["b=mine"], "reset --hard other", ""),
        (&["update-index --skip-worktree m", "m=mine"], "reset --hard side", ""),
        (&["a=mine"], "reset --hard", ""),
        (&["b=mine"], "reset --hard", ""),
        (&["!a"], "reset --hard", ""),
        (&["a=mine"], "checkout -- a", ""),
        (&["a=mine", "b=mine", "c=mine"], "restore .", ""),
        (&["b=mine"], "restore b", ""),
        (&["b=mine"], "merge other", ""),
        (&["a=mine", "b=mine"], "merge side", ""),
        (&["b=mine"], "cherry-pick other", ""),
        (&["a=mine"], "rebase other", ""),
        (&["a=mine"], "rebase side", ""),
        // `new` is in the way, whether or not it has the same content.
        (&["new=mine", "add -N new"], "switch side", ""),
        (&["new=new", "add -N new"], "switch side", ""),
        (&["new/x=mine", "add -N new/x"], "switch side", ""),
        (&["new=mine", "add -N new"], "reset side", ""),
    ];
    let template = Env::with_branches();
    let check = |(before, command, git_command): &(&[&str], &str, &str)| {
        let run = |program: &str, command: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let env = Env { repo: tmp.path().join("repo"), home: template.home.clone(), _tmp: tmp };
            copy_dir(&template.repo, &env.repo);
            // Git doesn't look into marked files whose times aren't those in the index.
            env.steps(&["update-index --refresh"]);
            env.steps(MARK);
            env.steps(before);
            let args: Vec<&str> = command.split(' ').collect();
            let mut cmd = if program == "git" { Command::new("git") } else { env.veyra(&[]) };
            env.apply(&mut cmd);
            // The same commits get the same conflict markers.
            for who in ["AUTHOR", "COMMITTER"] {
                cmd.env(format!("GIT_{who}_DATE"), "2026-01-01T00:00:00Z");
            }
            let out = cmd.env("GIT_EDITOR", "true").current_dir(&env.repo).args(&args).output().unwrap();
            // (Veyra calls the current version by the name of the branch.)
            let state = env.marked_state().replace("<<<<<<< main", "<<<<<<< HEAD");
            (out.status.success(), state, String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let git = run("git", if git_command.is_empty() { command } else { git_command });
        let veyra = run("veyra", command);
        ((veyra.0, &veyra.1) != (git.0, &git.1))
            .then(|| format!("{before:?}, {command}:\nveyra {veyra:?}\ngit   {git:?}"))
    };
    let wrong: Vec<String> = std::thread::scope(|s| {
        let parts = cases.chunks(cases.len().div_ceil(4));
        let threads: Vec<_> = parts.map(|part| s.spawn(|| part.iter().filter_map(check).collect::<Vec<_>>())).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(wrong.is_empty(), "{} of {} differ from Git:\n{}", wrong.len(), cases.len(), wrong.join("\n\n"));
}

/// Where Veyra keeps something that Git throws away without a way back, or lets a command go on that Git
/// refuses, the marks and the files with them are still there.
#[test]
fn index_marks_where_veyra_is_more_careful_than_git() {
    require_git!();
    let tags = |env: &Env| env.git(&["ls-files", "-v"]).replace('\n', " ");
    // Git deletes `n`.
    let env = Env::with_marks();
    env.steps(&["n=n", "add -N n"]);
    env.ok(&["reset", "--hard"]);
    assert_eq!(tags(&env), "h a S b H c H d H e H m ");
    assert_eq!(env.read("n").as_deref(), Some("n\n"));
    env.ok(&["undo"]);
    assert_eq!(tags(&env), "h a S b H c H d H e H m H n ");

    // Git refuses to stash with an intent to add, and resets `a` without stashing its content.
    env.steps(&["a=mine", "b=mine", "c=x"]);
    env.ok(&["stash"]);
    assert_eq!(tags(&env), "h a S b H c H d H e H m H n ");
    assert_eq!(env.git(&["status", "--short"]), " A n\n");
    assert_eq!(env.git(&["show", "stash@{0}:a"]), "a\n");
    env.ok(&["stash", "pop"]);
    assert_eq!(tags(&env), "h a S b H c H d H e H m H n ");
    assert_eq!(env.git(&["status", "--short"]), " M c\n A n\n");
    for (file, content) in [("a", "mine\n"), ("b", "mine\n"), ("c", "x\n"), ("n", "n\n")] {
        assert_eq!(env.read(file).as_deref(), Some(content), "{file}");
    }

    // Git deletes `a`, which isn't what is committed.
    env.veyra(&["rm", "a"]).assert().failure().stderr(predicate::str::contains("local changes"));
    // A hidden change doesn't show in `status` and `diff`, as in Git.
    env.ok(&["checkout", "--", "c"]);
    assert_eq!(env.ok(&["status", "--short"]), " A n\n");
    assert!(!env.ok(&["diff"]).contains("mine"));
}

#[test]
fn undo_brings_index_marks_back() {
    require_git!();
    let env = Env::with_marks();
    env.steps(&["n=n", "add -N n", "c=staged", "add c"]);
    // Each of these takes some of the marks away, or moves them.
    let commands: &[&[&str]] = &[
        &["switch", "-f", "other"],
        &["reset", "side"],
        &["reset", "--hard", "other"],
        &["restore", "--staged", "."],
        &["restore", "--staged", "n"],
        &["rm", "--cached", "--sparse", "a", "b", "n"],
        &["mv", "a", "a2"],
        &["add", "n"],
        &["stash", "-u"],
        &["commit", "-am", "x"],
    ];
    for command in commands {
        let before = env.marked_state();
        env.ok(command);
        let after = env.marked_state();
        assert_ne!(before, after, "{command:?}");
        env.ok(&["undo"]);
        assert_eq!(env.marked_state(), before, "undo {command:?}");
        env.ok(&["redo"]);
        assert_eq!(env.marked_state(), after, "redo {command:?}");
        env.ok(&["undo"]);
    }

    // Marks set after the operation stay when it is undone, and undoing what Git did leaves marks alone
    // that were set in between.
    env.ok(&["unstage", "c"]);
    env.git(&["update-index", "--assume-unchanged", "d"]);
    env.ok(&["undo"]);
    assert!(env.git(&["ls-files", "-v"]).contains("h d\n"));
    env.steps(&["update-index --assume-unchanged e", "add d", "c=again", "add c"]);
    env.ok(&["undo"]);
    assert_eq!(env.git(&["show", ":c"]), "staged\n");
    assert!(env.git(&["ls-files", "-v"]).contains("h e\n"));
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

/// The checkpoint has what is really in a file whose changes a mark hides.
#[test]
fn hidden_changes_are_checkpointed_and_come_back() {
    require_git!();
    let env = Env::with_marks();
    env.steps(&["a=mine", "b=mine"]);
    let mine = |env: &Env| (env.read("a").unwrap(), env.read("b").unwrap());
    let both = ("mine\n".to_owned(), "mine\n".to_owned());
    env.veyra(&["switch", "other"]).assert().failure().stderr(predicate::str::contains("marked assume-unchanged"));
    env.veyra(&["reset", "--hard", "other"]).assert().failure().stderr(predicate::str::contains("take the mark off"));
    assert_eq!(mine(&env), both);
    env.ok(&["switch", "--force", "other"]);
    assert_eq!(mine(&env), ("other a\n".into(), "other b\n".into()));
    env.ok(&["undo"]);
    assert_eq!(mine(&env), both);
    env.ok(&["reset", "--hard"]);
    assert_eq!(mine(&env), ("a\n".into(), "mine\n".into()));
    env.ok(&["undo"]);
    assert_eq!(mine(&env), both);

    env.ok(&["checkpoint", "-m", "mine"]);
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let id = list[0]["id"].as_str().unwrap().to_owned();
    env.steps(&["a=lost", "b=lost"]);
    env.ok(&["checkpoint", "restore", &id]);
    assert_eq!(mine(&env), both);
    assert!(env.git(&["ls-files", "-v"]).starts_with("h a\nS b\n"));

    // A checkpoint from before Veyra 1.3.25 has the staged content instead. It must not be taken for theirs.
    let journal = env.repo.join(".git/veyra/oplog.jsonl");
    env.steps(&["update-index --no-assume-unchanged a", "update-index --no-skip-worktree b"]);
    env.steps(&["a=a", "b=b", "c=then"]);
    env.ok(&["checkpoint", "-m", "old"]);
    let text = std::fs::read_to_string(&journal).unwrap();
    let old = text.replace("\"index_flags\"", "\"unknown_field\"");
    assert_ne!(text, old);
    std::fs::write(&journal, old).unwrap();
    env.steps(&["update-index --assume-unchanged a", "update-index --skip-worktree b", "a=mine", "b=mine", "c=now"]);
    let list: serde_json::Value = serde_json::from_str(&env.ok(&["checkpoint", "list", "--json"])).unwrap();
    let id = list[0]["id"].as_str().unwrap().to_owned();
    env.ok(&["checkpoint", "restore", &id]);
    assert_eq!(env.read("c").as_deref(), Some("then\n"));
    assert_eq!(mine(&env), both);
    env.steps(&["c=now"]);
    env.ok(&["op", "restore", &id]);
    assert_eq!(env.read("c").as_deref(), Some("then\n"));
    assert_eq!(mine(&env), both);
}

#[test]
fn a_failed_commit_leaves_index_marks_alone() {
    require_git!();
    let env = Env::with_marks();
    env.steps(&["n=n", "add -N n", "c=x"]);
    let hook = env.repo.join(".git/hooks/commit-msg");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let before = env.marked_state();
    env.veyra(&["commit", "-am", "x"]).assert().failure();
    assert_eq!(env.marked_state(), before);
}

/// A sparse checkout decides about the skip-worktree marks, as in Git.
#[test]
fn sparse_checkout_and_index_marks_agree_with_git() {
    require_git!();
    let run = |veyra: bool| {
        let env = Env::with_marks();
        env.steps(&["in/x=x", "in/y=y", "out/z=z", "add .", "commit -qm dirs"]);
        let mut states = Vec::new();
        let step = |args: &[&str]| {
            if veyra {
                env.ok(args);
            } else {
                let args: Vec<&str> = args.iter().map(|a| if *a == "sparse" { "sparse-checkout" } else { a }).collect();
                env.git(&args);
            }
        };
        let mut look = || states.push(env.marked_state());
        step(&["sparse", "set", "in"]);
        look();
        // Not there and marked by hand: stays so while only the index changes.
        env.steps(&["update-index --skip-worktree in/x", "!in/x", "c=staged", "add c"]);
        step(&["restore", "--staged", "c"]);
        look();
        step(&["switch", "-c", "topic"]);
        look();
        env.steps(&["checkout -q -- c"]);
        step(&["sparse", "set", "out"]);
        look();
        step(&["sparse", "disable"]);
        look();
        states
    };
    assert_eq!(run(true), run(false));

    // A file that was put where the sparse checkout has none is not deleted if it was edited.
    let env = Env::with_marks();
    env.steps(&["in/x=x", "out/z=z", "add .", "commit -qm dirs"]);
    env.ok(&["sparse", "set", "in"]);
    env.steps(&["out/z=mine"]);
    env.veyra(&["sparse", "set", "in", "docs"]).assert().failure().stderr(predicate::str::contains("local changes"));
    assert_eq!(env.read("out/z").as_deref(), Some("mine\n"));
}

/// The repository that checking out paths from a commit is tested in. The tag `old` and `main` differ in every
/// kind of way, and merging `side` into `main` conflicts in `c`.
fn old_and_new_env() -> Env {
    let env = Env::new();
    // The repository gets copied (see `with_branches`).
    env.git(&["config", "maintenance.auto", "false"]);
    env.git(&["config", "gc.auto", "0"]);
    env.steps(&[
        "f=one",
        "gone=old",
        "same=same",
        "c=base",
        "d/a=old a",
        "d/gone=old",
        "swap=a file",
        "x=x",
        "[f]=old",
    ]);
    env.steps(&["add .", "update-index --chmod=+x x", "commit -qm old", "tag old", "reset -q --hard"]);
    env.steps(&["switch -qc side", "c=side", "commit -qam side", "switch -q main"]);
    env.steps(&[
        "rm -q gone d/gone swap",
        "f=two",
        "new=new",
        "c=main",
        "d/a=new a",
        "d/new=new",
        "swap/in=in",
        "[f]=new",
    ]);
    env.steps(&["add .", "update-index --chmod=-x x", "commit -qm new", "tag new", "reset -q --hard"]);
    env
}

impl Env {
    /// Another repository like this one.
    fn copy(&self) -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env { repo: tmp.path().join("repo"), home: self.home.clone(), _tmp: tmp };
        copy_dir(&self.repo, &env.repo);
        env.git(&["update-index", "-q", "--unmerged", "--refresh"]);
        env
    }

    /// [`Self::steps`], in which `merge clash`, and a merge in the last step, stop with conflicts.
    fn try_steps(&self, steps: &[&str]) {
        for (i, step) in steps.iter().enumerate() {
            if *step == "merge clash" || (i + 1 == steps.len() && step.starts_with("merge ")) {
                assert!(!git_cmd(self, &step.split(' ').collect::<Vec<_>>()).output().unwrap().status.success());
            } else {
                self.steps(&[step]);
            }
        }
    }
}

/// What [`Env::differs_from_git`] looks at besides the index and the files.
struct Compare {
    /// Take the command back with `undo`.
    undo: bool,
    /// If the command succeeds, it prints what Git prints.
    output: bool,
    /// The command can fail and still have done something.
    partly: bool,
    /// Also `redo` after `undo`.
    redo: bool,
}

impl Default for Compare {
    fn default() -> Compare {
        Compare { undo: true, output: false, partly: false, redo: true }
    }
}

impl Env {
    /// Run `command` with Git and with Veyra in copies of this repository, after the steps `before`, and then
    /// `undo` and `redo`. Says what is wrong: a result that isn't Git's, a refusal that changed
    /// something, or an undo or redo that doesn't lead back to the same state.
    fn differs_from_git(&self, before: &[&str], command: &str, compare: &Compare) -> Option<String> {
        let args: Vec<&str> = command.split(' ').collect();
        let run = |veyra: bool| {
            let env = self.copy();
            env.try_steps(before);
            let start = env.marked_state();
            let out = tool(&env, veyra, &args).output().unwrap();
            let state = env.marked_state();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            let ok = out.status.success();
            let printed = if compare.output && ok { String::from_utf8(out.stdout).unwrap() } else { String::new() };
            // (Veyra calls the current version by the name of the branch.)
            (env, start, (ok, state, printed), said)
        };
        let (_, _, git, git_said) = run(false);
        let (env, start, veyra, said) = run(true);
        if veyra != git {
            let show = |(ok, state, printed): &(bool, String, String)| format!("{ok}\n{state}\n{printed}");
            return Some(format!(
                "{before:?}, {command}:\nveyra {}{said}\ngit   {}{git_said}",
                show(&veyra),
                show(&git)
            ));
        }
        let (ok, state, _) = veyra;
        if state == start {
            return None;
        }
        if !ok && !compare.partly {
            return Some(format!("{before:?}, {command}: failed, but changed something\n{state}"));
        }
        if !compare.undo {
            return None;
        }
        env.ok(&["undo"]);
        let undone = env.marked_state();
        if undone != start {
            return Some(format!("{before:?}, undo {command}:\n{undone}\nbefore\n{start}"));
        }
        if compare.redo {
            env.ok(&["redo"]);
            let redone = env.marked_state();
            if redone != state {
                return Some(format!("{before:?}, redo {command}:\n{redone}\nafter\n{state}"));
            }
        }
        env.git(&["fsck", "--strict", "--no-dangling"]);
        None
    }
}

/// `check`, which says what is wrong, finds nothing in any of the cases. A few at a time.
fn assert_all<T: Sync>(cases: &[T], check: impl Fn(&T) -> Option<String> + Sync) {
    let wrong: Vec<String> = std::thread::scope(|s| {
        let parts = cases.chunks(cases.len().div_ceil(4));
        let check = &check;
        let threads: Vec<_> =
            parts.map(|part| s.spawn(move || part.iter().filter_map(check).collect::<Vec<_>>())).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(wrong.is_empty(), "{} of {} are wrong:\n{}", wrong.len(), cases.len(), wrong.join("\n\n"));
}

/// `checkout <commit> -- <paths>` puts the commit's version of the files into the index and the worktree, and
/// leaves alone what the commit doesn't have. `restore --source` changes only what it is told to.
#[test]
fn checkout_of_paths_from_a_commit_stages_them_like_git() {
    require_git!();
    const MERGE: &[&str] = &["merge side"];
    let cases: &[(&[&str], &str)] = &[
        (&[], "checkout old -- f"),
        (&[], "checkout -f old -- f"),
        (&[], "checkout old^{tree} -- f"),
        (&[], "checkout old -- same"),
        // Not in HEAD, also with a file of that name in the way.
        (&[], "checkout old -- gone"),
        (&["gone=mine"], "checkout old -- gone"),
        (&["gone=mine", "add -N gone"], "checkout old -- gone"),
        // Files that aren't in the commit stay, staged or not.
        (&[], "checkout old -- d"),
        (&[], "checkout old -- d/"),
        (&[], "checkout old -- d/*"),
        (&["new=x", "d/more=x", "add d/more", "un=un"], "checkout old -- ."),
        (&["staged=x", "add staged", "f=mine"], "checkout HEAD -- ."),
        (&["n=n", "add -N n"], "checkout old -- f"),
        // A path that isn't in the commit: nothing happens, also not to the others.
        (&[], "checkout old -- new"),
        (&[], "checkout old -- f new"),
        (&[], "checkout old -- d nowhere"),
        (&["staged=x", "add staged"], "checkout HEAD -- staged"),
        // Staged and unstaged edits.
        (&["f=staged", "add f", "f=mine"], "checkout old -- f"),
        (&["f=staged", "add f", "f=mine"], "checkout HEAD -- f"),
        (&["f=staged", "add f"], "checkout HEAD -- f"),
        (&["rm -q f"], "checkout HEAD -- f"),
        (&["!f"], "checkout HEAD -- f"),
        (&["f=one"], "checkout old -- f"),
        (&["f=one", "add f", "f=mine"], "checkout old -- f"),
        // The executable bit alone.
        (&[], "checkout old -- x"),
        // A file where there is a directory now, and the other way round.
        (&[], "checkout old -- swap"),
        (&["swap/sub/mine=mine"], "checkout old -- swap"),
        (&["switch -q --detach old"], "checkout new -- swap"),
        (&["switch -q --detach old", "swap=mine"], "checkout new -- swap/in"),
        (&["rm -rq d", "d=mine"], "checkout old -- d/a"),
        // A name with wildcard characters is that file first, then a pattern.
        (&[], "checkout old -- [f]"),
        (&["rm -q [f]", "commit -qm x", "f=mine"], "checkout HEAD -- [f]"),
        // Conflicts.
        (MERGE, "checkout old -- c"),
        (MERGE, "checkout HEAD -- c"),
        (MERGE, "checkout HEAD -- ."),
        (MERGE, "checkout old -- f"),
        (MERGE, "checkout old -- new"),
        (MERGE, "checkout -- c"),
        (MERGE, "restore --source=old c"),
        (MERGE, "restore --source=old --staged --worktree c"),
        // Marks in the index, and files the sparse checkout leaves out.
        (&["update-index --assume-unchanged f"], "checkout old -- f"),
        (&["update-index --assume-unchanged f", "f=mine"], "checkout old -- f"),
        (&["update-index --assume-unchanged f", "f=mine"], "checkout HEAD -- f"),
        (&["update-index --skip-worktree f", "f=mine"], "checkout old -- f"),
        (&["update-index --skip-worktree f", "f=mine"], "checkout HEAD -- f"),
        (&["update-index --skip-worktree f", "f=mine", "new=mine"], "checkout HEAD -- ."),
        (&["update-index --assume-unchanged new", "update-index --skip-worktree c"], "checkout old -- f"),
        (&["sparse-checkout set swap"], "checkout old -- f"),
        (&["sparse-checkout set swap"], "checkout old -- d"),
        (&["sparse-checkout set swap"], "checkout HEAD -- d"),
        // Without a commit, the files come from the index, which stays as it is.
        (&["f=mine"], "checkout -- f"),
        (&["f=staged", "add f", "f=mine"], "checkout -- f"),
        (&["f=staged", "add f", "f=mine", "!new", "un=un"], "checkout -- ."),
        (&["un=un"], "checkout -- un"),
        // Without `--`.
        (&[], "checkout old f"),
        (&[], "checkout old f d"),
        (&[], "checkout old nowhere"),
        (&["f=mine", "new=mine"], "checkout f new"),
        (&["f=mine"], "checkout nowhere f"),
        (&[], "checkout old f -- d"),
        (&["old=a file"], "checkout old f"),
        // `restore` changes the working tree unless it is told otherwise.
        (&[], "restore --source=old f"),
        (&[], "restore --source=old gone"),
        (&["f=staged", "add f", "f=mine"], "restore --source=old f"),
        (&[], "restore --source=old --staged f"),
        (&[], "restore --source=old --staged --worktree f"),
        (&["f=staged", "add f", "f=mine"], "restore --source=old --staged --worktree f"),
    ];
    let template = old_and_new_env();
    assert_all(cases, |(before, command)| {
        // (A look with `git status` at an index with conflicts counts as a change, which ends redo.)
        // (A file outside the sparse checkout is staged again, but not written.)
        let redo =
            !(*before == MERGE || *command == "checkout old -- d" && before.contains(&"sparse-checkout set swap"));
        template.differs_from_git(before, command, &Compare { redo, ..Compare::default() })
    });
}

/// Restoring a file from the index doesn't touch the conflicts of other files.
#[test]
fn restoring_a_file_during_a_merge_keeps_the_conflicts_of_others() {
    require_git!();
    let template = old_and_new_env();
    for command in [&["checkout", "--", "f"] as &[&str], &["restore", "f"], &["discard", "f"]] {
        let env = template.copy();
        env.try_steps(&["merge side"]);
        let before = env.marked_state();
        assert!(before.contains("UU c"), "{before}");
        env.steps(&["f=mine"]);
        env.ok(command);
        assert_eq!(env.marked_state(), before, "{command:?}");
    }
}

/// Edits that `checkout <commit> -- <file>` overwrites are in the checkpoint, the staged ones too. What a
/// checkpoint doesn't have isn't overwritten without `--force`.
#[test]
fn checkout_of_paths_from_a_commit_loses_nothing() {
    require_git!();
    let template = old_and_new_env();
    let env = template.copy();
    env.steps(&["f=staged", "add f", "f=mine"]);
    env.ok(&["checkout", "old", "--", "f"]);
    assert_eq!(env.read("f").as_deref(), Some("one\n"));
    // Later work on top: undo refuses, but the checkpoint still has the edit.
    env.steps(&["f=later"]);
    let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let id = log[0]["id"].as_str().unwrap().to_owned();
    env.veyra(&["undo"]).assert().failure();
    env.ok(&["op", "restore", "--before", &id]);
    assert_eq!(env.read("f").as_deref(), Some("mine\n"));
    assert_eq!(env.git(&["show", ":f"]), "staged\n");

    // Undo also brings back an edited file that the sparse checkout would leave out.
    let env = template.copy();
    env.steps(&["sparse-checkout set swap", "d/a=mine"]);
    env.ok(&["checkout", "old", "--", "d"]);
    assert_eq!(env.git(&["status", "--short"]), "M  d/a\nA  d/gone\n");
    env.ok(&["undo"]);
    assert_eq!(env.git(&["status", "--short"]), " M d/a\n");
    assert_eq!(env.read("d/a").as_deref(), Some("mine\n"));
    assert!(!env.repo.join("d/gone").exists());

    // Ignored files aren't in checkpoints.
    let env = template.copy();
    env.steps(&[".gitignore=gone", "gone=mine"]);
    let before = env.marked_state();
    env.veyra(&["checkout", "old", "--", "f", "gone"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("gone").and(predicate::str::contains("--force")));
    assert_eq!(env.marked_state(), before);
    env.ok(&["checkout", "--force", "old", "--", "f", "gone"]);
    assert_eq!(env.git(&["status", "--short"]), "M  f\nA  gone\n?? .gitignore\n");
    // With the content it gets anyway there is nothing to lose.
    let env = template.copy();
    env.steps(&[".gitignore=gone", "gone=old"]);
    env.ok(&["checkout", "old", "--", "gone"]);
    assert_eq!(env.git(&["status", "--short"]), "A  gone\n?? .gitignore\n");

    // A directory with such files, or with another repository, isn't deleted for a file, not even by force.
    for steps in [&[".gitignore=mine", "swap/deep/mine=mine"] as &[&str], &["init -q swap/repo", "swap/repo/x=x"]] {
        let env = template.copy();
        env.steps(steps);
        let before = env.marked_state();
        for command in [&["checkout", "old", "--", "f", "swap"] as &[&str], &["checkout", "-f", "old", "--", "swap"]] {
            env.veyra(command).assert().failure().stderr(predicate::str::contains("swap"));
            assert_eq!(env.marked_state(), before, "{steps:?} {command:?}");
        }
    }

    // Agents have to confirm.
    let env = template.copy();
    env.veyra(&["checkout", "old", "f"]).env("VEYRA_AGENT", "1").assert().failure();
    assert_eq!(env.git(&["status", "--short"]), "");
    env.veyra(&["--yes", "checkout", "old", "f"]).env("VEYRA_AGENT", "1").assert().success();
    assert_eq!(env.git(&["status", "--short"]), "M  f\n");
}

/// Links are checked out and staged as links, and nothing is written through one.
#[test]
fn checkout_of_links_from_a_commit_is_like_in_git() {
    require_git!();
    let Some(env) = links_env() else { return };
    let outside = exact_files(&env.home.join("outside"));
    let nothing = |_: &Env| {};
    let in_the_way = |env: &Env| {
        for (link, _) in LINKS {
            env.write(link, "mine\n");
        }
    };
    let others = |env: &Env| {
        for (link, _) in LINKS {
            symlink("./sub", &env.repo.join(link)).unwrap();
        }
    };
    for (link, _) in LINKS {
        assert_same_as_git(&env, "", &["checkout", "links", "--", link], &nothing);
        assert_same_as_git(&env, "sub", &["checkout", "links", "--", &format!("../{link}")], &nothing);
        assert_same_as_git(&env, "", &["checkout", "links", "--", link], &in_the_way);
        assert_same_as_git(&env, "", &["checkout", "links", link], &others);
    }
    assert_same_as_git(&env, "", &["checkout", "links", "--", "."], &nothing);
    // A tracked file, and a tracked directory, that a link has replaced.
    let replaced = |env: &Env| {
        std::fs::remove_file(env.repo.join("f")).unwrap();
        symlink("../home/outside/f", &env.repo.join("f")).unwrap();
        std::fs::remove_dir_all(env.repo.join("dir")).unwrap();
        symlink("../home/outside/dir", &env.repo.join("dir")).unwrap();
    };
    assert_same_as_git(&env, "", &["checkout", "links", "--", "f"], &replaced);
    assert_same_as_git(&env, "", &["checkout", "links", "--", "."], &replaced);
    assert_eq!(exact_files(&env.home.join("outside")), outside);
}

/// Line endings are those Git writes, whichever `.gitattributes` are on disk, staged or in the commit.
#[test]
fn checkout_of_paths_from_a_commit_uses_the_attributes_git_uses() {
    require_git!();
    let env = attributes_env();
    let mine: &'static [(&str, &str)] = &[(".gitattributes", "*.txt text eol=crlf\n")];
    for (from, command) in [
        ("feat", &["checkout", "changed", "--", "gen/a.txt"] as &[&str]),
        ("feat", &["checkout", "changed", "--", "."]),
        ("main", &["checkout", "feat", "--", "gen/a.txt"]),
        ("main", &["checkout", "feat", "--", "gen", "plain.txt"]),
        ("main", &["checkout", "feat", "--", "."]),
        ("main", &["checkout", "nested", "--", "sub"]),
        ("changed", &["checkout", "feat", "--", "plain.txt"]),
        ("feat", &["checkout", "removed", "--", "."]),
    ] {
        for edits in [&[], mine] {
            assert_writes_the_files_git_writes(&env, &Checkout { from, edits, before: &[], command });
        }
    }
}

/// The repository for operations that stop with conflicts. Merging `theirs` into `main` leaves every kind: `c` and
/// `d/c` were modified by both, `aa` was added by both, `ud` modified by us and deleted by them, `du` the other
/// way round, and `ren` was renamed to `renx` by us and to `reny` by them. `near` differs from `main` in `a`.
fn conflicts_env() -> Env {
    let env = Env::new();
    // The repository gets copied (see `with_branches`).
    env.git(&["config", "maintenance.auto", "false"]);
    env.git(&["config", "gc.auto", "0"]);
    env.steps(&["a=a", "f=f", "g/1=one", "g/2=two", "d/n=n", "c=base", "d/c=base", "ud=ud", "du=du"]);
    let long: String = (1..30).map(|n| format!("line {n}\n")).collect();
    env.write("ren", &long);
    env.steps(&["add .", "commit -qm base", "tag old"]);
    env.steps(&["switch -qc theirs", "c=theirs", "d/c=theirs", "aa=theirs", "du=theirs", "rm -q ud", "mv ren reny"]);
    env.steps(&["add .", "commit -qm theirs", "switch -q main"]);
    env.steps(&["c=ours", "d/c=ours", "aa=ours", "ud=ours", "rm -q du", "mv ren renx", "add .", "commit -qm ours"]);
    env.steps(&["switch -qc near", "a=near", "commit -qam near", "switch -q main"]);
    env.steps(&["switch -qc mine", "c=mine", "commit -qam mine", "switch -q main"]);
    // For a revert: undoing the last commit but one of `undone` conflicts in `c`.
    env.steps(&["switch -qc undone", "c=more", "commit -qam more", "c=still more", "commit -qam still"]);
    env.steps(&["switch -q main"]);
    std::fs::write(env.home.join("g2.patch"), "--- a/g/2\n+++ b/g/2\n@@ -1 +1 @@\n-two\n+patched\n").unwrap();
    std::fs::write(env.home.join("new.patch"), "--- /dev/null\n+++ b/new\n@@ -0,0 +1 @@\n+new\n").unwrap();
    std::fs::write(env.home.join("c.patch"), "--- a/c\n+++ b/c\n@@ -1 +1 @@\n-ours\n+patched\n").unwrap();
    env
}

/// What brings the [`conflicts_env`] in conflict, and then a staged file, an edited one and an untracked one.
const STOPPED: &[&[&str]] = &[
    &["merge theirs"],
    &["cherry-pick theirs"],
    &["switch -q theirs", "rebase main"],
    &["switch -q undone", "revert --no-edit HEAD~1"],
    &["c=stashed", "stash -q", "switch -q mine", "stash pop"],
];

impl Env {
    /// A copy in which one of [`STOPPED`] just stopped.
    fn stopped_copy(&self, steps: &[&str]) -> Env {
        let env = self.copy();
        let (last, steps) = steps.split_last().unwrap();
        env.steps(steps);
        assert!(!git_cmd(&env, &last.split(' ').collect::<Vec<_>>()).output().unwrap().status.success(), "{last}");
        env.steps(&["f=staged", "add f", "g/1=edited", "un=untracked"]);
        env
    }

    /// The versions of the files in conflict.
    fn conflicts(&self) -> String {
        self.git(&["ls-files", "-u"])
    }

    /// Everything about an operation that stopped: the index, the files, and what Git notes about it. This
    /// refreshes the index, as `git status` does for users.
    fn stopped_state(&self) -> String {
        let git = |args: &[&str]| self.git(args);
        let notes: Vec<_> = ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "MERGE_MSG"]
            .iter()
            .filter_map(|name| {
                Some(format!("{name}: {}", std::fs::read_to_string(self.repo.join(".git").join(name)).ok()?))
            })
            .collect();
        format!(
            "{}{}{}{}{:?}\n{}",
            git(&["ls-files", "-s"]),
            git(&["ls-files", "-v"]),
            git(&["status", "--porcelain"]),
            git(&["log", "-1", "--format=HEAD %T %P"]),
            exact_files(&self.repo),
            notes.join("")
        )
    }
}

/// While files are in conflict, commands do to the index what Git does: those for other files leave the conflicts
/// alone, and those for the files themselves resolve them. `undo` and `redo` go back and forth exactly.
#[test]
fn commands_treat_files_in_conflict_like_git() {
    require_git!();
    // Veyra's command, and Git's if it's another one.
    let every: &[(&str, &str)] = &[
        // Other files.
        ("restore --staged f", ""),
        ("reset -- f", ""),
        ("unstage f", "reset -- f"),
        ("restore --staged --worktree f", ""),
        ("rm -f a", ""),
        ("mv a z", ""),
        ("add f", ""),
        ("add un", ""),
        ("restore g/1", ""),
        ("checkout near -- a", ""),
        ("apply --cached HOME/g2.patch", ""),
        // The file itself.
        ("restore --staged c", ""),
        ("rm c", ""),
        ("mv c z", ""),
        ("add c", ""),
        // Everything.
        ("commit -m x", ""),
        ("commit -am x", ""),
        ("reset", ""),
        ("reset --hard", ""),
        ("stash", ""),
        ("switch near", ""),
        ("merge near", ""),
        ("cherry-pick near", ""),
        ("rebase near", ""),
    ];
    let merge: &[(&str, &str)] = &[
        ("rm --cached a", ""),
        ("rm -r -f g", ""),
        ("mv g h", ""),
        ("mv a d", ""),
        ("add g", ""),
        ("restore --source=near a", ""),
        ("restore --source=near --staged a", ""),
        ("apply --index HOME/g2.patch", ""),
        ("apply HOME/g2.patch", ""),
        ("apply --cached HOME/new.patch", ""),
        // Directories and everything.
        ("restore --staged d", ""),
        ("restore --staged .", ""),
        ("reset -- .", ""),
        ("rm -r d", ""),
        ("rm -r --cached d", ""),
        ("rm -r -f .", ""),
        ("mv d e", ""),
        ("add d", ""),
        ("add .", ""),
        ("add -A", ""),
        ("add -u", ""),
        ("checkout HEAD -- .", ""),
        // Each kind of conflict.
        ("restore c", ""),
        ("checkout -- c", ""),
        ("checkout HEAD -- c", ""),
        ("restore --source=HEAD c", ""),
        ("restore --staged --worktree c", ""),
        ("restore --staged --worktree d", ""),
        ("restore --staged --worktree f c", ""),
        ("restore --staged --worktree aa", ""),
        ("restore --staged --worktree ud", ""),
        ("restore --staged --worktree du", ""),
        ("restore --staged --worktree f du", ""),
        ("restore --staged --worktree .", ""),
        ("restore g/1 c", ""),
        ("apply --cached HOME/c.patch", ""),
        ("apply --index HOME/c.patch", ""),
        ("reset -- c", ""),
        ("rm --cached c", ""),
        ("mv a c", ""),
        ("mv -f a c", ""),
        ("restore --staged aa", ""),
        ("rm aa", ""),
        ("restore --staged ud", ""),
        ("rm --cached ud", ""),
        ("restore --staged du", ""),
        ("reset -- du", ""),
        ("rm du", ""),
        ("rm --cached du", ""),
        ("add du", ""),
        ("mv du z", ""),
        ("restore --staged ren", ""),
        ("rm ren", ""),
        ("add ren", ""),
        ("restore --staged renx", ""),
        ("restore --staged reny", ""),
        ("rm -f reny", ""),
        // To other commits.
        ("commit --amend -m x", ""),
        ("commit --allow-empty -m x", ""),
        ("reset near", ""),
        ("reset --hard near", ""),
        ("reset --hard old", ""),
        ("switch old --detach", ""),
        ("checkout near", ""),
        ("revert --no-edit HEAD", ""),
        ("write-tree", ""),
    ];
    let template = conflicts_env();
    let mut cases: Vec<(&[&str], (&str, &str))> = Vec::new();
    cases.extend(STOPPED.iter().flat_map(|stop| every.iter().map(|command| (*stop, *command))));
    cases.extend(merge.iter().map(|command| (STOPPED[0], *command)));
    // (Veyra only forgets the message of the stopped rebase with `rebase --continue`.)
    cases.retain(|(stop, (command, _))| *stop != STOPPED[2] || *command != "commit -am x");
    let home = template.home.to_string_lossy().replace('\\', "/");
    let check = |(stop, (command, git_command)): &(&[&str], (&str, &str))| -> Option<String> {
        let run = |veyra: bool| {
            let command = if veyra || git_command.is_empty() { command } else { git_command };
            // (`revert` has no `--no-edit` in Veyra, which never opens an editor for it.)
            let args = command.split(' ').filter(|a| !veyra || *a != "--no-edit").map(|a| a.replace("HOME", &home));
            let args: Vec<String> = args.collect();
            let env = template.stopped_copy(stop);
            let start = env.stopped_state();
            let out = tool(&env, veyra, &args.iter().map(String::as_str).collect::<Vec<_>>()).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            (env.stopped_state(), out.status.success(), said, start, env)
        };
        let (git_state, git_ok, git_said, ..) = run(false);
        let (state, ok, said, start, env) = run(true);
        if (ok, &state) != (git_ok, &git_state) {
            return Some(format!(
                "{stop:?}, {command}:\nveyra {ok}\n{state}\n{said}\ngit   {git_ok}\n{git_state}\n{git_said}"
            ));
        }
        if ok && state != start {
            env.ok(&["undo"]);
            let undone = env.stopped_state();
            if undone != start {
                return Some(format!("{stop:?}, undo {command}:\n{undone}\nbefore\n{start}"));
            }
            env.ok(&["redo"]);
            let redone = env.stopped_state();
            if redone != state {
                return Some(format!("{stop:?}, redo {command}:\n{redone}\nafter\n{state}"));
            }
        }
        None
    };
    let wrong: Vec<String> = std::thread::scope(|s| {
        let parts = cases.chunks(cases.len().div_ceil(4));
        let threads: Vec<_> = parts.map(|part| s.spawn(|| part.iter().filter_map(check).collect::<Vec<_>>())).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(wrong.is_empty(), "{} of {} are wrong:\n{}", wrong.len(), cases.len(), wrong.join("\n\n"));
}

/// The file in conflict used to look deleted once another file was unstaged, and the commit then deleted it.
#[test]
fn a_merge_is_never_committed_with_a_file_in_conflict_deleted() {
    require_git!();
    let template = conflicts_env();
    for command in ["restore --staged f", "unstage f", "reset -- f", "rm -f a", "rm --cached a", "mv a z"] {
        let env = template.stopped_copy(STOPPED[0]);
        let (conflicts, head) = (env.conflicts(), env.git(&["rev-parse", "HEAD"]));
        env.ok(&command.split(' ').collect::<Vec<_>>());
        assert_eq!(env.conflicts(), conflicts, "{command}");
        env.veyra(&["commit", "-m", "merged"]).assert().failure().stderr(predicate::str::contains("conflicts"));
        assert_eq!(env.git(&["rev-parse", "HEAD"]), head, "{command}");
        // Resolved, it is committed with its files.
        env.steps(&["c=resolved", "d/c=resolved", "aa=resolved"]);
        env.ok(&["add", "c", "d/c", "aa", "ud", "du", "renx", "reny"]);
        env.ok(&["rm", "--cached", "ren"]);
        env.ok(&["commit", "-m", "merged"]);
        assert_eq!(env.git(&["show", "HEAD:c", "HEAD:d/c", "HEAD:aa"]), "resolved\n".repeat(3), "{command}");
        assert_eq!(env.git(&["log", "-1", "--format=%P"]).split_whitespace().count(), 2);
        env.git(&["fsck", "--strict", "--no-dangling"]);
    }
}

/// On a case-sensitive file system, a file in conflict that our side doesn't have was also taken for an untracked
/// one, and `add` put it into the index twice. Git then stored a broken tree.
#[test]
fn files_in_conflict_are_not_untracked_too() {
    require_git!();
    let template = conflicts_env();
    template.git(&["config", "core.ignorecase", "false"]);
    let status = template.stopped_copy(STOPPED[0]).ok(&["status", "--short"]);
    assert_eq!(status.lines().filter(|l| l.ends_with(" du") || l.ends_with(" reny")).count(), 2, "{status}");
    for command in ["add du reny", "add .", "add -A", "add -u", "commit -am x"] {
        let args: Vec<&str> = command.split(' ').collect();
        let state = |veyra: bool| {
            let env = template.stopped_copy(STOPPED[0]);
            assert!(tool(&env, veyra, &args).output().unwrap().status.success(), "{command}");
            let state = env.stopped_state();
            env.git(&["add", "-A"]);
            env.git(&["commit", "-qm", "all", "--allow-empty"]);
            env.git(&["fsck", "--strict", "--no-dangling"]);
            state
        };
        assert_eq!(state(true), state(false), "{command}");
    }
}

/// The entries of a status listing by section, for files in conflict without the kind of conflict, which Veyra doesn't
/// tell apart as Git does.
fn status_sections(out: &str) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut sections = std::collections::BTreeMap::<String, Vec<String>>::new();
    let mut heading = String::new();
    for line in listing(out) {
        let Some(entry) = line.strip_prefix('\t') else {
            heading = line;
            continue;
        };
        let entry = if heading == "Unmerged paths:" { entry.rsplit(' ').next().unwrap() } else { entry };
        sections.entry(heading.clone()).or_default().push(entry.to_owned());
    }
    sections
}

/// The index has no entry for a file in conflict that could be compared with HEAD's, so `status` took the file for
/// deleted, and listed that as staged besides listing the file as unmerged.
#[test]
fn files_in_conflict_are_not_staged_deletions_too() {
    require_git!();
    let rebased = Env::new();
    rebased.steps(&["a.txt=1", "add .", "commit -qm 1", "a.txt=2", "commit -qam 2", "a.txt=3", "commit -qam 3"]);
    rebased.steps(&["switch -qc topic HEAD~1", "a.txt=topic", "b.txt=b", "add .", "commit -qm topic"]);
    rebased.veyra(&["rebase", "main"]).assert().failure();
    let template = conflicts_env();
    let mut stopped = vec![("veyra rebase main".to_owned(), rebased)];
    stopped.extend(STOPPED.iter().map(|stop| (format!("{stop:?}"), template.stopped_copy(stop))));
    for (what, env) in &stopped {
        let (git, veyra) = (run_in(env, "git", &["status"]).1, run_in(env, "veyra", &["status"]).1);
        assert_eq!(status_sections(&veyra), status_sections(&git), "{what}:\n{veyra}\n{git}");

        let json: serde_json::Value = serde_json::from_str(&env.ok(&["status", "--json"])).unwrap();
        let staged = json["staged"].as_array().unwrap().iter();
        let staged = staged.map(|c| format!("{}\t{}\n", c["status"].as_str().unwrap(), c["path"].as_str().unwrap()));
        assert_eq!(
            staged.collect::<String>(),
            env.git(&["diff", "--staged", "--name-status", "--diff-filter=u"]),
            "{what}"
        );
        let unmerged = json["conflicted"].as_array().unwrap().iter().map(|p| format!("{}\n", p.as_str().unwrap()));
        assert_eq!(unmerged.collect::<String>(), env.git(&["diff", "--name-only", "--diff-filter=U"]), "{what}");
    }

    // With nothing but conflicts, nothing is staged.
    let env = template.stopped_copy(STOPPED[0]);
    env.git(&["reset", "-q", "--", "f"]);
    for program in ["git", "veyra"] {
        let (_, out) = run_in(&env, program, &["status"]);
        assert!(!out.contains("Changes to be committed"), "{program}:\n{out}");
        assert!(out.contains("no changes added to commit"), "{program}:\n{out}");
    }
}

/// `diff --staged` names files in conflict as unmerged, like Git. It showed them as deleted.
#[test]
fn diff_staged_names_files_in_conflict_like_git() {
    require_git!();
    let template = conflicts_env();
    let formats = ["", "--stat", "--name-only", "--name-status"];
    // (Compared with another commit, and for some paths only.)
    let whats = ["", "near", "theirs", "-- c", "-- d", "-- f", "-- f c", "-- a"];
    for stop in STOPPED {
        let env = template.stopped_copy(stop);
        for what in &whats[..if *stop == STOPPED[0] { whats.len() } else { 1 }] {
            for format in formats {
                let command = format!("diff --staged {format} {what}");
                let args: Vec<&str> = command.split_whitespace().collect();
                assert_eq!(env.ok(&args), env.git(&args), "{stop:?}, {command}");
            }
        }
        // Nothing can be said about the functions in them.
        let files: serde_json::Value =
            serde_json::from_str(&env.ok(&["diff", "--staged", "--semantic", "--json"])).unwrap();
        let files: Vec<_> = files.as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_eq!(files, ["f"], "{stop:?}");
    }
}

/// A file in conflict is a change, whether HEAD has it or not.
#[test]
fn describe_is_dirty_with_files_in_conflict() {
    require_git!();
    let env = conflicts_env();
    let args = ["describe", "--tags", "--dirty"];
    assert_eq!(env.ok(&args), env.git(&args));
    assert!(!git_cmd(&env, &["merge", "theirs"]).output().unwrap().status.success());
    assert_eq!(env.ok(&args), env.git(&args));
    env.steps(&["checkout -q HEAD -- c d/c aa ud renx", "rm -q --cached ren"]);
    assert_eq!(git_status(&env), "DU du\nUA reny\n");
    assert_eq!(env.ok(&args), env.git(&args));
    assert!(env.ok(&args).ends_with("-dirty\n"));
}

/// What looks at the staged changes doesn't take files in conflict for deleted either.
#[test]
fn analyses_of_staged_changes_leave_out_files_in_conflict() {
    require_git!();
    let template = conflicts_env();
    fake_ai(&template);
    let env = template.stopped_copy(STOPPED[0]);
    let report: serde_json::Value = serde_json::from_str(&env.ok(&["impact", "--staged", "--json"])).unwrap();
    let changed: Vec<_> =
        report["changed_files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(changed, ["f"]);
    for command in ["commit --smart", "ai explain --staged", "ai review --staged", "ai risks --staged"] {
        let args: Vec<&str> = command.split(' ').chain(["--dry-run"]).collect();
        let said = env.ok(&args);
        assert!(said.contains("+staged") && !said.contains("deleted file"), "{command}:\n{said}");
    }

    // A resource in a file in conflict isn't removed.
    let env = Env::new();
    let database = |size: &str| {
        env.write("main.tf", &format!("resource \"aws_db_instance\" \"main\" {{\n  instance_class = \"{size}\"\n}}\n"))
    };
    database("small");
    env.steps(&["add .", "commit -qm base", "switch -qc theirs"]);
    database("large");
    env.steps(&["commit -qam theirs", "switch -q main"]);
    database("medium");
    env.steps(&["commit -qam ours"]);
    env.veyra(&["merge", "theirs"]).assert().failure();
    let said = env.ok(&["analyze", "--staged", "--fail-on", "high"]);
    assert!(!said.contains("main.tf"), "{said}");
}

/// The hint after `restore` advises to discard the staged changes too. For files in conflict that would throw away the
/// version of the other side.
#[test]
fn hints_about_staged_changes_leave_out_files_in_conflict() {
    require_git!();
    let template = conflicts_env();
    let env = template.stopped_copy(STOPPED[0]);
    let conflicts = env.conflicts();
    env.ok(&["restore", "g/1"]);
    let said = all_output(&env, &["restore", "."]);
    assert!(said.contains("nothing to restore") && said.contains("1 path has staged changes"), "{said}");
    env.steps(&["reset -q -- f", "checkout -q -- f"]);
    let said = all_output(&env, &["restore", "."]);
    assert!(said.contains("nothing to restore") && !said.contains("staged changes"), "{said}");
    // The merge was the commit's only change, and is in progress again.
    env.ok(&["commit", "-am", "merged"]);
    let said = all_output(&env, &["undo"]);
    assert!(said.contains("Undid commit") && !said.contains("still staged"), "{said}");
    assert_eq!(env.conflicts(), conflicts);
}

/// The journal tells a file that an operation left in conflict from one that it deleted.
#[test]
fn op_show_tells_files_in_conflict_from_deleted_ones() {
    require_git!();
    let env = conflicts_env();
    let index_changes = || {
        let ops: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
        let shown = env.ok(&["op", "show", ops[0]["id"].as_str().unwrap()]);
        shown.lines().filter_map(|l| l.strip_prefix("Index:")).map(|l| l.trim().to_owned()).collect::<Vec<_>>()
    };
    env.veyra(&["merge", "theirs"]).assert().failure();
    assert_eq!(index_changes(), ["U aa", "U c", "U d/c", "U du", "U ren", "U renx", "U reny", "U ud"]);
    env.ok(&["add", "c"]);
    assert_eq!(index_changes(), ["M c"]);
    env.ok(&["rm", "--cached", "ren"]);
    assert_eq!(index_changes(), ["D ren"]);
    env.ok(&["undo"]);
    assert_eq!(index_changes(), ["U ren"]);
    env.ok(&["rm", "a"]);
    assert_eq!(index_changes(), ["D a"]);
}

/// A file in conflict isn't gone: intent guards are checked against it, and it is searched for secrets.
#[test]
fn guards_and_secret_scans_read_files_in_conflict() {
    require_git!();
    let env = Env::new();
    env.commit_file("pay.txt", "check the key\npay 1\n", "base");
    env.ok(&["intent", "create", "--title", "t", "--guard-path", "pay.txt", "--guard-contains", "check the key"]);
    env.steps(&["add .", "commit -qm intent", "switch -qc theirs"]);
    env.write("pay.txt", "check the key\npay 2\n");
    env.steps(&["commit -qam theirs", "switch -q main"]);
    env.write("pay.txt", &format!("check the key\npay ghp_{}\n", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"));
    env.steps(&["commit -qam ours"]);
    env.veyra(&["merge", "theirs"]).assert().failure();
    assert_eq!(git_status(&env), "UU pay.txt\n");
    for scope in [&[] as &[&str], &["--staged"]] {
        env.veyra(&[&["intent", "verify"], scope].concat())
            .assert()
            .success()
            .stdout(predicate::str::contains("All guards of 1 intent hold"));
        env.veyra(&[&["security", "scan"], scope].concat())
            .assert()
            .failure()
            .stdout(predicate::str::contains("pay.txt:"));
    }
    // Deleted from the working tree, it is gone there.
    std::fs::remove_file(env.repo.join("pay.txt")).unwrap();
    env.veyra(&["intent", "verify"]).assert().failure().stdout(predicate::str::contains("POTENTIAL INTENT VIOLATION"));
    env.ok(&["security", "scan"]);
    env.ok(&["intent", "verify", "--staged"]);
}

/// Where Veyra does something else than Git, the conflicts still stay.
#[test]
fn what_differs_from_git_keeps_conflicts_too() {
    require_git!();
    let template = conflicts_env();
    // Git refuses these because of the conflicts. Veyra leaves just the files in conflict alone.
    for (command, status) in [("restore .", "M  f"), ("discard .", "M  f"), ("checkout -- .", "M  f")] {
        let env = template.stopped_copy(STOPPED[0]);
        let conflicts = env.conflicts();
        env.ok(&command.split(' ').collect::<Vec<_>>());
        assert_eq!(env.conflicts(), conflicts, "{command}");
        assert_eq!(env.read("g/1").as_deref(), Some("one\n"));
        assert!(env.read("c").unwrap().contains("<<<<<<<"));
        assert!(git_status(&env).contains(status), "{command}");
    }
    // A new branch at the same commit goes on with the merge.
    for command in [&["switch", "-c", "topic"] as &[&str], &["checkout", "-b", "topic"], &["reset", "--soft"]] {
        let env = template.stopped_copy(STOPPED[0]);
        let before = env.stopped_state();
        env.ok(command);
        assert_eq!(env.stopped_state(), before, "{command:?}");
    }
    // Hunk by hunk.
    let env = template.stopped_copy(STOPPED[0]);
    let conflicts = env.conflicts();
    run_with_stdin(&env, true, &["add", "-p", "g/1"], "y\n").success();
    assert_eq!((env.conflicts(), env.git(&["show", ":g/1"])), (conflicts, "edited\n".into()));
    env.ok(&["undo"]);
    // The sparse checkout can change while nothing in conflict is outside of it.
    let env = template.stopped_copy(STOPPED[4]);
    let conflicts = env.conflicts();
    env.git(&["reset", "-q", "--", "f"]);
    env.steps(&["restore f g/1"]);
    env.ok(&["sparse", "set", "d"]);
    assert_eq!(env.conflicts(), conflicts);
    assert!(!env.repo.join("g/1").exists());
    env.ok(&["sparse", "disable"]);
    assert_eq!((env.conflicts(), env.read("g/1")), (conflicts, Some("one\n".into())));
}

/// `--force` gives files in conflict the version of the commit that is switched to, and ends the merge: the next commit
/// must not conclude it without the changes of the other side.
#[test]
fn forced_switch_and_reset_end_the_merge() {
    require_git!();
    let template = conflicts_env();
    for command in
        ["switch -f near", "checkout -f near", "switch -f --detach HEAD", "checkout -f old", "reset", "reset --hard"]
    {
        for stop in STOPPED {
            let env = template.stopped_copy(stop);
            let before = env.stopped_state();
            env.ok(&command.split(' ').collect::<Vec<_>>());
            let what = format!("{stop:?} {command}");
            assert_eq!(env.conflicts(), "", "{what}");
            if command != "reset" {
                assert_eq!(env.git(&["diff", "HEAD", "--stat", "--", ".", ":!f", ":!g/1"]), "", "{what}");
            }
            for note in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "MERGE_MSG"] {
                assert!(!env.repo.join(".git").join(note).exists(), "{what}: {note}");
            }
            env.ok(&["undo"]);
            assert_eq!(env.stopped_state(), before, "{what}");
        }
    }
    let env = template.stopped_copy(STOPPED[0]);
    env.ok(&["reset", "--hard"]);
    env.commit_file("later", "later\n", "later");
    assert_eq!(env.git(&["log", "-1", "--format=%P"]).split_whitespace().count(), 1, "not a merge");
}

/// A commit that fails puts back what was staged, with the conflicts that `-a` resolved. Without `-a` it isn't even
/// tried, so no hook runs.
#[test]
fn a_failed_commit_keeps_conflicts() {
    require_git!();
    let template = conflicts_env();
    for stop in STOPPED {
        let env = template.stopped_copy(stop);
        install_hook(&env, "pre-commit", "touch hook-ran\nexit 1\n");
        let before = env.stopped_state();
        env.veyra(&["commit", "-m", "x"]).assert().failure().stderr(predicate::str::contains("unresolved conflicts"));
        assert_eq!(env.stopped_state(), before, "{stop:?}");
        env.veyra(&["commit", "-am", "x"]).assert().failure();
        std::fs::remove_file(env.repo.join("hook-ran")).expect("the hook ran");
        assert_eq!(env.stopped_state(), before, "{stop:?}");
    }
}

/// `commit --split` stages one part after the other, which would forget the conflicts of a stash.
#[test]
fn split_commits_refuse_conflicts() {
    require_git!();
    let template = conflicts_env();
    let env = template.stopped_copy(STOPPED[4]);
    fake_ai(&env);
    let before = env.stopped_state();
    env.veyra(&["--yes", "commit", "--split"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unresolved conflicts"));
    assert_eq!(env.stopped_state(), before);
}

/// Undoing what stopped with conflicts takes back all of it, and redo brings all of it again.
#[test]
fn undo_of_a_stopped_operation_and_of_its_end() {
    require_git!();
    let template = conflicts_env();
    for command in ["merge theirs", "cherry-pick theirs"] {
        let env = template.copy();
        env.steps(&["un=untracked"]);
        let start = env.stopped_state();
        env.veyra(&command.split(' ').collect::<Vec<_>>()).assert().failure();
        let stopped = env.stopped_state();
        assert!(stopped.contains("UU c") && stopped.contains("MERGE_MSG"), "{stopped}");
        env.ok(&["undo"]);
        assert_eq!(env.stopped_state(), start, "{command}");
        env.ok(&["redo"]);
        assert_eq!(env.stopped_state(), stopped, "{command}");
        // Staged as they are, all files are resolved.
        env.ok(&["add", "-A"]);
        let resolved = env.stopped_state();
        env.ok(&["commit", "--no-edit"]);
        env.ok(&["undo"]);
        assert_eq!(env.stopped_state(), resolved, "{command}");
        env.ok(&["undo"]);
        assert_eq!(env.stopped_state(), stopped, "{command}");
    }
    // Aborting removes a file again that was resolved but isn't in HEAD.
    let env = template.stopped_copy(STOPPED[0]);
    env.ok(&["reset", "--hard"]);
    env.veyra(&["merge", "theirs"]).assert().failure();
    env.ok(&["add", "du"]);
    env.ok(&["merge", "--abort"]);
    assert_eq!(git_status(&env), "?? un\n");
}

/// `ai resolve <file>` and restoring files from a checkpoint leave the conflicts of the others alone.
#[test]
fn assisted_resolution_and_checkpoints_keep_other_conflicts() {
    require_git!();
    let template = conflicts_env();
    fake_ai(&template);
    let script = template.home.join("fake-ai.sh");
    let answers = std::fs::read_to_string(&script).unwrap();
    std::fs::write(&script, answers.replace("CONF", "high")).unwrap();
    let env = template.stopped_copy(STOPPED[0]);
    let before = env.stopped_state();
    let others = || {
        let conflicts = env.conflicts();
        conflicts.lines().filter(|l| !l.ends_with("\tc")).map(str::to_owned).collect::<Vec<_>>()
    };
    let expected = others();
    env.ok(&["ai", "resolve", "--yes", "c"]);
    assert_eq!(env.git(&["show", ":c"]), "start\nmain and topic\nend\n");
    assert_eq!((others(), env.conflicts().contains("\tc\n")), (expected, false));
    env.ok(&["undo"]);
    assert_eq!(env.stopped_state(), before);

    env.write("g/1", "lost\n");
    let conflicts = env.conflicts();
    let checkpoints = env.ok(&["checkpoint", "list"]);
    let newest = checkpoints.lines().nth(1).unwrap().split(' ').next().unwrap();
    env.ok(&["checkpoint", "restore", newest, "g/1"]);
    assert_eq!((env.read("g/1").as_deref(), env.conflicts()), (Some("edited\n"), conflicts));
}

/// Rewrites of the index that change nothing in it but what Git remembers for speed. Two files have a new
/// modification time before each.
const REFRESHES: &[&str] = &[
    "status",
    "diff",
    "update-index -q --unmerged --refresh",
    "update-index --index-version 4",
    "update-index --split-index",
    "update-index --force-untracked-cache",
    "update-index --fsmonitor",
];

impl Env {
    /// Make Git (or Veyra, for `veyra …`) write the index again without changing anything in it.
    fn refresh(&self, command: &str) {
        let index = self.git(&["rev-parse", "--absolute-git-dir"]).trim().to_owned() + "/index";
        let before = std::fs::read(&index).unwrap();
        static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let calls = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for file in ["g/2", "d/n"] {
            set_mtime(&self.repo.join(file), long_ago() + std::time::Duration::from_secs(calls));
        }
        // (Git's refresh fails because of the files in conflict.)
        let _ = git_cmd(self, &command.split(' ').collect::<Vec<_>>()).output().unwrap();
        assert!(before != std::fs::read(&index).unwrap(), "`git {command}` didn't write the index");
    }

    fn operations(&self) -> Vec<String> {
        let log: serde_json::Value = serde_json::from_str(&self.ok(&["op", "log", "--json"])).unwrap();
        log.as_array().unwrap().iter().map(|op| op["kind"].as_str().unwrap().to_owned()).collect()
    }
}

/// `git status`, which editors run all the time, writes the index again to remember when files were changed. That
/// is no operation: `undo` and `redo` still mean the user's last command.
#[test]
fn a_refreshed_index_is_no_operation_during_conflicts() {
    require_git!();
    let template = conflicts_env();
    // What stopped, how the index is written again, and what the index is like before.
    let mut cases: Vec<(&[&str], &str, &str)> = Vec::new();
    cases.extend(STOPPED.iter().flat_map(|stop| ["status", "diff"].map(|refresh| (*stop, refresh, ""))));
    cases.extend(REFRESHES.iter().skip(2).map(|refresh| (STOPPED[0], *refresh, "")));
    let kinds = [
        "update-index --skip-worktree g/1", // Version 3.
        "update-index --index-version 4",
        "config core.splitIndex true",
        "config core.untrackedCache true",
    ];
    cases.extend(kinds.map(|kind| (STOPPED[0], "status", kind)));
    let check = |(stop, refresh, kind): &(&[&str], &str, &str)| {
        let case = format!("{stop:?}, {refresh}, {kind}");
        let env = template.stopped_copy(stop);
        if !kind.is_empty() {
            env.steps(&[kind]);
        }
        for (command, undid) in [("mv a z", "mv"), ("add c", "add"), ("reset --hard", "reset")] {
            // The last operation before also is one that the index changes after.
            env.ok(&["checkpoint", "-m", "x"]);
            env.refresh("status");
            let before = env.stopped_state();
            env.ok(&command.split(' ').collect::<Vec<_>>());
            let after = env.stopped_state();
            // `reset --hard` ends the conflicts, and `git update-index` can fail without them.
            let refresh = if undid == "reset" { "status" } else { refresh };
            env.refresh(refresh);
            let said = env.ok(&["undo"]);
            assert!(said.starts_with(&format!("Undid {undid} ")), "{case}, {command}: {said}");
            assert_eq!(env.stopped_state(), before, "{case}, undo {command}");
            env.refresh("status");
            let said = env.ok(&["redo"]);
            assert!(said.starts_with(&format!("Redid {undid} ")), "{case}, {command}: {said}");
            assert_eq!(env.stopped_state(), after, "{case}, redo {command}");
            env.refresh("status");
            env.ok(&["undo"]);
            assert_eq!(env.stopped_state(), before, "{case}, undo {command} again");
        }
        assert!(!env.operations().contains(&"external".to_owned()), "{case}: {:?}", env.operations());
        env.git(&["fsck", "--strict", "--no-dangling"]);
    };
    std::thread::scope(|s| {
        for part in cases.chunks(cases.len().div_ceil(4)) {
            s.spawn(move || part.iter().for_each(check));
        }
    });
}

#[test]
fn a_refreshed_index_is_no_operation_in_a_linked_worktree() {
    require_git!();
    let template = conflicts_env();
    let main = template.copy();
    main.steps(&["worktree add -q ../linked -b linked main"]);
    let tmp = tempfile::tempdir().unwrap();
    let env = Env { repo: main._tmp.path().join("linked"), home: main.home.clone(), _tmp: tmp };
    env.veyra(&["merge", "theirs"]).assert().failure();
    let state = |env: &Env| (env.git(&["ls-files", "-s"]), git_status(env), exact_files(&env.repo));
    let before = state(&env);
    env.ok(&["mv", "a", "z"]);
    let after = state(&env);
    env.refresh("status");
    env.ok(&["undo"]);
    assert_eq!(state(&env), before);
    env.refresh("status");
    env.ok(&["redo"]);
    assert_eq!(state(&env), after);
    assert_eq!(env.operations(), ["redo", "undo", "mv", "merge"]);
}

/// What Git really changes while files are in conflict still is an operation, also if it refreshed the index too.
#[test]
fn what_git_does_during_conflicts_can_be_undone() {
    require_git!();
    let template = conflicts_env();
    // Git's commands, and whether undo and redo bring back exactly the state before and after. (Undoing what was
    // done outside of Veyra leaves the files alone unless HEAD was switched.)
    let commands: &[(&[&str], bool)] = &[
        (&["add c"], true),
        (&["add g/1"], true),
        (&["add -N un"], true),
        (&["rm -q --cached c"], true),
        (&["rm -q --cached a"], true),
        (&["update-index --chmod=+x a"], true),
        (&["update-index --assume-unchanged a"], true),
        (&["update-index --skip-worktree a"], true),
        (&["update-index --assume-unchanged a", "update-index --skip-worktree g/2"], true),
        (&["branch b"], true),
        (&["add -A", "commit -qm x"], true),
        (&["reset -q"], true),
        (&["reset -q --hard"], false),
        (&["checkout -q --theirs -- c", "add c"], false),
    ];
    let check = |(stop, steps, exact): &(&[&str], &[&str], bool)| {
        let case = format!("{stop:?}, {steps:?}");
        let env = template.stopped_copy(stop);
        env.ok(&["add", "f"]);
        env.refresh("status");
        let state = |env: &Env| {
            let refs = env.git(&["for-each-ref", "--exclude=refs/veyra", "--exclude=refs/stash"]);
            if *exact { env.stopped_state() + &refs } else { env.git(&["ls-files", "-s"]) + &refs }
        };
        let before = state(&env);
        env.steps(steps);
        env.refresh("status");
        let after = state(&env);
        assert_ne!(before, after, "{case}");
        let said = env.ok(&["undo"]);
        assert!(said.starts_with("Undid external ") && !said.contains("nothing needed"), "{case}: {said}");
        assert_eq!(state(&env), before, "undo {case}");
        env.refresh("status");
        env.ok(&["redo"]);
        assert_eq!(state(&env), after, "redo {case}");
    };
    let mut cases: Vec<(&[&str], &[&str], bool)> = Vec::new();
    // (A rebase that stopped keeps notes that aren't part of this.)
    for stop in [STOPPED[0], STOPPED[1], STOPPED[4]] {
        cases.extend(commands.iter().map(|(steps, exact)| (stop, *steps, *exact)));
    }
    std::thread::scope(|s| {
        for part in cases.chunks(cases.len().div_ceil(4)) {
            s.spawn(move || part.iter().for_each(check));
        }
    });

    // A merge that Git starts.
    let env = template.copy();
    env.ok(&["checkpoint", "-m", "x"]);
    let index = env.git(&["ls-files", "-s"]);
    assert!(!git_cmd(&env, &["merge", "theirs"]).output().unwrap().status.success());
    let stopped = env.git(&["ls-files", "-s"]);
    env.refresh("status");
    env.ok(&["undo"]);
    assert_eq!((env.git(&["ls-files", "-s"]), env.repo.join(".git/MERGE_HEAD").exists()), (index, false));
    env.ok(&["redo"]);
    assert_eq!((env.git(&["ls-files", "-s"]), env.repo.join(".git/MERGE_HEAD").exists()), (stopped, true));

    // A file that rerere stages, as it was resolved before.
    let env = template.copy();
    let rerere = |args: &str| {
        let args = format!("-c rerere.enabled=true -c rerere.autoupdate=true {args}");
        git_cmd(&env, &args.split(' ').collect::<Vec<_>>()).output().unwrap()
    };
    rerere("merge theirs");
    env.steps(&["c=resolved", "add c"]);
    rerere("rerere");
    env.steps(&["reset -q --hard"]);
    env.veyra(&["merge", "theirs"]).assert().failure();
    let conflicts = env.conflicts();
    rerere("rerere");
    assert!(conflicts.contains("\tc\n") && !env.conflicts().contains("\tc\n"));
    env.refresh("status");
    assert!(env.ok(&["undo"]).starts_with("Undid external "));
    assert_eq!(env.conflicts(), conflicts);
}

/// Earlier versions recorded such rewrites of the index. These entries in the journal don't get in the way.
#[test]
fn recorded_refreshes_of_the_index_are_passed_over() {
    require_git!();
    let template = conflicts_env();
    let env = template.stopped_copy(STOPPED[0]);
    let before = env.stopped_state();
    env.ok(&["mv", "a", "z"]);
    let after = env.stopped_state();
    let journal = env.repo.join(".git/veyra/oplog.jsonl");
    let mut count = 0;
    let mut record_refresh = || {
        env.refresh("status");
        let mut text = std::fs::read_to_string(&journal).unwrap();
        let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        count += 1;
        let mut op = serde_json::json!({
            "id": format!("{count:016x}"), "time": last["time"], "command": "(outside Veyra, e.g. plain git)",
            "kind": "external", "summary": "repository changed outside Veyra", "worktree_changes": 0,
            "before": last["after"], "after": last["after"],
        });
        for view in ["before", "after"] {
            op[view].as_object_mut().unwrap().remove("worktree");
        }
        op["after"]["index_blob"] = env.git(&["hash-object", "-w", ".git/index"]).trim().into();
        assert_ne!(op["before"], op["after"]);
        text.push_str(&format!("{op}\n"));
        std::fs::write(&journal, text).unwrap();
    };
    record_refresh();
    record_refresh();
    let log = env.ok(&["op", "log"]);
    assert!(log.lines().any(|l| l.contains("move a → z") && l.contains("← undo")), "{log}");
    assert!(env.ok(&["undo"]).starts_with("Undid mv "));
    assert_eq!(env.stopped_state(), before);
    record_refresh();
    let log = env.ok(&["op", "log"]);
    assert!(log.lines().any(|l| l.contains("move a → z") && l.contains("← redo")), "{log}");
    assert!(env.ok(&["redo"]).starts_with("Redid mv "));
    assert_eq!(env.stopped_state(), after);
    // One can still be named.
    assert!(env.ok(&["undo", "--op", "0000000000000002"]).contains("nothing needed to change"));
    assert_eq!(env.stopped_state(), after);
}

/// Undoing says that nothing changed only if that is so, and doesn't bring back a mark the user took off since.
#[test]
fn undo_says_what_it_changed_of_a_stopped_operation() {
    require_git!();
    let template = conflicts_env();
    for (stop, quit, file) in [
        (STOPPED[0], "merge --quit", "MERGE_HEAD"),
        (STOPPED[1], "cherry-pick --quit", "CHERRY_PICK_HEAD"),
        (STOPPED[3], "revert --quit", "REVERT_HEAD"),
    ] {
        let env = template.stopped_copy(stop);
        env.ok(&["checkpoint", "-m", "x"]);
        let there = || env.repo.join(".git").join(file).exists();
        env.steps(&[quit]);
        assert!(!there());
        let said = env.ok(&["undo"]);
        assert!(there() && said.contains("in progress") && !said.contains("nothing needed"), "{said}");
        let said = env.ok(&["redo"]);
        assert!(!there() && said.contains("in progress") && !said.contains("nothing needed"), "{said}");
    }

    let env = template.copy();
    env.steps(&["update-index --assume-unchanged a"]);
    env.veyra(&["merge", "theirs"]).assert().failure();
    let conflicts = env.conflicts();
    env.ok(&["add", "-A"]);
    env.steps(&["update-index --no-assume-unchanged a"]);
    env.ok(&["undo"]);
    assert_eq!(env.conflicts(), conflicts);
    assert!(env.git(&["ls-files", "-v"]).contains("H a\n"));
}

/// A split index has most entries in another file. What the journal saves of it must have them all: `undo` made
/// files in conflict look deleted when it didn't find them there.
#[test]
fn undo_keeps_the_conflicts_of_a_split_index() {
    require_git!();
    let env = conflicts_env().stopped_copy(STOPPED[0]);
    env.steps(&["config core.splitIndex true"]);
    env.refresh("status");
    let (conflicts, index) = (env.conflicts(), env.git(&["ls-files", "-s"]));
    assert!(std::fs::read(env.repo.join(".git/index")).unwrap().windows(4).any(|w| w == b"link"));
    env.ok(&["mv", "a", "z"]);
    let moved: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    env.steps(&["g/2=later", "add g/2"]);
    env.refresh("status");
    env.ok(&["undo", "--op", moved[0]["id"].as_str().unwrap()]);
    assert_eq!(env.conflicts(), conflicts);
    env.steps(&["reset -q -- g/2"]);
    assert_eq!(env.git(&["ls-files", "-s"]), index);
}

/// `rm` removes, keeps and refuses what `git rm` does, says the same, and can be undone and redone.
#[test]
fn rm_removes_and_refuses_what_git_does() {
    require_git!();
    const STAGED_AND_EDITED: &[&str] = &["f=staged", "add f", "f=mine"];
    // A directory with an untracked file took the place of the file.
    const REPLACED: &[&str] = &["!f", "f/mine=mine"];
    const REPLACED_X: &[&str] = &["!x", "x/mine=mine"];
    const SKIPPED: &[&str] = &["update-index --skip-worktree f"];
    const SKIPPED_AND_GONE: &[&str] = &["update-index --skip-worktree f", "!f"];
    const SPARSE: &[&str] = &["sparse-checkout set swap"];
    let cases: &[(&[&str], &str)] = &[
        (&[], "rm f"),
        (&[], "rm -r d"),
        (&[], "rm d"),
        (&[], "rm nowhere f"),
        // The file is gone already: there is nothing to lose, whatever is staged.
        (&["!f"], "rm f"),
        (&["f=staged", "add f", "!f"], "rm f"),
        (&["n=n", "add n", "!n"], "rm n"),
        (&["n=n", "add -N n", "!n"], "rm n"),
        (&["!f"], "rm f new"),
        (&["!f", "new=mine"], "rm f new"),
        (&["!d/a"], "rm -r d"),
        (&["!d/a", "!d/new"], "rm -r d"),
        (&["!d/a", "!d/new"], "rm d"),
        (&["!d/a"], "rm d/*"),
        (&["!d/a"], "-C d rm a"),
        (&["!d/a"], "-C d rm a new"),
        (&["!swap/in"], "-C swap rm -r ."),
        (&["update-index --assume-unchanged f", "!f"], "rm f"),
        (&["!f"], "rm --cached f"),
        (&["f=staged", "add f", "!f"], "rm --cached f"),
        // A file with changes stays.
        (&["f=mine"], "rm f"),
        (&["f=mine"], "rm f new"),
        (&["f=mine"], "rm -f f"),
        (&["f=staged", "add f"], "rm f"),
        (&["n=n", "add n"], "rm n"),
        (&["n=n", "add -N n"], "rm n"),
        (&["f=staged", "add f", "f=two"], "rm f"),
        (&["f=mine"], "rm --cached f"),
        (&["f=staged", "add f"], "rm --cached f"),
        (&["n=n", "add n"], "rm --cached n"),
        (&["n=n", "add -N n"], "rm --cached n"),
        // What is staged is in no file and no commit.
        (STAGED_AND_EDITED, "rm --cached f"),
        (STAGED_AND_EDITED, "rm --cached f new"),
        (STAGED_AND_EDITED, "rm --cached -f f"),
        (STAGED_AND_EDITED, "rm f"),
        (&["f=staged", "add f", "f=two"], "rm --cached f"),
        (&["n=n", "add n", "n=mine"], "rm --cached n"),
        (&["rm -q --cached f", "f=mine", "add -N f"], "rm --cached f"),
        // Untracked files are never deleted: neither those in the place of a file, nor one in the place of a
        // directory.
        (REPLACED, "rm f"),
        (REPLACED, "rm -f f"),
        (REPLACED, "rm f new"),
        (REPLACED, "rm --cached f"),
        (&["f=staged", "add f", "!f", "f/mine=mine"], "rm f"),
        (&["f=staged", "add f", "!f", "f/mine=mine"], "rm --cached f"),
        (REPLACED_X, "rm f x"),
        (REPLACED_X, "rm -f f x"),
        (REPLACED_X, "rm -n x"),
        (&["rm -rq d", "d=mine", "reset -q"], "rm -r d"),
        (&["rm -rq d", "d=mine", "reset -q"], "rm d/a"),
        // Conflicts: removing the file resolves it, and other conflicts stay.
        (&["merge side"], "rm c"),
        (&["merge side"], "rm --cached c"),
        (&["merge side"], "rm f"),
        // Outside the sparse checkout, or marked so.
        (SKIPPED, "rm f"),
        (SKIPPED, "rm -f f"),
        (SKIPPED, "rm --cached f"),
        (SKIPPED, "rm --sparse f"),
        (SKIPPED, "rm --sparse --cached f"),
        (SKIPPED, "rm nowhere f"),
        (SKIPPED, "rm --ignore-unmatch f"),
        (SKIPPED, "rm --ignore-unmatch f new"),
        (SKIPPED_AND_GONE, "rm f"),
        (SKIPPED_AND_GONE, "rm --sparse f"),
        (&["update-index --skip-worktree f", "new=mine"], "rm f new"),
        (&["update-index --skip-worktree d/a"], "rm -r d"),
        (&["update-index --skip-worktree d/a"], "rm d"),
        (&["update-index --skip-worktree d/a"], "rm d/*"),
        (SPARSE, "rm -r d"),
        (SPARSE, "rm d"),
        (SPARSE, "rm d/a"),
        (SPARSE, "rm --cached d/a"),
        (SPARSE, "rm -r ."),
        (SPARSE, "rm --sparse -r d"),
        (SPARSE, "rm --sparse --cached d/a"),
        (&["sparse-checkout set swap", "d/a=new a"], "rm d/a"),
        (&["sparse-checkout set swap", "e/n=n", "add --sparse e/n"], "rm --cached e/n"),
        // Options that change what is said, not what is done, and the other way round.
        (&[], "rm -q f"),
        (&[], "rm --quiet --cached -r d"),
        (&[], "rm -n f"),
        (&[], "rm --dry-run -r d f"),
        (&[], "rm -n -q f"),
        (&[], "rm -n d"),
        (&["!f"], "rm -n f"),
        (&["f=mine"], "rm -n f"),
        (&["f=mine"], "rm -n -f f"),
        (STAGED_AND_EDITED, "rm -n --cached f"),
        (SKIPPED, "rm -n f"),
        (&[], "rm --ignore-unmatch nowhere"),
        (&[], "rm --ignore-unmatch nowhere/*"),
        (&[], "rm --ignore-unmatch nowhere f"),
        (&[], "rm --ignore-unmatch d"),
        (&["f=mine"], "rm --ignore-unmatch f"),
    ];
    let template = old_and_new_env();
    assert_all(cases, |(before, command)| {
        // (`undo` doesn't know that a file with the skip-worktree mark was missing, and writes it.)
        let undo = *before != SKIPPED_AND_GONE;
        let redo = !before.contains(&"merge side");
        template.differs_from_git(before, command, &Compare { undo, output: true, redo, ..Compare::default() })
    });
    // Like `add` with ignored paths: the other arguments are done, but it's a failure.
    let partly: &[(&[&str], &str)] = &[(SKIPPED, "rm f new"), (SPARSE, "rm -r d swap"), (SPARSE, "rm d f")];
    assert_all(partly, |(before, command)| {
        template.differs_from_git(before, command, &Compare { partly: true, ..Compare::default() })
    });
}

#[test]
fn rm_says_why_it_refuses() {
    require_git!();
    let template = old_and_new_env();
    for (before, command, why) in [
        (&["f=staged", "add f", "f=mine"] as &[&str], "rm --cached f", "both the file and HEAD"),
        (&["update-index --skip-worktree f"], "rm f new", "--sparse"),
        (&["!f", "f/mine=mine"], "rm f", "'f' is a directory now"),
        (&["f=mine"], "rm f", "local changes"),
    ] {
        let env = template.copy();
        env.steps(before);
        let args: Vec<&str> = command.split(' ').collect();
        env.veyra(&args).assert().code(1).stderr(predicate::str::contains(why));
    }
    // Git deletes a changed file with the skip-worktree mark. Its changes don't show in `status`.
    let env = template.copy();
    env.steps(&["update-index --skip-worktree f", "f=mine"]);
    env.veyra(&["rm", "--sparse", "f"]).assert().failure().stderr(predicate::str::contains("local changes"));
    assert_eq!(env.read("f").as_deref(), Some("mine\n"));
    env.ok(&["rm", "--sparse", "-f", "f"]);
    env.ok(&["undo"]);
    assert_eq!(env.read("f").as_deref(), Some("mine\n"));
    assert!(env.git(&["ls-files", "-v"]).contains("S f\n"));
}

/// Only an `rm` that removes something is an operation that `undo` can take back.
#[test]
fn rm_that_removes_nothing_is_not_journaled() {
    require_git!();
    let env = old_and_new_env().copy();
    env.steps(&["update-index --skip-worktree x"]);
    env.ok(&["rm", "same"]);
    let journal = || std::fs::read(env.repo.join(".git/veyra/oplog.jsonl")).unwrap();
    let (before, entries, refs) = (env.marked_state(), journal(), env.git(&["for-each-ref"]));
    for command in
        ["rm -n f", "rm -n -r -f d", "rm -n x", "rm --ignore-unmatch nowhere", "rm --ignore-unmatch x", "rm x"]
    {
        env.veyra(&command.split(' ').collect::<Vec<_>>()).output().unwrap();
        assert_eq!(env.marked_state(), before, "{command}");
        assert!(journal() == entries, "{command}");
        assert_eq!(env.git(&["for-each-ref"]), refs, "{command}");
    }
    env.ok(&["undo"]);
    assert_eq!(env.read("same").as_deref(), Some("same\n"));
}

#[test]
fn rm_reads_paths_from_a_file_like_git() {
    require_git!();
    let cases: &[(&str, &str)] = &[
        ("f\nd/a\n", ""),
        ("f\nd/a", ""),
        ("f\r\nd/a\r\n", ""),
        ("\"f\"\n\"d/\\141\"\n", ""),
        ("d/*\n", ""),
        ("f\n\nd/a\n", ""),
        ("nowhere\n", ""),
        ("nowhere\nf\n", "--ignore-unmatch"),
        ("", ""),
        ("", "--ignore-unmatch"),
        ("\"f\n", ""),
        ("\"\\q\"\n", ""),
        (" f\n", ""),
        ("f\0d/a\0", "--pathspec-file-nul"),
        ("f\0d/a", "--pathspec-file-nul"),
        ("\"f\"\0", "--pathspec-file-nul"),
        ("f\n", "--pathspec-file-nul"),
        ("f\n", "new"),
    ];
    let template = old_and_new_env();
    assert_all(cases, |(list, more)| {
        let results = [false, true].map(|veyra| {
            let env = template.copy();
            std::fs::write(env.repo.join("../list"), list).unwrap();
            let mut args = vec!["rm", "--pathspec-from-file=../list"];
            args.extend(more.split(' ').filter(|a| !a.is_empty()));
            let out = tool(&env, veyra, &args).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            ((out.status.success(), env.marked_state(), out.stdout), said)
        });
        let [git, veyra] = &results;
        (git.0 != veyra.0).then(|| format!("{list:?} {more}:\nveyra {veyra:?}\ngit   {git:?}"))
    });

    // From standard input, and relative to the current directory.
    let env = template.copy();
    std::fs::write(env.repo.join("list"), "a\n").unwrap();
    let list = std::fs::File::open(env.repo.join("list")).unwrap();
    env.veyra(&["-C", "d", "rm", "--pathspec-from-file=-"]).stdin(list).assert().success().stdout("rm 'd/a'\n");
    env.ok(&["undo"]);
    let out = env.veyra(&["rm", "--pathspec-from-file", "../list"]).current_dir(env.repo.join("d")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "rm 'd/a'\n");
    env.veyra(&["rm", "--pathspec-from-file=missing"]).assert().failure();
    env.veyra(&["rm", "--pathspec-file-nul", "f"]).assert().failure();
    env.veyra(&["rm"]).assert().code(2);
}

/// `restore` and its relatives name what matches nothing and then change nothing, whatever else is named.
#[test]
fn restore_refuses_paths_that_match_nothing_like_git() {
    require_git!();
    const EDITED: &[&str] = &["f=mine", "d/a=mine", "un=un"];
    const STAGED: &[&str] = &["f=mine", "d/a=mine", "add .", "un=un"];
    const SKIPPED: &[&str] = &["update-index --skip-worktree f", "new=mine"];
    const SKIPPED_AND_GONE: &[&str] = &["update-index --skip-worktree f", "!f", "new=mine"];
    const SPARSE: &[&str] = &["sparse-checkout set swap", "new=mine"];
    const MERGE: &[&str] = &["merge side"];
    let cases: &[(&[&str], &str)] = &[
        (EDITED, "restore f nowhere"),
        (EDITED, "restore nowhere f"),
        (EDITED, "restore nowhere"),
        (EDITED, "restore f zz*"),
        (EDITED, "restore f d/zz*"),
        (EDITED, "restore . nowhere"),
        (EDITED, "restore f un"),
        (EDITED, "restore f gone"),
        (EDITED, "-C d restore a nowhere"),
        (EDITED, "-C d restore a ../nowhere"),
        (EDITED, "checkout -- f nowhere"),
        (EDITED, "checkout -- nowhere f"),
        (EDITED, "restore --source=old f nowhere"),
        (EDITED, "restore -S -W f nowhere"),
        (EDITED, "restore --source=old -S -W f nowhere"),
        (STAGED, "restore --staged f nowhere"),
        (STAGED, "restore --staged nowhere f"),
        (STAGED, "restore --staged nowhere"),
        (STAGED, "restore --staged f un"),
        (STAGED, "restore --staged f gone"),
        (STAGED, "restore --staged f zz*"),
        (STAGED, "restore --source=old --staged f nowhere"),
        (STAGED, "restore -S -W f nowhere"),
        (STAGED, "restore -S -W f un"),
        // What only the commit or only the index has does match.
        (EDITED, "restore --source=old f gone"),
        (EDITED, "restore --source=old f new"),
        (STAGED, "restore --source=old --staged f gone new"),
        (EDITED, "restore f f d/a"),
        (EDITED, "restore d d/a"),
        (EDITED, "restore same f"),
        (STAGED, "restore --staged same f"),
        (EDITED, "restore f*"),
        // A staged deletion isn't in the index.
        (&["rm -q f", "new=mine"], "restore new f"),
        (&["rm -q f", "new=mine"], "restore -S -W new f"),
        // As in Git, what is marked as not being in the working tree doesn't match while the index has this version.
        (SKIPPED, "restore f"),
        (SKIPPED, "restore new f"),
        (SKIPPED, "restore ."),
        (SKIPPED, "restore --staged f"),
        (SKIPPED, "restore -S -W f"),
        (SKIPPED, "restore -S -W new f"),
        (SKIPPED_AND_GONE, "restore f"),
        (SKIPPED_AND_GONE, "restore new f"),
        (SKIPPED_AND_GONE, "restore ."),
        (SKIPPED_AND_GONE, "restore --staged f"),
        (SKIPPED_AND_GONE, "restore -S -W f"),
        (SKIPPED_AND_GONE, "restore --source=HEAD f"),
        (SKIPPED_AND_GONE, "restore --source=old f"),
        (SKIPPED_AND_GONE, "restore --source=old -S -W f"),
        (SKIPPED_AND_GONE, "checkout -- f"),
        (SPARSE, "restore d"),
        (SPARSE, "restore new d"),
        (SPARSE, "restore --staged d"),
        (SPARSE, "restore -S -W d"),
        (SPARSE, "restore -S -W new d"),
        // In conflict.
        (MERGE, "restore c"),
        (MERGE, "restore f c"),
        (MERGE, "restore --staged f c"),
        (MERGE, "restore -S -W nowhere c"),
    ];
    let template = old_and_new_env();
    assert_all(cases, |(before, command)| {
        // (`undo` doesn't know that a file with the skip-worktree mark was missing, and writes it.)
        let undo = *before != SKIPPED_AND_GONE;
        template.differs_from_git(before, command, &Compare { undo, redo: *before != MERGE, ..Compare::default() })
    });

    // All that match nothing are named. `unstage` and `discard` are other names for `restore`.
    for (before, command) in [
        (EDITED, "restore f nowhere zz*"),
        (EDITED, "discard nowhere f zz*"),
        (EDITED, "checkout -- nowhere zz* f"),
        (EDITED, "restore -S -W f nowhere zz*"),
        (STAGED, "restore --staged nowhere f zz*"),
        (STAGED, "unstage f nowhere zz*"),
    ] {
        let env = template.copy();
        env.steps(before);
        let start = env.marked_state();
        let args: Vec<&str> = command.split(' ').collect();
        let named = predicate::str::contains("'nowhere'").and(predicate::str::contains("'zz*'"));
        let stderr =
            named.and(predicate::str::contains("did not match any")).and(predicate::str::contains("'f'").not());
        env.veyra(&args).assert().code(1).stderr(stderr).stdout("");
        assert_eq!(env.marked_state(), start, "{command}");
        assert_eq!(
            env.ok(&["op", "log"]).lines().filter(|l| l.contains("restore") || l.contains("unstage")).count(),
            0
        );
    }
}

/// Relatives of `restore` that aren't Git's, and `archive`, which went on without what it didn't find.
#[test]
fn other_commands_refuse_paths_that_match_nothing() {
    require_git!();
    let env = old_and_new_env().copy();
    env.steps(&["f=mine", "un=un"]);
    env.ok(&["checkpoint", "-m", "x"]);
    let id: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let id = id[0]["id"].as_str().unwrap().to_owned();
    env.steps(&["f=later", "un=later"]);
    let before = env.marked_state();
    let refused = predicate::str::contains("'nowhere'").or(predicate::str::contains(" nowhere"));
    env.veyra(&["checkpoint", "restore", &id, "f", "nowhere"]).assert().code(1).stderr(refused);
    assert_eq!(env.marked_state(), before);
    env.ok(&["checkpoint", "restore", &id, "f", "un"]);
    assert_eq!((env.read("f").as_deref(), env.read("un").as_deref()), (Some("mine\n"), Some("un\n")));

    fn archive<'a>(paths: &[&'a str]) -> Vec<&'a str> {
        [&["archive", "HEAD", "-o", "../out.tar"], paths].concat()
    }
    let stderr = predicate::str::contains("pathspec 'nowhere' did not match any");
    assert!(
        !git_cmd(&env, &["archive", "-o", "../git.tar", "HEAD", "f", "nowhere"]).output().unwrap().status.success()
    );
    env.veyra(&archive(&["f", "nowhere"])).assert().code(1).stderr(stderr);
    assert!(!env.repo.join("../out.tar").exists());
    env.ok(&archive(&["f", "d"]));
    assert!(env.repo.join("../out.tar").exists());
}

/// `restore --staged --worktree` makes both like the source: files that it doesn't have go, if they are tracked.
#[test]
fn restore_of_index_and_files_removes_what_the_source_lacks() {
    require_git!();
    const STAGED: &[&str] = &["q=q", "add q"];
    const EDITED: &[&str] = &["q=q", "add q", "q=mine"];
    const BESIDE: &[&str] = &["d/q=q", "add d/q", "d/u=untracked", "u=untracked"];
    const INTENT: &[&str] = &["q=q", "add -N q"];
    const MERGE: &[&str] = &["merge side"];
    let cases: &[(&[&str], &str)] = &[
        (&[], "restore --source=old -S -W d"),
        (&[], "restore --source=old -S -W d/new"),
        (&[], "restore --source=old -S -W d/*"),
        (&[], "restore --source=old -S -W new"),
        (&[], "restore --source=old -S -W new f gone"),
        (&[], "restore --source=old -S -W ."),
        (&[], "restore --source=old --staged --worktree swap"),
        (&[], "restore --source=old -S -W swap/in"),
        (&["switch -q --detach old"], "restore --source=new -S -W swap"),
        (&[], "-C d restore --source=old -S -W ."),
        (&["d/new=mine"], "restore --source=old -S -W d"),
        (&["d/new=staged", "add d/new", "d/new=mine"], "restore --source=old -S -W d"),
        (&["rm -q --cached d/new"], "restore --source=old -S -W d"),
        (&["!d/new"], "restore --source=old -S -W d"),
        (STAGED, "restore -S -W q"),
        (STAGED, "restore -S -W q f"),
        (STAGED, "restore -S -W ."),
        (STAGED, "restore --source=old -S -W q"),
        (EDITED, "restore -S -W q"),
        (EDITED, "restore -S -W ."),
        (&["q=q", "add q", "!q"], "restore -S -W q"),
        (&["q=q", "add q", "!q", "q/mine=mine"], "restore -S -W q"),
        (&["q/q=q", "q/u=u", "add q/q"], "restore -S -W q"),
        (BESIDE, "restore -S -W d"),
        (BESIDE, "restore -S -W ."),
        (BESIDE, "restore -S -W d/q"),
        (BESIDE, "-C d restore -S -W ."),
        (BESIDE, "restore --source=old -S -W ."),
        (&["mv f q"], "restore -S -W ."),
        (&["mv f q"], "restore -S -W q"),
        (&["mv f q", "q=mine"], "restore -S -W f"),
        (&["rm -q f"], "restore -S -W f"),
        (&["rm -q --cached f", "f=mine"], "restore -S -W f"),
        (&["rm -rq d", "d=mine", "add d"], "restore -S -W ."),
        (&["f=staged", "add f", "f=mine"], "restore -S -W f"),
        (&["f=staged", "add f", "f=two"], "restore -S -W f"),
        (&["gone=mine"], "restore --source=old -S -W gone"),
        // Only one of the two: the other stays.
        (STAGED, "restore -S q"),
        (STAGED, "restore -S ."),
        (EDITED, "restore -W q"),
        (EDITED, "restore --source=HEAD -W q"),
        (BESIDE, "restore --source=HEAD d"),
        // Only going to be added.
        (INTENT, "restore -S -W q"),
        (INTENT, "restore -S -W ."),
        (INTENT, "restore -S q"),
        // Conflicts of other files stay.
        (MERGE, "restore -S -W c"),
        (MERGE, "restore --source=old -S -W c new"),
        (MERGE, "restore --source=old -S -W new"),
        (MERGE, "restore --source=old -S -W ."),
        // Marks.
        (&["q=q", "add q", "update-index --skip-worktree q"], "restore -S -W q"),
        (&["q=q", "add q", "update-index --skip-worktree q", "f=mine"], "restore -S -W ."),
        (&["q=q", "add q", "update-index --skip-worktree q"], "restore -S q"),
        (&["q=q", "add q", "update-index --skip-worktree q", "f=mine", "add f"], "restore -S ."),
        (&["q=q", "add q", "update-index --assume-unchanged q", "q=mine"], "restore -S -W q"),
        (&["update-index --assume-unchanged same", "f=mine"], "restore -S -W ."),
        (&["update-index --skip-worktree f", "f=mine"], "restore --source=old -S -W f"),
        (&["sparse-checkout set swap", "swap/q=q", "add swap/q"], "restore -S -W swap"),
    ];
    let template = old_and_new_env();
    assert_all(cases, |(before, command)| {
        // (A look with `git status` at an index with conflicts counts as a change, which ends redo.)
        template.differs_from_git(before, command, &Compare { redo: *before != MERGE, ..Compare::default() })
    });

    // Outside the sparse checkout, Veyra changes only the index. (Git writes such a file if its version changes.)
    let env = template.copy();
    env.steps(&["sparse-checkout set swap"]);
    let before = env.marked_state();
    env.ok(&["restore", "--source=old", "-S", "-W", "d"]);
    assert_eq!(env.git(&["status", "--short"]), "M  d/a\nA  d/gone\n");
    assert!(!env.repo.join("d").exists());
    env.ok(&["undo"]);
    assert_eq!(env.marked_state(), before);
}

/// `restore -S -W` is one operation that says each path once, and `undo` brings back the file, the staged version
/// and the directory.
#[test]
fn restore_of_index_and_files_is_one_operation() {
    require_git!();
    let template = old_and_new_env();
    let env = template.copy();
    env.steps(&["f=staged", "add f", "f=mine", "p/q/r=staged", "add p", "p/q/r=mine", "u=untracked"]);
    let before = env.marked_state();
    let said = env.ok(&["restore", "-S", "-W", "f", "p"]);
    let paths: Vec<&str> = said.lines().filter(|l| l.starts_with("restored ")).collect();
    assert_eq!(paths, ["restored f", "restored p/q/r"], "{said}");
    assert_eq!(env.operations(), ["restore"]);
    assert!(!env.repo.join("p").exists(), "directories left empty go");
    assert_eq!(env.git(&["status", "--porcelain"]), "?? u\n");
    let after = env.marked_state();
    env.ok(&["undo"]);
    assert_eq!(env.marked_state(), before);
    assert_eq!((env.read("p/q/r").as_deref(), env.git(&["show", ":p/q/r"])), (Some("mine\n"), "staged\n".to_owned()));
    env.ok(&["redo"]);
    assert_eq!(env.marked_state(), after);
    // Nothing is left to do.
    assert!(env.ok(&["restore", "-S", "-W", "."]).contains("nothing to restore"));

    // Line endings are what they were.
    let env = template.copy();
    std::fs::write(env.repo.join("q"), "a\r\nb\n").unwrap();
    env.steps(&["add q"]);
    env.ok(&["restore", "-S", "-W", "q"]);
    assert!(!env.repo.join("q").exists());
    env.ok(&["undo"]);
    assert_eq!(std::fs::read(env.repo.join("q")).unwrap(), b"a\r\nb\n");
}

/// What a checkpoint doesn't have can't be brought back, so `restore -S -W` doesn't delete or overwrite it.
#[test]
fn restore_of_index_and_files_loses_nothing() {
    require_git!();
    let template = old_and_new_env();
    let large = "x".repeat(3000);
    for (config, before, command) in [
        ("veyra.checkpointMaxFileSize 2000", &["q=q", "add q"][..], "restore -S -W q"),
        ("veyra.checkpointMaxFileSize 2000", &["q=q", "add q"], "restore -S -W ."),
        ("veyra.checkpointExclude q", &["q=q", "add q"], "restore -S -W q f"),
        ("veyra.checkpointExclude q*", &["q=q", "add q"], "restore -S -W ."),
        ("user.x y", &["rm -q --cached same", "commit -qm x"], "restore --source=old -S -W same f"),
    ] {
        let env = template.copy();
        std::fs::create_dir_all(env.repo.join(".git/info")).unwrap();
        std::fs::write(env.repo.join(".git/info/exclude"), "same\n").unwrap();
        env.steps(&[&format!("config {config}")]);
        env.steps(before);
        env.steps(&["f=mine"]);
        let file = if before.contains(&"add q") { "q" } else { "same" };
        env.write(file, &large);
        let state = env.marked_state();
        let command: Vec<&str> = command.split(' ').collect();
        if !config.contains("Exclude") {
            // It is saved.
            env.ok(&command);
            assert_ne!(env.read(file).as_deref(), Some(large.as_str()));
            env.ok(&["undo"]);
            assert_eq!(env.marked_state(), state, "{config}, {command:?}");
            continue;
        }
        let stderr = predicate::str::contains("veyra undo").and(predicate::str::contains(format!("    {file}\n")));
        env.veyra(&command).assert().code(1).stderr(stderr);
        assert_eq!(env.marked_state(), state, "{config}, {command:?}");
        // Other files can be restored.
        env.ok(&["restore", "-S", "-W", "f"]);
        assert_eq!(env.read("f").as_deref(), Some("two\n"));
    }
    // What is staged is always saved.
    let env = template.copy();
    env.steps(&["config veyra.checkpointMaxFileSize 2000"]);
    env.write("q", &large);
    env.steps(&["add q"]);
    env.ok(&["restore", "-S", "-W", "q"]);
    assert!(!env.repo.join("q").exists());
    env.ok(&["undo"]);
    assert_eq!(env.read("q").as_deref(), Some(large.as_str()));

    // Untracked files in the place of a file: nothing happens at all.
    for command in ["restore --source=old -S -W swap f", "restore --source=old swap f"] {
        let env = template.copy();
        env.steps(&["f=mine", "swap/mine=mine"]);
        let state = env.marked_state();
        env.veyra(&command.split(' ').collect::<Vec<_>>())
            .assert()
            .code(1)
            .stderr(predicate::str::contains("swap/mine"));
        assert_eq!(env.marked_state(), state, "{command}");
    }
}

/// The repository that pathspec magic is tested in. The tag `old` and `main` differ in every file. All have staged
/// changes and others in the worktree, and there are untracked files, some in directories of their own.
fn magic_env() -> Env {
    const FILES: [&str; 10] = ["f", "g", "G.rs", "a.rs", "d/f", "d/g", "d/s/f", "d/[id]/p", "d/i/p", "(g)/p"];
    let env = Env::new();
    env.git(&["config", "maintenance.auto", "false"]);
    env.git(&["config", "gc.auto", "0"]);
    let write_all = |content: &str| FILES.iter().for_each(|file| env.write(file, &format!("{content}\n")));
    write_all("old");
    env.steps(&["gone=old", "d/gone=old", "add .", "commit -qm old", "tag old", "rm -q gone d/gone"]);
    write_all("new");
    env.steps(&["add .", "commit -qm new", "f=f", "commit -qam f", "d/f=df", "commit -qam d/f"]);
    write_all("staged");
    env.steps(&["add ."]);
    write_all("mine");
    env.steps(&["u=u", "d/u=u", "n/keep=u", "n/x=u", "n/s/keep=u", "n/s/y=u", "d/n/x=u"]);
    env
}

/// Exclusions and the other pathspec magic select what they select in Git, also in a directory, in every command
/// that changes something.
#[test]
fn pathspec_magic_selects_what_it_does_in_git() {
    require_git!();
    let template = magic_env();
    let both = [
        // Whatever the order, exclusions are taken from what the others select.
        ("", ". :!f"),
        ("", ":^f ."),
        ("", ". :!d :(exclude)g"),
        ("d", ".. :!f"),
        ("d", ".. :!../f"),
        ("d", ":/ :/!d/f"),
        // What doesn't exist, and names that are also patterns.
        ("", ". :!nope"),
        ("", ". :!d/[id]/p"),
        ("", ". :!(g)"),
        ("", ". :!*.rs"),
        ("", ". :(exclude,glob)*"),
        ("", ". :!*/s"),
        // Only exclusions.
        ("", ":!f"),
        ("d", ":!f"),
        ("d", ":(top,exclude)f :!s"),
        ("", ":!"),
        // What selects only files that are left out is no mistake, but a name that doesn't exist is.
        ("", "f :!f"),
        ("", "d/f f :!d"),
        ("", "f nope :!f"),
        ("", "nope :!nope"),
        ("", "f :(glob)nope*"),
        // The others.
        ("d", ":/f"),
        ("d", ":f"),
        ("d", ":"),
        ("d", ":/"),
        ("", ":(icase)F :(icase)g.RS"),
        ("d", ":(top,icase)D/F"),
        ("", ":(glob)*"),
        ("", ":(glob)d/*"),
        ("", ":(glob)**/f"),
        ("d", ":(literal)[id]/p"),
        ("", ":(literal)*.rs"),
        ("", ":(top)d/s"),
    ];
    let commands = ["restore", "restore --staged", "restore --source=old -S -W", "checkout old --", "add", "rm -rfq"];
    let more: [(&str, &str); 27] = [
        ("", "restore --source=old . :!f :!d"),
        ("", "restore --source=old d :!d/gone"),
        ("", "discard . :!f"),
        ("", "unstage . :!f"),
        ("d", "reset -- :!f"),
        ("", "reset -- f :!f"),
        ("", "checkout :!f"),
        ("", "checkout . :!f"),
        ("", "checkout old :!f"),
        ("", "checkout :/d :!d/f"), // `:/d` is also a commit.
        ("", "checkout -- f g :!f"),
        ("", "reset :!f"),
        ("", "reset :/f"),
        ("", "rm -rfq --cached . :!f"),
        ("", "rm -fq f g :!f"),
        ("", "rm -fq d :!d"), // Refused without -r, as always.
        ("", "rm -fq :!f"),
        ("", "rm -fq :(top,icase)D"),
        ("", "clean -fdq . :!n :!u"),
        ("d", "clean -fdq :!u"),
        ("", "clean -fdq :(glob)**/x"),
        ("", "add -A . :!n/keep"),
        // A pattern that matches an untracked directory.
        ("", "add . :(exclude,glob)n/*"),
        ("", "add :(exclude,glob)*/*"),
        ("", "add n/s :!n/?"),
        ("", "clean -fdq n :(exclude,glob)n/*"),
        ("", "clean -fdq . :(exclude,glob)n/*"),
    ];
    let mut cases: Vec<(&str, String)> = Vec::new();
    for command in commands {
        cases.extend(both.iter().map(|(dir, paths)| (*dir, format!("{command} {paths}"))));
    }
    cases.extend(more.iter().map(|(dir, command)| (*dir, command.to_string())));
    assert_all(&cases, |(dir, command)| magic_differs_from_git(&template, dir, command, false));
    let undone = [
        ("d", "restore .. :!f"),
        ("d", "restore -S -W .. :!f"),
        ("d", "checkout old -- .. :!f"),
        ("", "rm -rfq . :!d/s"),
        ("", "add . :!n/s"),
        ("d", "reset -- :!f"),
    ];
    assert_all(&undone, |(dir, command)| magic_differs_from_git(&template, dir, command, true));
}

/// Run `command` in the directory `dir`, and compare what is in the index and the files with what Git does.
fn magic_differs_from_git(template: &Env, dir: &str, command: &str, undo: bool) -> Option<String> {
    let run = |veyra: bool| {
        let env = template.copy();
        let before = env.marked_state();
        let mut args: Vec<&str> = command.split(' ').collect();
        match args[0] {
            // Git calls them differently, and `veyra` has no `-q` here.
            "discard" if !veyra => args[0] = "restore",
            "unstage" if !veyra => args.splice(..1, ["restore", "--staged"]).for_each(drop),
            "clean" if veyra => args[1] = if args[1] == "-fq" { "-f" } else { "-fd" },
            _ => {}
        }
        let out = tool(&env, veyra, &args).current_dir(env.repo.join(dir)).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        let state = (out.status.success(), env.marked_state());
        (env, before, state, said)
    };
    let (_, _, git, git_said) = run(false);
    let (env, before, veyra, said) = run(true);
    if git != veyra {
        return Some(format!(
            "{command} in {dir:?}:\nveyra {}\n{}{said}\ngit   {}\n{}{git_said}",
            veyra.0, veyra.1, git.0, git.1
        ));
    }
    // (There is nothing to undo if nothing changed.)
    if undo && veyra.1 != before {
        env.ok(&["undo"]);
        assert_eq!(env.marked_state(), before, "undo {command}");
        env.ok(&["redo"]);
        assert_eq!(env.marked_state(), veyra.1, "redo {command}");
    }
    None
}

/// The commands that only look.
#[test]
fn pathspec_magic_selects_what_it_does_in_git_to_look_at() {
    require_git!();
    let env = magic_env();
    let paths = [
        (".", ". :!f"),
        ("d", ":!f"),
        ("d", ":/ :/!d/s"),
        (".", "d :!d/s/f :!d/i"),
        (".", "f :!f"),
        (".", ":(glob)*"),
        (".", ":(glob)**/f"),
        (".", ". :(exclude,glob)**/f :!d/g"),
        (".", ". :(exclude,icase)F"),
        (".", ":(icase)D/F"),
        (".", ". :!d/[id]"),
        (".", ". :!*"),
    ];
    let commands = [
        "diff --name-only --",
        "diff --staged --name-only --",
        "diff --name-only HEAD --",
        "diff --name-only old..new --",
        "grep -l mine --",
        "grep -l --cached staged --",
        "grep -l old old --",
    ];
    env.steps(&["tag new HEAD"]);
    let mut cases = vec![
        (".", "diff --name-only :!f".to_owned()),
        ("d", "diff --name-only HEAD :!f :!g".to_owned()),
        ("d", "grep -l mine :!f".to_owned()),
    ];
    for command in commands {
        cases.extend(paths.iter().map(|(dir, paths)| (*dir, format!("{command} {paths}"))));
    }
    assert_all(&cases, |(dir, command)| {
        let run = |veyra: bool| {
            let args: Vec<&str> = command.split(' ').collect();
            let out = tool(&env, veyra, &args).current_dir(env.repo.join(dir)).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            (out.status.success(), String::from_utf8(out.stdout).unwrap(), said)
        };
        let (git, veyra) = (run(false), run(true));
        ((&git.0, &git.1) != (&veyra.0, &veyra.1))
            .then(|| format!("{command} in {dir}:\nveyra {veyra:?}\ngit   {git:?}"))
    });
    for (dir, paths) in paths {
        assert_logs_like_git_in(&env, dir, &[&["--"], &paths.split(' ').collect::<Vec<_>>()[..]].concat());
    }
    for (dir, args) in [(".", ":!f"), (".", "HEAD . :!f"), ("d", ":!f"), (".", ":/")] {
        assert_logs_like_git_in(&env, dir, &args.split(' ').collect::<Vec<_>>());
    }
}

/// A file that is left out stays, even if everything else in its directory goes, or something is written where it is.
#[test]
fn what_is_left_out_does_not_go_with_its_directory() {
    require_git!();
    let template = magic_env();
    let untracked = |env: &Env| env.git(&["ls-files", "--others"]).lines().map(str::to_owned).collect::<Vec<_>>();
    // Git deletes a whole untracked directory, with the file that is to be left out.
    for (dir, paths, left) in [
        (".", &[".", ":!n/keep"][..], &["n/keep"][..]),
        (".", &[":!n/s/keep"], &["n/s/keep"]),
        (".", &[".", ":!*/s"], &["n/s/keep", "n/s/y"]),
        (".", &[".", ":(exclude,glob)**/s"], &["n/s/keep", "n/s/y"]),
        (".", &["n", ":!n/s"], &["d/n/x", "d/u", "n/s/keep", "n/s/y", "u"]),
        (".", &[".", ":(exclude,glob)**/keep"], &["n/keep", "n/s/keep"]),
        (".", &[".", ":!*keep", ":!d"], &["d/n/x", "d/u", "n/keep", "n/s/keep"]),
        ("d", &[":/", ":!n", ":/!n/s/y"], &["d/n/x", "n/s/y"]),
        ("d", &[":!n"], &["d/n/x", "n/keep", "n/s/keep", "n/s/y", "n/x", "u"]),
    ] {
        let env = template.copy();
        let before = env.marked_state();
        let said = env.ok(&[&["-C", dir, "clean", "-n", "-d"], paths].concat());
        assert!(!left.iter().any(|file| said.contains(&format!("remove {file}\n"))), "{paths:?}: {said}");
        assert_eq!(env.marked_state(), before);
        env.ok(&[&["-C", dir, "clean", "-f", "-d"], paths].concat());
        assert_eq!(untracked(&env), left, "clean {paths:?} in {dir}");
        env.ok(&["undo"]);
        assert_eq!(env.marked_state(), before);
    }

    let env = template.copy();
    env.ok(&["rm", "-r", "-f", ".", ":!d/s/f", ":!(g)"]);
    assert_eq!(env.git(&["ls-files"]), "(g)/p\nd/s/f\n");
    assert_eq!((env.read("d/s/f").as_deref(), env.read("d/f")), (Some("mine\n"), None));

    let env = template.copy();
    env.ok(&["add", ".", ":!n/s/keep", ":!d/n"]);
    assert_eq!(untracked(&env), ["d/n/x", "n/s/keep"]);
    // Naming a file and leaving it out is leaving it out, also for ignored files.
    env.write(".git/info/exclude", "ignored\n");
    env.steps(&["ignored=i"]);
    env.veyra(&["add", "ignored", ":!ignored"]).assert().code(1).stderr(predicate::str::contains("ignored"));
    env.ok(&["add", "--force", "ignored", "d/n", ":!ignored", ":!d/n/x"]);
    assert_eq!(untracked(&env), ["d/n/x", "ignored", "n/s/keep"]);

    // A file and a directory in the same place: `swap` in the commit `old`, and `swap/in` in `new`. (Git deletes or
    // replaces what is left out.)
    let template = old_and_new_env();
    let refuses = |env: &Env, args: &[&str], in_the_way: &str| {
        let before = env.marked_state();
        let entries = env.operations();
        let stderr = predicate::str::contains(format!("'{in_the_way}'")).and(predicate::str::contains("left out"));
        env.veyra(args).assert().code(1).stderr(stderr);
        assert_eq!(env.marked_state(), before, "{args:?}");
        assert_eq!(env.operations(), entries, "{args:?}");
    };
    for command in ["restore --source=X", "restore --source=X -S -W", "restore --source=X --staged", "checkout X --"] {
        for (at, other, left_out, in_the_way) in
            [("new", "old", ":!swap/in", "swap/in"), ("old", "new", ":(exclude,glob)swa?", "swap")]
        {
            let env = template.copy();
            env.git(&["switch", "-q", "--detach", at]);
            let command = command.replace('X', other);
            refuses(&env, &[&command.split(' ').collect::<Vec<_>>()[..], &[".", left_out]].concat(), in_the_way);
            // Without the other one there is no problem.
            env.ok(&[&command.split(' ').collect::<Vec<_>>()[..], &[".", ":!swap"]].concat());
            assert_eq!(env.git(&["status", "--porcelain", "swap"]), "");
        }
    }
    let env = template.copy();
    std::fs::remove_dir_all(env.repo.join("swap")).unwrap();
    env.steps(&["swap=x"]);
    refuses(&env, &["add", ".", ":!swap/in"], "swap/in");
    let env = template.copy();
    env.steps(&["switch -q --detach old", "!swap", "swap/in=x"]);
    refuses(&env, &["add", ".", ":!swa?"], "swap");
    env.ok(&["checkpoint", "-m", "x"]);
    let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    std::fs::remove_dir_all(env.repo.join("swap")).unwrap();
    env.steps(&["swap=mine"]);
    refuses(&env, &["checkpoint", "restore", log[0]["id"].as_str().unwrap(), ".", ":!swa?"], "swap");
}

/// `--pathspec-from-file` takes magic like the command line.
#[test]
fn pathspec_magic_from_a_file() {
    require_git!();
    let template = magic_env();
    let cases = [
        (".\n:!f\n", "restore"),
        (":!f\r\n\":(exclude,glob)d/*\"\r\n", "restore -S -W"),
        (":!f\0.\0", "rm -rf --pathspec-file-nul"),
        (":(icase)F\n", "restore --staged"),
        (":(bogus)f\nf\n", "restore"),
    ];
    assert_all(&cases, |(list, command)| {
        std::fs::write(template.home.join(command.replace(' ', "_")), list).unwrap();
        let option = format!("--pathspec-from-file={}", template.home.join(command.replace(' ', "_")).display());
        let [git, veyra] = [false, true].map(|veyra| {
            let env = template.copy();
            let mut args: Vec<&str> = command.split(' ').collect();
            args.push(&option);
            let out = tool(&env, veyra, &args).output().unwrap();
            (out.status.success(), env.marked_state(), String::from_utf8_lossy(&out.stderr).into_owned())
        });
        ((&git.0, &git.1) != (&veyra.0, &veyra.1))
            .then(|| format!("{list:?} {command}:\nveyra {veyra:?}\ngit   {git:?}"))
    });
}

/// The commands that Git doesn't have, and `archive`.
#[test]
fn pathspec_magic_in_checkpoints_and_archives() {
    require_git!();
    let env = magic_env();
    env.ok(&["checkpoint", "-m", "x"]);
    let id: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let id = id[0]["id"].as_str().unwrap();
    env.steps(&["f=later", "g=later", "d/f=later", "d/[id]/p=later", "d/i/p=later", "a.rs=later"]);
    let files = || ["f", "g", "d/f", "d/[id]/p", "d/i/p", "a.rs"].map(|f| env.read(f).unwrap().trim_end() == "mine");
    let before = env.marked_state();
    let diff = env.ok(&["-C", "d", "checkpoint", "diff", id, "--", ":/", ":!f", ":!../*.rs"]);
    let shown: Vec<&str> = diff.lines().filter_map(|l| l.strip_prefix("+++ b/")).collect();
    assert_eq!(shown, ["d/[id]/p", "d/i/p", "f", "g"], "{diff}");
    for (dir, paths, restored) in [
        (".", &[".", ":!f"][..], [false, true, true, true, true, true]),
        ("d", &[":!f", ":!*.rs"], [true, true, false, true, true, true]),
        ("d", &[":/", ":!f", ":!../*.rs"], [true, true, false, true, true, false]),
        (".", &[":(glob)*"], [true, true, false, false, false, true]),
        // Without magic it takes names only.
        (".", &["d/[id]", ":!nope"], [false, false, false, true, false, false]),
    ] {
        env.ok(&[&["-C", dir, "checkpoint", "restore", id], paths].concat());
        assert_eq!(files(), restored, "{paths:?} in {dir}");
        env.ok(&["undo"]);
        assert_eq!(env.marked_state(), before);
    }
    env.veyra(&["checkpoint", "restore", id, "nope", ":!f"]).assert().code(1);
    assert_eq!(env.marked_state(), before);

    let list = |veyra: bool, args: &[&str]| {
        let file = env.home.join("archive.tar");
        let args = [&["archive", "-o", file.to_str().unwrap(), "HEAD"], args].concat();
        assert!(tool(&env, veyra, &args).output().unwrap().status.success(), "{args:?}");
        let tar = std::fs::read(&file).unwrap();
        let mut names = Vec::new();
        let mut at = 0;
        while at + 512 <= tar.len() && tar[at] != 0 {
            let text = |range: std::ops::Range<usize>| {
                String::from_utf8_lossy(&tar[at + range.start..at + range.end]).trim_end_matches(['\0', ' ']).to_owned()
            };
            // (Git also has the directories.)
            if text(156..157) == "0" {
                names.push(text(0..100));
            }
            at += 512 + usize::from_str_radix(&text(124..136), 8).unwrap().div_ceil(512) * 512;
        }
        names
    };
    for args in [&[".", ":!d"][..], &[":!d/f", ":!*.rs"], &[":(glob)*"], &["d", ":(exclude)d/[id]"]] {
        assert_eq!(list(true, args), list(false, args), "{args:?}");
    }
    // Paths are always from the top here, so in a directory it isn't clear what is meant.
    env.veyra(&["-C", "d", "archive", "HEAD", ":!f"]).assert().code(1).stdout("");
}

/// Magic that isn't supported, unknown or contradictory is an error in every command, and nothing happens. Some
/// commands take none at all. Taken as a name, `:!a` selects nothing, and then `a` isn't left out.
#[test]
fn pathspec_magic_that_is_not_understood_is_refused_by_every_command() {
    require_git!();
    let template = old_and_new_env();
    let env = template.copy();
    env.steps(&["n1=n1", "n2=n2", "f=staged", "d/a=staged", "add f d/a", "f=mine", "d/a=mine"]);
    env.ok(&["checkpoint", "-m", "x"]);
    let id: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let id = id[0]["id"].as_str().unwrap().to_owned();
    let before = env.marked_state();
    let journal = || std::fs::read(env.repo.join(".git/veyra/oplog.jsonl")).unwrap();
    let entries = journal();
    let refuses = |args: &[&str], magic: &str, why: &str| {
        let stderr = predicate::str::contains(format!("'{magic}'")).and(predicate::str::contains(why));
        env.veyra(args).assert().code(1).stdout("").stderr(stderr);
        assert_eq!(env.marked_state(), before, "{args:?}");
        assert!(journal() == entries, "{args:?} is in the journal");
    };
    let commands: &[&str] = &[
        "restore",
        "restore --staged",
        "restore -S -W",
        "restore --source=old",
        "discard",
        "unstage",
        "checkout --",
        "checkout old --",
        "reset --",
        "add",
        "add -u",
        "add -A",
        "add -p",
        "rm -r -f",
        "rm --cached -r -f",
        "rm -n -r",
        "clean -f",
        "clean -n",
        "diff --",
        "diff --staged --stat --",
        "log --",
        "grep mine --",
        "archive HEAD",
        "checkpoint diff ID --",
        "checkpoint restore ID",
        "submodule init",
        "submodule update",
        "ai resolve",
        "intent suggest --dry-run",
    ];
    let without_any = ["submodule init", "submodule update", "ai resolve", "intent suggest --dry-run"];
    for command in commands {
        let args: Vec<&str> = command.split(' ').map(|a| if a == "ID" { id.as_str() } else { a }).collect();
        if without_any.contains(command) {
            refuses(&[&args[..], &[".", ":!f"]].concat(), ":!f", "isn't supported");
            refuses(&[&args[..], &[":(top)f"]].concat(), ":(top)f", "isn't supported");
        } else {
            refuses(&[&args[..], &[".", ":(exclude,attr:x)f"]].concat(), ":(exclude,attr:x)f", "isn't supported");
            refuses(&[&args[..], &[":(excluded)f", "."]].concat(), ":(excluded)f", "unknown pathspec magic");
        }
    }
    for (magic, why) in [
        (":(literal,glob)f", "contradict"),
        (":(exclude f", "no ')'"),
        (":%f", "unknown pathspec magic: '%'"),
        (":!-f", "unknown pathspec magic: '-'"),
        (":!../f", "outside the repository"),
    ] {
        refuses(&["restore", "f", magic], magic, why);
        refuses(&["clean", "-f", "n1", magic], magic, why);
    }
    refuses(&["rerere", "forget", ":!f"], ":!f", "isn't supported");
    std::fs::write(env.home.join("list"), ".\n:(attr:x)f\n").unwrap();
    let list = format!("--pathspec-from-file={}", env.home.join("list").display());
    for command in [&["rm", "-r", "-f"][..], &["restore"], &["restore", "-S", "-W"]] {
        refuses(&[command, &[&list]].concat(), ":(attr:x)f", "isn't supported");
    }
    // Where only a revision can be.
    for command in ["archive", "switch"] {
        env.veyra(&[command, ":!f"]).assert().code(1).stdout("");
        assert_eq!(env.marked_state(), before);
    }
}

/// A file whose name starts with a colon is `./:name`, as in Git.
#[test]
fn a_file_name_that_starts_with_a_colon_can_be_named() {
    require_git!();
    let env = old_and_new_env().copy();
    // Windows can't have such files, but the index can.
    env.steps(&["config core.protectNTFS false"]);
    let blob = env.git(&["rev-parse", "HEAD:f"]).trim().to_owned();
    for name in [":!f", ":name"] {
        env.git(&["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{name}")]);
    }
    let staged = || env.git(&["diff", "--staged", "--name-only"]);
    assert_eq!(staged(), ":!f\n:name\n");
    for (dir, path, found) in [(".", "./:!f", ":!f\n"), (".", "./:name", ":name\n"), ("d", "../:name", ":name\n")] {
        assert_eq!(env.ok(&["-C", dir, "diff", "--staged", "--name-only", "--", path]), found);
    }
    if cfg!(unix) {
        env.ok(&["unstage", "./:!f"]);
        assert_eq!(staged(), ":name\n");
        env.ok(&["-C", "d", "restore", "--staged", "../:name"]);
        assert_eq!(staged(), "");
        env.steps(&[":!f=one", ":name=one"]);
        env.ok(&["add", "./:!f"]);
        assert_eq!(staged(), ":!f\n");
        env.steps(&[":!f=two"]);
        env.ok(&["restore", "./:!f"]);
        assert_eq!(env.read(":!f").as_deref(), Some("one\n"));
        env.ok(&["clean", "-f", "./:name"]);
        assert_eq!((env.read(":name"), env.read(":!f").as_deref()), (None, Some("one\n")));
        env.ok(&["restore", "-S", "-W", "./:!f"]);
        assert_eq!(env.read(":!f"), None);
        assert_eq!(env.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn restore_reads_paths_from_a_file_like_git() {
    require_git!();
    let cases: &[(&str, &str)] = &[
        ("f\nd/a\n", ""),
        ("f\nd/a", "--staged"),
        ("f\r\nd/a\r\n", "-S -W"),
        ("\"f\"\n\"d/\\141\"\n", ""),
        ("d/*\n", ""),
        ("f\nnowhere\n", ""),
        ("f\n\nd/a\n", ""),
        ("", ""),
        ("f\0d/a\0", "--pathspec-file-nul"),
        ("\"f\"\0", "--pathspec-file-nul"),
        ("f\n", "new"),
        ("f\n", "-q --source=old"),
    ];
    let template = old_and_new_env();
    assert_all(cases, |(list, more)| {
        let results = [false, true].map(|veyra| {
            let env = template.copy();
            env.steps(&["f=staged", "d/a=staged", "add f d/a", "f=mine", "d/a=mine", "new=mine"]);
            std::fs::write(env.repo.join("../list"), list).unwrap();
            let mut args = vec!["restore", "--pathspec-from-file=../list"];
            args.extend(more.split(' ').filter(|a| !a.is_empty()));
            let out = tool(&env, veyra, &args).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            ((out.status.success(), env.marked_state()), said)
        });
        let [git, veyra] = &results;
        (git.0 != veyra.0).then(|| format!("{list:?} {more}:\nveyra {veyra:?}\ngit   {git:?}"))
    });

    let env = template.copy();
    env.steps(&["d/a=mine"]);
    std::fs::write(env.repo.join("../list"), "a\n").unwrap();
    let list = std::fs::File::open(env.repo.join("../list")).unwrap();
    env.veyra(&["-C", "d", "restore", "--pathspec-from-file=-"]).stdin(list).assert().success();
    assert_eq!(env.git(&["status", "--porcelain"]), "");
    env.veyra(&["restore", "--pathspec-file-nul", "f"]).assert().failure();
    env.veyra(&["restore"]).assert().code(2);
}

/// `-q` prints nothing but errors.
#[test]
fn restore_quietly() {
    require_git!();
    let env = old_and_new_env().copy();
    env.steps(&["f=staged", "q=q", "add f q", "f=mine"]);
    let quiet = |args: &[&str]| env.veyra(args).assert().success().stdout("").stderr("");
    quiet(&["restore", "-q", "f"]);
    assert_eq!(env.read("f").as_deref(), Some("staged\n"));
    quiet(&["restore", "--quiet", "f"]); // Nothing to restore, and staged changes.
    quiet(&["restore", "-q", "--staged", "f"]);
    quiet(&["restore", "-qSW", "."]);
    assert_eq!(env.git(&["status", "--porcelain"]), "");
    env.veyra(&["restore", "-q", "nowhere"]).assert().code(1).stderr(predicate::str::contains("nowhere"));
}

/// The repository in which files are overwritten that the checkpoint at the start of a command doesn't have. `main` is
/// at `new`, where `d/old` is gone that `old` (branch `o`) has, and `a`, `b` and `d/x` differ. `brings` adds `d/old`
/// to `new`, `clash` does and also changes `b`, and `later` is `new` with another commit.
fn overwriting_env() -> Env {
    let env = Env::new();
    // The repository gets copied (see `with_branches`).
    env.git(&["config", "maintenance.auto", "false"]);
    env.git(&["config", "gc.auto", "0"]);
    env.steps(&["a=old", "b=old", "d/x=old", "d/old=old", "add .", "commit -qm old", "tag old", "branch o"]);
    env.steps(&["a=new", "b=new", "d/x=new", "rm -q d/old", "d/y=new", "add .", "commit -qm new", "tag new"]);
    env.steps(&["switch -qc brings", "d/old=theirs", "add d/old", "commit -qm brings"]);
    env.steps(&["switch -qc clash main", "d/old=theirs", "b=clash", "add .", "commit -qm clash"]);
    env.steps(&["switch -qc later main", "b=later", "commit -qam later", "switch -q main"]);
    env.git(&["remote", "add", "here", "."]);
    env.write(".git/adds.patch", "--- /dev/null\n+++ b/d/old/in\n@@ -0,0 +1 @@\n+patched\n");
    env.write(".git/edits.patch", "--- a/d/old\n+++ b/d/old\n@@ -1 +1,2 @@\n mine\n+patched\n");
    env
}

impl Env {
    /// Where HEAD is and what [`Self::marked_state`] says.
    fn whole_state(&self) -> String {
        let refs = self.git(&["for-each-ref", "--exclude=refs/veyra", "--exclude=refs/remotes"]);
        let stopped = ["MERGE_HEAD", "CHERRY_PICK_HEAD"].map(|f| self.repo.join(".git").join(f).exists());
        let head = std::fs::read_to_string(self.repo.join(".git/HEAD")).unwrap();
        format!("{head}{refs}{stopped:?}\n{}", self.marked_state())
    }

    /// The last operation is taken back and done again, and both times everything is as it was. `None` if so.
    fn undo_and_redo_fail(&self, before: &str, case: &str) -> Option<String> {
        let after = self.whole_state();
        for (command, expected) in [("undo", before), ("redo", &after), ("undo", before)] {
            let out = self.veyra(&[command]).output().unwrap();
            let state = self.whole_state();
            if !out.status.success() || state != expected {
                let said = String::from_utf8_lossy(&out.stderr);
                return Some(format!("{case}: after {command}:\n{state}\nexpected:\n{expected}\n{said}"));
            }
        }
        None
    }
}

/// What happens to a file that a command overwrites or deletes and that the usual checkpoint lacks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    /// It is saved: `undo` and `redo` work.
    Saved,
    /// The command says that it can't be brought back. (`undo` never leaves nothing at all.)
    Named,
    /// Nothing is changed, and the file is named.
    Refused,
}

impl Env {
    /// Is `then` not what happens to the file `path`? The answer says what does.
    fn overwriting_differs(&self, before: &[&str], command: &str, path: &str, then: Then) -> Option<String> {
        let env = self.copy();
        env.write(".git/info/exclude", if path.starts_with("d/") { "/d/old\n" } else { "" });
        env.try_steps(before);
        let start = env.whole_state();
        let mine = env.read(path);
        let out = env.veyra(&command.split(' ').collect::<Vec<_>>()).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        let case = format!("{before:?}, {command}: {then:?} ({said})");
        let promises = said.contains("brings them back") || said.contains("brings it back");
        // In the list of files that it is about, so not just anywhere.
        let named = said.lines().any(|line| line.trim() == path);
        if then == Then::Refused {
            let state = env.whole_state();
            if out.status.success() || state != start || !named || promises {
                return Some(format!("{case}\n{state}\nbefore:\n{start}"));
            }
            return None;
        }
        let stopped_with_conflicts = !env.git(&["ls-files", "-u"]).is_empty();
        if !out.status.success() && !stopped_with_conflicts {
            return Some(format!("{case}: {:?}", out.status));
        }
        let now = env.read(path);
        if now == mine {
            return Some(format!("{case}: {path} is still there"));
        }
        if then == Then::Saved {
            return if named { Some(case) } else { env.undo_and_redo_fail(&start, &case) };
        }
        if !named || promises {
            return Some(case);
        }
        // If the command did nothing but that, there is nothing to undo.
        let undone = env.veyra(&["undo"]).output().unwrap();
        let said = String::from_utf8_lossy(&undone.stderr);
        let nothing = said.contains("nothing to undo");
        if !undone.status.success() && !nothing {
            return Some(format!("{case}: undo: {said}"));
        }
        if now.is_some() && env.read(path).is_none() {
            return Some(format!("{case}: undo deleted {path}"));
        }
        (!nothing && !said.contains(path)).then(|| format!("{case}: undo doesn't name {path}: {said}"))
    }
}

/// If the index would have a file and a directory of the same name, commands refuse before they change anything.
#[test]
fn a_staged_file_in_the_place_of_a_directory_stops_commands_first() {
    require_git!();
    let template = overwriting_env();
    template.steps(&["rm -q -r d", "commit -qm none", "d=mine", "add d"]);
    template.write(".git/new.patch", "--- /dev/null\n+++ b/d/new\n@@ -0,0 +1 @@\n+new\n");
    for command in [
        "switch o",
        "switch --force o",
        "checkout --force o",
        "merge brings",
        "restore --source=old -S -W d/x",
        "restore --source=old -S d/x",
        "apply --index .git/new.patch",
        "apply --cached .git/new.patch",
    ] {
        let env = template.copy();
        let before = env.whole_state();
        env.veyra(&command.split(' ').collect::<Vec<_>>())
            .assert()
            .code(1)
            .stderr(predicate::str::contains("needs a directory there").or(predicate::str::contains("    d")));
        assert_eq!(env.whole_state(), before, "{command}");
        env.ok(&["status"]);
    }
}

/// A moved file isn't lost, so `undo` moves it back with the changes that are in it, or doesn't.
#[test]
fn undo_of_a_move_keeps_changes_of_excluded_files() {
    require_git!();
    let template = overwriting_env();
    for command in ["mv a z", "mv d e", "mv --force a b"] {
        let env = template.copy();
        env.steps(&["config --add veyra.checkpointExclude a", "config --add veyra.checkpointExclude d/x"]);
        env.steps(&["a=mine", "d/x=mine, too"]);
        let before = env.whole_state();
        env.ok(&command.split(' ').collect::<Vec<_>>());
        assert_eq!(env.undo_and_redo_fail(&before, command), None);
    }
    // A file isn't replaced by a directory.
    for config in ["user.x y", "veyra.checkpointExclude u"] {
        let env = template.copy();
        env.steps(&[&format!("config {config}"), "u=mine"]);
        let before = env.whole_state();
        env.veyra(&["mv", "--force", "d", "u"]).assert().code(1).stderr(predicate::str::contains("'u'"));
        assert_eq!(env.whole_state(), before);
        assert!(!git_cmd(&env, &["mv", "-f", "d", "u"]).output().unwrap().status.success());
    }
    // Nothing has what is in the file but the file itself.
    let env = template.copy();
    env.steps(&["config veyra.checkpointExclude [az]", "a=mine"]);
    env.ok(&["mv", "a", "z"]);
    let moved = env.whole_state();
    let named = predicate::str::contains("changed again").and(predicate::str::contains("    z\n"));
    env.veyra(&["undo"]).assert().code(1).stderr(named);
    assert_eq!(env.whole_state(), moved);
}

/// `undo` and `redo` don't replace a file that the user made since by a directory.
#[test]
fn undo_and_redo_keep_files_where_a_directory_has_to_be() {
    require_git!();
    let template = overwriting_env();
    for config in ["user.x y", "veyra.checkpointMaxFileSize 2", "veyra.checkpointExclude d"] {
        let env = template.copy();
        env.steps(&[&format!("config {config}")]);
        env.ok(&["rm", "-r", "d"]);
        env.steps(&["d=mine"]);
        let before = env.whole_state();
        env.veyra(&["undo"]).assert().code(1).stderr(predicate::str::contains("file d\n"));
        assert_eq!(env.whole_state(), before, "{config}");
        env.ok(&["undo", "--force"]);
        assert_eq!(env.read("d/x").as_deref(), Some("new\n"));
    }
}

/// A command that puts a file in the place of an ignored one overwrites it, as Git does. It is saved first, so that
/// `undo` brings back exactly what was there. (That used to delete the file, so neither version was left.)
#[test]
fn ignored_files_that_are_overwritten_come_back() {
    require_git!();
    const MINE: &[&str] = &["d/old=mine"];
    const LATER: &[&str] = &["switch -q later", "d/old=mine"];
    let cases: &[(&[&str], &str)] = &[
        (MINE, "restore --source=old d/old"),
        (MINE, "restore --source=old d"),
        (MINE, "restore --source=old ."),
        (MINE, "restore --source=old --staged --worktree d/old"),
        (MINE, "restore --source=old --staged --worktree ."),
        (MINE, "checkout --force old -- d/old"),
        (MINE, "switch o"),
        (MINE, "switch --force o"),
        (MINE, "switch --detach old"),
        (MINE, "switch -c fresh old"),
        (MINE, "checkout o"),
        (MINE, "reset --hard old"),
        (MINE, "reset --hard brings"),
        (MINE, "merge brings"),
        (MINE, "merge --no-ff brings"),
        (LATER, "merge brings"),
        (LATER, "merge clash"),
        (LATER, "merge o brings"),
        (MINE, "pull here brings"),
        (LATER, "pull --no-rebase here brings"),
        (LATER, "pull --no-rebase here clash"),
        (MINE, "cherry-pick brings"),
        (LATER, "cherry-pick clash"),
        (MINE, "cherry-pick --no-commit brings"),
        (MINE, "revert new"),
        (LATER, "rebase brings"),
        (LATER, "rebase clash"),
        (
            &[
                "switch -q clash",
                "switch -qc topic",
                "reset -q --hard new",
                "cherry-pick clash",
                "d/x=1",
                "commit -qam 1",
                "switch -q later",
                "d/old=mine",
            ],
            "rebase --onto topic new",
        ),
        (&["d/old=stashed", "add -f d/old", "stash -q", "d/old=mine"], "stash pop"),
        (&["d/old=stashed", "add -f d/old", "stash -q", "d/old=mine"], "stash apply"),
        (&["d/old=stashed", "add -f d/old", "b=x", "stash -q", "b=mine", "commit -qam b", "d/old=mine"], "stash apply"),
        (MINE, "mv --force b d/old"),
        (MINE, "apply .git/edits.patch"),
        // In the place of a directory.
        (MINE, "apply .git/adds.patch"),
        // A file of the same content is still the user's.
        (&["d/old=theirs"], "mv --force b d/old"),
        (&["d/old=mine", "config veyra.checkpointMaxFileSize 2"], "switch o"),
        (&["d/old=mine", "config veyra.checkpointMaxFileSize 2"], "reset --hard old"),
    ];
    let template = overwriting_env();
    assert_all(cases, |(before, command)| template.overwriting_differs(before, command, "d/old", Then::Saved));

    // The same content is nothing that needs to be saved, but `undo` must not delete it.
    for command in
        ["switch o", "merge o", "reset --hard old", "checkout old -- d/old", "restore --source=old -SW d/old"]
    {
        let env = template.copy();
        env.write(".git/info/exclude", "/d/old\n");
        env.steps(&["config veyra.checkpointExclude d/old", "d/old=old"]);
        env.ok(&command.split(' ').collect::<Vec<_>>());
        env.veyra(&["undo"]).output().unwrap();
        assert_eq!(env.read("d/old").as_deref(), Some("old\n"), "{command}");
    }
}

/// Files over `veyra.checkpointMaxFileSize` aren't in every checkpoint, but one that is about to be lost is saved.
#[test]
fn large_files_that_are_overwritten_come_back() {
    require_git!();
    const LIMIT: &str = "config veyra.checkpointMaxFileSize 10";
    const EDITED: &[&str] = &[LIMIT, "a=mine, which is large"];
    const STAGED: &[&str] = &[LIMIT, "a=staged, and this is large", "add a", "a=mine, which is large"];
    const CONFLICT: &[&str] = &["config veyra.checkpointMaxFileSize 10", "switch -q later", "merge clash"];
    let cases: &[(&[&str], &str, &str)] = &[
        (EDITED, "restore a", "a"),
        (EDITED, "restore .", "a"),
        (EDITED, "discard a", "a"),
        (EDITED, "checkout -- a", "a"),
        (EDITED, "restore --source=old a", "a"),
        (EDITED, "restore --staged --worktree a", "a"),
        (EDITED, "restore --source=old --staged --worktree a", "a"),
        (STAGED, "restore a", "a"),
        (STAGED, "restore --staged --worktree a", "a"),
        (EDITED, "checkout --force old -- a", "a"),
        (EDITED, "switch --force o", "a"),
        (EDITED, "switch --force later", "b"),
        (EDITED, "reset --hard", "a"),
        (EDITED, "reset --hard old", "a"),
        (STAGED, "reset --hard", "a"),
        (EDITED, "rm --force a", "a"),
        (STAGED, "rm --force a", "a"),
        (EDITED, "mv a z", "a"),
        (EDITED, "mv --force b a", "a"),
        (EDITED, "stash", "a"),
        (STAGED, "stash", "a"),
        (STAGED, "stash --keep-index", "a"),
        (&[LIMIT, "u=mine, which is large"], "clean -f", "u"),
        (&[LIMIT, "u=mine, which is large"], "stash -u", "u"),
        (CONFLICT, "reset --hard", "b"),
        (CONFLICT, "restore --source=old b", "b"),
    ];
    let template = overwriting_env();
    assert_all(cases, |(before, command, path)| {
        if *command == "switch --force later" {
            // (`a` is the same there, so it is left alone, and `b` isn't large.)
            return None;
        }
        template.overwriting_differs(before, command, path, Then::Saved)
    });

    // Git has nothing against overwriting them, and `status` shows what is left.
    for command in ["restore a", "checkout -- a", "reset -q --hard", "stash -q", "switch -q --force o", "rm -qf a"] {
        let after = [false, true].map(|veyra| {
            let env = template.copy();
            env.steps(STAGED);
            let args: Vec<&str> = command.split(' ').filter(|arg| !veyra || !arg.starts_with("-q")).collect();
            let args = if veyra && command.starts_with("rm") { vec!["rm", "-f", "a"] } else { args };
            assert!(tool(&env, veyra, &args).output().unwrap().status.success(), "{command}");
            (env.git(&["status", "--porcelain"]), exact_files(&env.repo))
        });
        assert_eq!(after[0], after[1], "{command}");
    }
}

/// The default limit: a changed file over 20 MiB used to be taken for unchanged.
#[test]
fn changes_of_very_large_files_are_no_exception() {
    require_git!();
    let env = Env::new();
    let content = |byte: u8| vec![byte; 21 * 1024 * 1024];
    let file = env.repo.join("big");
    let is = |byte: u8| std::fs::read(&file).unwrap() == content(byte);
    std::fs::write(&file, content(b'1')).unwrap();
    env.steps(&["f=f", "add .", "commit -qm 1"]);
    std::fs::write(&file, content(b'2')).unwrap();
    assert_eq!(env.ok(&["diff", "--name-only"]), "big\n");
    for command in ["restore big", "reset --hard", "stash", "restore -SW big"] {
        env.ok(&command.split(' ').collect::<Vec<_>>());
        assert!(is(b'1'), "{command}");
        assert_eq!(env.git(&["status", "--porcelain"]), "", "{command}");
        env.ok(&["undo"]);
        assert!(is(b'2'), "{command}");
    }
    env.ok(&["stash"]);
    env.ok(&["stash", "pop"]);
    assert!(is(b'2'));
    env.ok(&["commit", "-am", "2"]);
    assert_eq!(env.git(&["status", "--porcelain"]), "");
    env.ok(&["undo"]);
    assert!(is(b'2'));
}

/// What matches `veyra.checkpointExclude` is never saved. A command that is there to discard changes does so, but names
/// the files. Any other refuses before it changes anything.
#[test]
fn excluded_files_are_never_promised_to_come_back() {
    require_git!();
    use Then::*;
    const EDITED: &[&str] = &["config veyra.checkpointExclude a", "a=mine"];
    const BOTH: &[&str] = &["config veyra.checkpointExclude a", "a=mine", "b=other"];
    const IGNORED: &[&str] = &["config veyra.checkpointExclude d/old", "d/old=mine"];
    const LATER: &[&str] = &["config veyra.checkpointExclude d/*", "switch -q later", "d/old=mine"];
    const STASHED: &[&str] =
        &["d/old=stashed", "add -f d/old", "stash -q", "config veyra.checkpointExclude d/old", "d/old=mine"];
    const CONFLICT: &[&str] = &["config veyra.checkpointExclude b", "switch -q later", "merge clash", "b=mine"];
    let cases: &[(&[&str], &str, &str, Then)] = &[
        (EDITED, "restore a", "a", Named),
        (BOTH, "restore .", "a", Named),
        (EDITED, "discard a", "a", Named),
        (EDITED, "checkout -- a", "a", Named),
        (EDITED, "restore --source=old a", "a", Named),
        (EDITED, "restore -q a", "a", Named),
        (EDITED, "restore --staged --worktree a", "a", Refused),
        (EDITED, "restore --source=old --staged --worktree .", "a", Refused),
        (EDITED, "checkout old -- a", "a", Refused),
        (EDITED, "checkout --force old -- a", "a", Named),
        (EDITED, "switch --force o", "a", Named),
        (BOTH, "checkout --force o", "a", Named),
        (EDITED, "reset --hard", "a", Named),
        (BOTH, "reset --hard old", "a", Named),
        (EDITED, "rm --force a", "a", Named),
        (EDITED, "mv --force b a", "a", Named),
        (&["config veyra.checkpointExclude u*", "u=mine", "v=other"], "clean -f", "u", Named),
        (CONFLICT, "merge --abort", "b", Named),
        (CONFLICT, "reset --hard", "b", Named),
        // Stashed is not lost.
        (EDITED, "stash", "a", Saved),
        (&["config veyra.checkpointExclude u", "u=mine"], "stash -u", "u", Saved),
        // Files that are ignored as well.
        (IGNORED, "restore --source=old d/old", "d/old", Refused),
        (IGNORED, "restore --source=old .", "d/old", Refused),
        (IGNORED, "restore --source=old --staged --worktree d/old", "d/old", Refused),
        (IGNORED, "checkout old -- d/old", "d/old", Refused),
        (IGNORED, "checkout --force old -- d/old", "d/old", Named),
        (IGNORED, "switch o", "d/old", Refused),
        (IGNORED, "switch -c fresh old", "d/old", Refused),
        (IGNORED, "switch --force o", "d/old", Named),
        (IGNORED, "checkout o", "d/old", Refused),
        (IGNORED, "checkout --force o", "d/old", Named),
        (IGNORED, "reset --hard old", "d/old", Refused),
        (IGNORED, "merge brings", "d/old", Refused),
        (LATER, "merge brings", "d/old", Refused),
        (LATER, "merge clash", "d/old", Refused),
        (LATER, "merge o brings", "d/old", Refused),
        (LATER, "cherry-pick clash", "d/old", Refused),
        (IGNORED, "cherry-pick brings", "d/old", Refused),
        (IGNORED, "revert new", "d/old", Refused),
        (LATER, "rebase brings", "d/old", Refused),
        (STASHED, "stash pop", "d/old", Refused),
        (IGNORED, "mv --force b d/old", "d/old", Named),
        (IGNORED, "apply .git/adds.patch", "d/old", Refused),
        (IGNORED, "apply .git/edits.patch", "d/old", Named),
    ];
    let template = overwriting_env();
    assert_all(cases, |(before, command, path, then)| template.overwriting_differs(before, command, path, *then));

    // It isn't onto which the branch is rebased that has the file, but a commit that is replayed later.
    let env = template.copy();
    env.write(".git/info/exclude", "/d/old\n");
    env.steps(&["switch -q brings", "d/x=1", "commit -qam 1", "rm -q d/old", "commit -qm 2", "d/old=mine"]);
    env.steps(&["config veyra.checkpointExclude d/old"]);
    let start = env.whole_state();
    env.veyra(&["rebase", "later"]).assert().code(1).stderr(predicate::str::contains("    d/old\n"));
    assert_eq!(env.whole_state(), start);
    env.steps(&["config --unset veyra.checkpointExclude"]);
    env.ok(&["rebase", "later"]);
    assert!(!env.repo.join("d/old").exists());
    env.ok(&["undo"]);
    assert_eq!(env.whole_state(), start);
}

/// `undo` and `redo` also overwrite files.
#[test]
fn undo_and_redo_keep_files_that_checkpoints_lack() {
    require_git!();
    let template = overwriting_env();
    let refused = |path: &str| predicate::str::contains("changed again").and(predicate::str::contains(path.to_owned()));

    // An ignored file that was made after the undo.
    let env = template.copy();
    env.write(".git/info/exclude", "/d/old\n");
    env.ok(&["switch", "o"]);
    env.ok(&["undo"]);
    assert!(!env.repo.join("d/old").exists());
    env.steps(&["d/old=mine"]);
    let start = env.whole_state();
    env.veyra(&["redo"]).assert().code(1).stderr(refused("d/old"));
    assert_eq!(env.whole_state(), start);
    env.ok(&["redo", "--force"]);
    assert_eq!(env.read("d/old").as_deref(), Some("old\n"));
    let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    env.ok(&["checkpoint", "restore", log[0]["id"].as_str().unwrap(), "d/old"]);
    assert_eq!(env.read("d/old").as_deref(), Some("mine\n"));
    env.ok(&["undo"]);
    assert_eq!(env.read("d/old").as_deref(), Some("old\n"));

    // Edits of large and excluded files.
    for (config, promised) in [("veyra.checkpointMaxFileSize 10", true), ("veyra.checkpointExclude a", false)] {
        let env = template.copy();
        env.steps(&[&format!("config {config}")]);
        env.ok(&["switch", "o"]);
        env.steps(&["a=mine, which is large"]);
        let start = env.whole_state();
        let out = env.veyra(&["undo"]).assert().code(1).stderr(refused("a\n")).get_output().stderr.clone();
        assert_eq!(String::from_utf8(out).unwrap().contains("can't be brought back"), !promised);
        assert_eq!(env.whole_state(), start, "{config}");
        let forced = env.veyra(&["undo", "--force"]).assert().success().get_output().stderr.clone();
        assert_eq!(String::from_utf8(forced).unwrap().lines().any(|l| l.trim() == "a"), !promised);
        assert_eq!(env.read("a").as_deref(), Some("new\n"));
        if promised {
            let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
            env.ok(&["checkpoint", "restore", log[0]["id"].as_str().unwrap(), "a"]);
            assert_eq!(env.read("a").as_deref(), Some("mine, which is large\n"));
        }
    }

    // What a checkpoint doesn't have isn't restored from it, and other restoring doesn't touch it.
    for config in ["veyra.checkpointMaxFileSize 10", "veyra.checkpointExclude a"] {
        let env = template.copy();
        env.steps(&[&format!("config {config}"), "a=mine, which is large", "b=mine"]);
        env.ok(&["checkpoint", "-m", "x"]);
        let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
        let id = log[0]["id"].as_str().unwrap();
        env.steps(&["a=mine, and changed again", "b=changed"]);
        let restored = env.veyra(&["checkpoint", "restore", id]).assert().success().get_output().stderr.clone();
        assert!(String::from_utf8(restored).unwrap().lines().any(|l| l.trim() == "a"), "{config}");
        assert_eq!(env.read("a").as_deref(), Some("mine, and changed again\n"), "{config}");
        assert_eq!(env.read("b").as_deref(), Some("mine\n"));
        env.steps(&["b=changed"]);
        env.ok(&["op", "restore", id]);
        assert_eq!(env.read("a").as_deref(), Some("mine, and changed again\n"), "{config}");
        assert_eq!(env.read("b").as_deref(), Some("mine\n"));
    }
}

/// A file that only counts as ignored, or no longer does, because the command changed `.gitignore` wasn't changed by it.
#[test]
fn undo_leaves_files_alone_that_became_visible() {
    require_git!();
    let template = overwriting_env();
    template.steps(&["switch -qc ignoring", ".gitignore=/build", "add .gitignore", "commit -qm ignoring"]);
    let env = template.copy();
    env.steps(&["build/out=1", ".env=secret"]);
    env.ok(&["switch", "main"]);
    env.ok(&["undo"]);
    assert_eq!(env.read("build/out").as_deref(), Some("1\n"), "undo must not delete it");
    env.ok(&["redo"]);
    assert_eq!(env.read("build/out").as_deref(), Some("1\n"));
    env.ok(&["switch", "ignoring"]);
    env.steps(&["build/out=2"]);
    env.ok(&["undo"]);
    assert_eq!(env.read("build/out").as_deref(), Some("2\n"), "undo must not overwrite it");
    env.ok(&["redo"]);
    assert_eq!(env.read("build/out").as_deref(), Some("2\n"));
}

/// A directory with ignored files in the place of a file: that fails, but before anything is changed.
#[test]
fn directories_with_ignored_files_are_not_half_replaced() {
    require_git!();
    let template = overwriting_env();
    template.write(".git/info/exclude", "mine\n");
    for command in
        ["switch o", "switch --force o", "reset --hard old", "merge brings", "cherry-pick brings", "revert new"]
    {
        let env = template.copy();
        env.steps(&["d/old/mine=mine"]);
        std::fs::create_dir_all(env.repo.join("d/old/empty/too")).unwrap();
        let start = env.whole_state();
        env.veyra(&command.split(' ').collect::<Vec<_>>())
            .assert()
            .code(1)
            .stderr(predicate::str::contains("d/old/mine"));
        assert_eq!(env.whole_state(), start, "{command}");
        // Empty directories are no obstacle.
        env.steps(&["!d/old/mine"]);
        let start = env.whole_state();
        env.ok(&command.split(' ').collect::<Vec<_>>());
        assert!(env.repo.join("d/old").is_file(), "{command}");
        env.ok(&["undo"]);
        assert_eq!(env.whole_state(), start, "{command}");
    }
}

/// There are no checkpoints in submodules, so nothing is overwritten there that Git ignores.
#[test]
fn submodule_update_keeps_ignored_files() {
    require_git!();
    let template = overwriting_env();
    let env = template.copy();
    let url = env.repo.join("../sub");
    copy_dir(&env.repo, &url);
    env.git(&["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", url.to_str().unwrap(), "sub"]);
    env.git(&["-C", "sub", "checkout", "-q", "old"]);
    env.steps(&["add sub", "commit -qm sub"]);
    env.git(&["-C", "sub", "checkout", "-q", "new"]);
    let git_dir = env.git(&["-C", "sub", "rev-parse", "--absolute-git-dir"]);
    std::fs::create_dir_all(std::path::Path::new(git_dir.trim()).join("info")).unwrap();
    std::fs::write(std::path::Path::new(git_dir.trim()).join("info/exclude"), "/d/old\n").unwrap();
    env.steps(&["sub/d/old=mine"]);
    env.veyra(&["submodule", "update"]).assert().code(1).stderr(predicate::str::contains("d/old"));
    assert_eq!(env.read("sub/d/old").as_deref(), Some("mine\n"));
    assert_eq!(env.read("sub/a").as_deref(), Some("new\n"));
    env.steps(&["!sub/d/old"]);
    env.ok(&["submodule", "update"]);
    assert_eq!(env.read("sub/a").as_deref(), Some("old\n"));
}

/// Ignored files often hold secrets. One that was saved stays in this repository.
#[test]
fn saved_ignored_files_are_never_sent() {
    require_git!();
    let template = overwriting_env();
    let env = template.copy();
    env.write(".git/info/exclude", "/d/old\n");
    env.steps(&["d/old=API_KEY is hunter2"]);
    let secret = env.git(&["hash-object", "d/old"]);
    let secret = secret.trim();
    env.ok(&["switch", "o"]);
    env.git(&["cat-file", "-e", secret]);
    // Only Veyra's own ref leads to it.
    let reaches = |env: &Env, refs: &[&str]| env.git(&[&["rev-list", "--objects"], refs].concat()).contains(secret);
    assert!(reaches(&env, &["refs/veyra/keep"]));
    assert!(!reaches(&env, &["--exclude=refs/veyra/*", "--all", "--reflog"]));

    env.git(&["init", "-q", "--bare", "../remote"]);
    env.git(&["remote", "add", "origin", "../remote"]);
    env.git(&["switch", "-q", "main"]);
    env.ok(&["push", "-u", "origin", "main"]);
    env.ok(&["push", "--tags", "origin", "o", "brings"]);
    env.git(&["push", "-q", "--all", "origin"]);
    env.ok(&["bundle", "create", "../all.bundle", "main", "o", "brings", "clash", "later"]);
    env.git(&["clone", "-q", "--bare", "../all.bundle", "../unbundled"]);
    env.ok(&["clone", env.repo.to_str().unwrap(), "../cloned"]);
    for copy in ["../remote", "../unbundled", "../cloned"] {
        assert_eq!(env.git(&["-C", copy, "for-each-ref", "refs/veyra"]), "", "{copy}");
        env.git(&["-C", copy, "cat-file", "-e", "main"]);
        let there = git_cmd(&env, &["-C", copy, "cat-file", "-e", secret]).output().unwrap().status.success();
        assert!(!there, "{copy}");
    }

    // How to forget it, as documented.
    std::fs::remove_file(env.repo.join(".git/veyra/oplog.jsonl")).unwrap();
    env.git(&["update-ref", "-d", "refs/veyra/keep"]);
    env.git(&["gc", "-q", "--prune=now"]);
    assert!(!git_cmd(&env, &["cat-file", "-e", secret]).output().unwrap().status.success());
    env.ok(&["switch", "o"]);
    env.ok(&["undo"]);
}

/// Commands touch the files that the paths name, and no others: those that Git touches, also in a directory.
#[test]
fn paths_name_the_files_that_they_do_in_git() {
    require_git!();
    let template = magic_env();
    // `f` and `u` are files. An argument after a space that nothing follows is empty.
    let both = [
        "f/",
        "f/ g",
        "d/f/",
        "f/.",
        "./f//",
        "d/",
        "d/s/ g",
        "./",
        "*/",
        "d*/",
        ":(literal)f/",
        ":(icase)F/",
        "",
        "f ",
    ];
    let commands = [
        "add",
        "add -u",
        "restore",
        "restore --staged",
        "restore --source=old -S -W",
        "checkout old --",
        "reset old --",
        "rm -rfq",
        "clean -fq",
    ];
    let mut cases: Vec<(&str, String)> = Vec::new();
    for command in commands {
        // (Git for Windows doesn't say that `add f/` finds nothing, see below.)
        let is_same = |paths: &&&str| command != "add" || !paths.to_lowercase().contains("f/");
        cases.extend(both.iter().filter(is_same).map(|paths| ("", format!("{command} {paths}"))));
        if command == "add" {
            continue;
        }
        cases.extend(["../f/", "f/", ":/f/", "s/ ../g", ""].iter().map(|paths| ("d", format!("{command} {paths}"))));
    }
    let more = [
        ("", "restore --source=old f/"),
        ("", "restore --source=old gone/"),
        ("", "checkout f/"),
        ("", "checkout "),
        ("", "checkout old "),
        ("", "checkout old f/"),
        ("", "checkout -- f/"),
        ("", "reset -- f/"),
        ("", "reset "),
        ("", "rm -fq --cached f/"),
        ("", "rm -rfq --cached "),
        ("", "clean -fdq u/"),
        ("", "clean -fdq "),
        ("", "clean -fdq u n/"),
        ("", "mv f/ z"),
        ("", "mv  z"),
        ("", "mv f "),
    ];
    cases.extend(more.map(|(dir, command)| (dir, command.to_owned())));
    assert_all(&cases, |(dir, command)| magic_differs_from_git(&template, dir, command, false));

    let env = template.copy();
    let before = env.marked_state();
    for args in ["f/", "f/ g", "u/", "g u/", "-f u/", "-A f/", "f/.", "./f//", ":(literal)f/", ":(icase)F/", "../d/f/"]
    {
        let dir = if args.starts_with("..") { "d" } else { "." };
        let out = env.veyra(&[&["-C", dir, "add"][..], &args.split(' ').collect::<Vec<_>>()].concat()).assert().code(1);
        assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("did not match"), "{args}");
        assert_eq!(env.marked_state(), before, "add {args}");
    }
}

/// The directory of a submodule is a directory, so `sub/` is its entry in the index.
#[test]
fn a_submodule_can_be_named_as_a_directory() {
    require_git!();
    let env = Env::new();
    env.git(&["config", "maintenance.auto", "false"]);
    env.steps(&["f=f", "add f", "commit -qm f"]);
    let id = env.git(&["rev-parse", "HEAD"]).trim().to_owned();
    env.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{id},sub")]);
    std::fs::create_dir(env.repo.join("sub")).unwrap();
    for command in ["reset -- sub/", "restore --staged sub/", "rm -rfq --cached sub/", "reset -- sub/.", "reset -- f/"]
    {
        assert_eq!(magic_differs_from_git(&env, "", command, false), None);
    }
    for path in ["sub/", "sub", "sub/x"] {
        let args = ["diff", "--staged", "--name-only", "--", path];
        assert_eq!(env.ok(&args), env.git(&args), "{path}");
    }
}

/// `add -u` never adds a file that isn't tracked, whatever paths it is given.
#[test]
fn add_u_with_paths_leaves_untracked_files_alone() {
    require_git!();
    let template = magic_env();
    // A file in the place of a directory with tracked files, and the other way round; and one only going to be added.
    template.steps(&["rm -q -r -f --cached d/i", "d/new=new", "add -N d/new", "!g", "g/in=in", "!a.rs"]);
    std::fs::remove_dir_all(template.repo.join("d/s")).unwrap();
    template.steps(&["d/s=file"]);
    let paths =
        ["", ".", "d", "d/s", "g", "g/in", "u", "n", "d/u", "f u", "a.rs", "nope", ":/", "*", "*u", ":!f", "d :!d/f"];
    let mut cases: Vec<(&str, String)> = Vec::new();
    for paths in paths {
        cases.extend(["", "d"].map(|dir| (dir, format!("add -u {paths}").trim_end().to_owned())));
    }
    cases.extend(
        ["add -A", "add -A d", "add -A .", "add d/s", "add -f -u d", "add g/in", "add d/new"]
            .map(|c| ("", c.to_owned())),
    );
    cases.extend(["add -A", "add -A .", "add -A s"].map(|command| ("d", command.to_owned())));
    assert_all(&cases, |(dir, command)| magic_differs_from_git(&template, dir, command, command == "add -u d"));

    let env = template.copy();
    env.steps(&["d/secret.txt=s"]);
    let said = env.ok(&["add", "-u", "d"]);
    assert!(!said.contains("secret"), "{said}");
    assert!(git_status(&env).contains("?? d/secret.txt\n"));
}

/// `clean` stays in the current directory, unless paths say otherwise. With paths, `-d` changes nothing, as in Git.
#[test]
fn clean_removes_what_git_does() {
    require_git!();
    let template = magic_env();
    template.write(".git/info/exclude", "*.ign\n");
    template.steps(&["n/i.ign=i", "d/i.ign=i", "o/i.ign=i", "n/s/t/z=u", "(n)/x=u"]);
    let cases = [
        ("", ""),
        ("d", ""),
        ("d/s", ""),
        ("n", ""),
        ("n/s", ""),
        ("", "."),
        ("", "./"),
        ("d", "."),
        ("d", ".."),
        ("n", "."),
        ("n", "s"),
        ("", "n"),
        ("", "n/"),
        ("", "n*"),
        ("", "n/*"),
        ("", "n/s"),
        ("", "n/s/"),
        ("", "n/s/y"),
        ("", "u"),
        ("", "u n/x"),
        ("", "d"),
        ("", "d/n"),
        ("d", "n"),
        ("d", ":/n"),
        ("d", ":/"),
        ("d", "../n/s ."),
        ("", "?"),
        ("", "*"),
        ("", "*/s"),
        ("", "n/?/"),
        ("", "n/*/"),
        ("", "n/s/?/"),
        ("", "(?)/"),
        ("", "(*/"),
        ("", "n/?"),
        ("", "(n)"),
        ("", ":(icase)N"),
        ("", ":(glob)n"),
        ("", ":(glob)*"),
        ("", ":(glob)n/*"),
        ("", ":(glob)n/*/"),
        ("", ":(glob)(*/"),
        ("", ":(glob)*/x"),
        ("", ":(glob)**/x"),
        ("", "f"),
        ("", "nope"),
        ("", "o"),
        ("", "n/i.ign"),
        ("", ":!n"),
        ("d", ":!u"),
    ];
    let mut all: Vec<(&str, String)> = Vec::new();
    for (dir, paths) in cases {
        all.extend(["clean -fq", "clean -fdq"].map(|c| (dir, format!("{c} {paths}").trim_end().to_owned())));
    }
    assert_all(&all, |(dir, command)| magic_differs_from_git(&template, dir, command, *dir == "d"));

    // `-n` says what `-f` does.
    for (dir, args) in [("d", &[][..]), ("d", &["-d"]), ("", &["n"]), ("d", &["../n/s", "u"])] {
        let env = template.copy();
        let dry = env.ok(&[&["-C", &format!("./{dir}"), "clean", "-n"], args].concat());
        let done = env.ok(&[&["-C", &format!("./{dir}"), "clean", "-f"], args].concat());
        assert_eq!(dry.replace("Would remove ", "Removing "), done, "{args:?} in {dir}");
        assert!(!done.is_empty());
    }

    // Ignored files stay. (With such a pattern, Git deletes those too.)
    let env = template.copy();
    env.ok(&["clean", "-f", "*/"]);
    let left = ["n/x", "n/s/y", "n/i.ign", "o/i.ign", "d/i.ign"].map(|path| env.repo.join(path).exists());
    assert_eq!(left, [false, false, true, true, true]);
    // `?/` doesn't match `n/s/`, so it isn't for all that is in `n`.
    let env = template.copy();
    let before = env.marked_state();
    env.ok(&["clean", "-f", "?/"]);
    assert_eq!(env.marked_state(), before);

    // Another repository stays, and so does an empty directory. (Git deletes an empty one.)
    let env = template.copy();
    env.write("n/repo/x", "x\n");
    git_in(&env, &env.repo.join("n/repo"), &["init", "-q"]);
    std::fs::create_dir(env.repo.join("empty")).unwrap();
    env.ok(&["clean", "-f", "."]);
    assert_eq!(env.read("n/repo/x").as_deref(), Some("x\n"));
    assert!(env.repo.join("n/repo/.git").is_dir() && env.repo.join("empty").is_dir());
}

/// `reset <commit> -- <paths>` puts the commit's version of these files into the index, and changes nothing else.
#[test]
fn reset_of_paths_to_a_commit_matches_git() {
    require_git!();
    let template = old_and_new_env();
    template.steps(&[
        "f=staged",
        "d/a=staged",
        "add f d/a",
        "f=mine",
        "more=staged",
        "add more",
        "add -N new",
        "un=un",
    ]);
    // In the commits, `swap` is a file or `swap/in` is.
    let swapped = template.copy();
    swapped.steps(&["rm -q -r --cached swap"]);
    std::fs::remove_dir_all(swapped.repo.join("swap")).unwrap();
    swapped.steps(&["swap=file", "add swap"]);
    let cases = [
        ("", "reset old -- f"),
        ("", "reset old f"),
        ("", "reset old -- ."),
        ("", "reset old ."),
        ("", "reset HEAD~1 -- f x"),
        ("", "reset old^{tree} -- f"),
        ("", "reset HEAD -- f"),
        ("", "reset new -- f"),
        // Only in the commit, only in the index, in neither.
        ("", "reset old -- gone"),
        ("", "reset old gone"),
        ("", "reset old -- new"),
        ("", "reset old -- more"),
        ("", "reset old -- un"),
        ("", "reset old -- nope"),
        ("", "reset old nope"),
        ("", "reset old -- d"),
        ("", "reset old d/"),
        ("", "reset old -- d/*"),
        ("", "reset old -- :!f"),
        ("", "reset old . :!d"),
        ("", "reset --mixed old -- f"),
        ("d", "reset old -- a"),
        ("d", "reset old a"),
        ("d", "reset old -- ../f"),
        ("d", "reset old -- ."),
        ("d", "reset old -- :/f"),
        ("d", "reset old:d -- :/a"),
        // Mistakes.
        ("", "reset nope -- f"),
        ("", "reset old:f -- f"),
        ("", "reset f -- d"),
        ("", "reset nope f"),
        ("", "reset f nope"),
        ("", "reset f d"),
        ("", "reset --hard old -- f"),
        ("", "reset --hard old f"),
        ("", "reset --hard -- f"),
        ("", "reset --soft old -- f"),
        ("", "reset --soft -- f"),
        // A file in the place of a directory.
        ("", "reset old -- swap"),
        ("", "reset old -- swap/in"),
        ("", "reset old swap"),
    ];
    let check = |template: &Env, (dir, command): &(&str, &str)| {
        magic_differs_from_git(template, dir, command, !command.contains("nope"))
    };
    assert_all(&cases, |case| check(&template, case));
    let cases = [
        "reset new -- swap/in",
        "reset new -- swap",
        "reset old -- swap",
        "reset -- swap/in",
        "reset -- .",
        "reset new swap/in",
    ];
    assert_all(&cases.map(|command| ("", command)), |case| check(&swapped, case));

    let env = template.copy();
    let said = env.ok(&["reset", "old", "--", "f"]);
    assert!(said.contains('f') && said.contains("old"), "{said}");
    let undone = env.ok(&["undo"]);
    assert!(undone.starts_with("Undid reset"), "{undone}");
}

/// The index never has both a file and something in a directory of that name. Git can't make a commit from that.
#[test]
fn the_index_never_has_a_file_and_a_directory_of_one_name() {
    require_git!();
    let env = Env::new();
    env.git(&["config", "maintenance.auto", "false"]);
    env.steps(&[
        "pit/in=in",
        "k=k",
        "add .",
        "commit -qm dir",
        "tag dir",
        "rm -q -r pit",
        "pit=file",
        "add pit",
        "commit -qm file",
        "tag file",
    ]);
    // Staged as a file, and a directory on disk; and the other way round.
    let dir_on_disk = env.copy();
    dir_on_disk.steps(&["!pit", "pit/in=in", "pit/more=more"]);
    let file_on_disk = env.copy();
    file_on_disk.steps(&["reset -q --hard dir"]);
    std::fs::remove_dir_all(file_on_disk.repo.join("pit")).unwrap();
    file_on_disk.steps(&["pit=file"]);
    for template in [&dir_on_disk, &file_on_disk] {
        for command in ["add pit/in", "add pit", "add -u pit", "add -u", "add .", "add -A", "commit -qam x"] {
            assert_eq!(magic_differs_from_git(template, "", command, false), None);
        }
    }
    let one_of_them = |env: &Env| {
        let index = env.git(&["ls-files"]);
        assert!(!(index.contains("pit\n") && index.contains("pit/")), "{index}");
        env.git(&["write-tree"]);
        env.ok(&["status"]);
    };
    // These refuse, where Git replaces the staged file (see COMPATIBILITY.md). Whatever they do, the index is valid.
    for (template, at) in [(&env, "dir"), (&dir_on_disk, "dir"), (&file_on_disk, "file"), (&file_on_disk, "dir")] {
        for command in ["restore --staged", "restore --staged --worktree", "restore", "checkout", "reset"] {
            for path in ["pit/in", "pit", "."] {
                let env = template.copy();
                let mut args: Vec<&str> = command.split(' ').collect();
                let source = format!("--source={at}");
                args.extend(if command.starts_with("restore") {
                    vec![source.as_str(), path]
                } else {
                    vec![at, "--", path]
                });
                let _ = env.veyra(&args).output().unwrap();
                one_of_them(&env);
            }
        }
    }
}

/// `grep` searches the current directory, and names the files as they are named from there, like Git.
#[test]
fn grep_in_a_directory_matches_git() {
    require_git!();
    let env = magic_env();
    env.steps(&["tag new HEAD"]);
    let searches = [
        "mine",
        "-l mine",
        "-c mine",
        "-n mine",
        "--cached -l staged",
        "-l old old",
        "old old",
        "-c old old",
        "mine -- .",
        "-l mine -- s",
        "-l mine -- ..",
        "-l mine -- :/",
        "-c mine -- ../f",
        "mine -- :!f",
        "-l mine -- f/",
        "-l mine -- ",
        "-l old old -- :/f",
        "-l --full-name mine",
        "--full-name old old -- :/",
        "nothing-like-it",
    ];
    let cases: Vec<(&str, &str)> = ["", "d", "d/s", "n"].iter().flat_map(|dir| searches.map(|s| (*dir, s))).collect();
    assert_all(&cases, |(dir, search)| {
        let args: Vec<&str> = std::iter::once("grep").chain(search.split(' ')).collect();
        let [git, veyra] = [false, true].map(|veyra| {
            let out = tool(&env, veyra, &args).current_dir(env.repo.join(dir)).output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap())
        });
        (git != veyra).then(|| format!("grep {search} in {dir:?}:\nveyra {veyra:?}\ngit   {git:?}"))
    });
    // `--json` has paths from the top, as everywhere.
    let found: serde_json::Value = serde_json::from_str(&env.ok(&["-C", "d/s", "grep", "--json", "mine"])).unwrap();
    assert_eq!(found, serde_json::json!([{"path": "d/s/f", "line": 1, "text": "mine"}]));
}

/// The commands that only look take paths as Git does.
#[test]
fn paths_name_the_files_that_they_do_in_git_to_look_at() {
    require_git!();
    let env = magic_env();
    let mut cases: Vec<(&str, String)> = Vec::new();
    for paths in ["f/", "d/", "d/f/ g", "", "f ", ".", "*/", ":(icase)F/"] {
        let commands =
            ["diff --name-only --", "diff --staged --name-only --", "diff --name-only old --", "log --format=%s --"];
        cases.extend(commands.map(|command| ("", format!("{command} {paths}"))));
    }
    cases.extend(
        ["diff --name-only ", "log --format=%s ", "archive HEAD f/", "archive HEAD "].map(|c| ("", c.to_owned())),
    );
    cases.extend(
        ["diff --name-only -- ", "diff --name-only", "log --format=%s -- ../f/", "log --format=%s"]
            .map(|c| ("d", c.to_owned())),
    );
    assert_all(&cases, |(dir, command)| {
        let run = |veyra: bool| {
            let mut args: Vec<&str> = command.split(' ').collect();
            if veyra && args[0] == "log" {
                args[1] = "--json";
            }
            let out = tool(&env, veyra, &args).current_dir(env.repo.join(dir)).output().unwrap();
            let mut said = String::from_utf8_lossy(&out.stdout).into_owned();
            if veyra && args[0] == "log" && out.status.success() {
                let log: serde_json::Value = serde_json::from_str(&said).unwrap();
                said =
                    log.as_array().unwrap().iter().map(|c| format!("{}\n", c["summary"].as_str().unwrap())).collect();
            }
            (out.status.success(), if args[0] == "archive" { String::new() } else { said })
        };
        let (git, veyra) = (run(false), run(true));
        (git != veyra).then(|| format!("{command} in {dir:?}:\nveyra {veyra:?}\ngit   {git:?}"))
    });
}

/// An empty path is what a script passes if a variable isn't set. It never means everything: every command that takes
/// paths refuses it before anything happens.
#[test]
fn an_empty_path_is_refused_by_every_command() {
    require_git!();
    let env = old_and_new_env().copy();
    env.steps(&["n1=n1", "f=staged", "d/a=staged", "add f d/a", "f=mine", "d/a=mine"]);
    env.ok(&["checkpoint", "-m", "x"]);
    let id: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let id = id[0]["id"].as_str().unwrap().to_owned();
    let before = env.marked_state();
    let journal = || std::fs::read(env.repo.join(".git/veyra/oplog.jsonl")).unwrap();
    let entries = journal();
    let commands = [
        "restore",
        "restore --staged",
        "restore -S -W",
        "restore --source=old",
        "discard",
        "unstage",
        "checkout --",
        "checkout old --",
        "checkout old",
        "checkout f",
        "checkout",
        "reset",
        "reset --",
        "reset old --",
        "reset old",
        "reset --hard",
        "add",
        "add -u",
        "add -A",
        "add -p",
        "rm -r -f",
        "rm --cached -r -f",
        "rm -n -r",
        "rm -r --ignore-unmatch",
        "mv f",
        "clean -f",
        "clean -f -d",
        "clean -n",
        "diff --",
        "diff",
        "diff --staged --stat --",
        "log --",
        "log",
        "grep mine --",
        "archive HEAD",
        "blame",
        "checkpoint diff ID --",
        "checkpoint restore ID",
        "submodule init",
        "submodule update",
        "ai resolve",
        "intent suggest --dry-run",
        "rerere forget",
    ];
    let refuses = |dir: &str, args: &[&str]| {
        let said = env.veyra(args).current_dir(env.repo.join(dir)).assert().code(1).stdout("");
        assert_eq!(env.marked_state(), before, "{args:?} in {dir:?}");
        assert!(journal() == entries, "{args:?} is in the journal");
        String::from_utf8_lossy(&said.get_output().stderr).into_owned()
    };
    for command in commands {
        let args: Vec<&str> = command.split(' ').map(|a| if a == "ID" { id.as_str() } else { a }).collect();
        for dir in ["", "d"] {
            let said = refuses(dir, &[&args[..], &[""]].concat());
            assert!(said.contains("empty"), "{command}: {said}");
        }
    }
    refuses("", &["restore", "f", ""]);
    refuses("", &["clean", "-f", "", "n1"]);
    refuses("", &["add", "", ":!f"]);
    refuses("d", &["mv", "", "x"]);
    refuses("d", &["mv", "a", ""]);
    // Also in a list.
    for (list, nul) in [("f\n\nd/a\n", false), ("\n", false), ("f\0\0", true), ("\"\"\n", false)] {
        env.write(".git/list", list);
        let list = format!("--pathspec-from-file={}", env.repo.join(".git/list").display());
        for command in [&["rm", "-r", "-f"][..], &["restore"], &["restore", "-S", "-W"], &["restore", "--staged"]] {
            let nul: &[&str] = if nul { &["--pathspec-file-nul"] } else { &[] };
            refuses("d", &[command, &[&list], nul].concat());
        }
    }
}

/// What Git and Veyra note about what is in progress, below the Git directory.
const NOTES: &[&str] = &[
    "MERGE_HEAD",
    "MERGE_MODE",
    "MERGE_MSG",
    "MERGE_RR",
    "MERGE_AUTOSTASH",
    "AUTO_MERGE",
    "SQUASH_MSG",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "ORIG_HEAD",
    "BISECT_START",
    "BISECT_TERMS",
    "BISECT_NAMES",
    "BISECT_LOG",
    "BISECT_EXPECTED_REV",
    "BISECT_ANCESTORS_OK",
    "sequencer",
    "rebase-merge",
    "rebase-apply",
];

/// `work` (checked out) and `other` start at `base`. Rebasing `work` onto `other` stops at `w1` (in `a`) and at `w3`
/// (in `b`), but not at `w2`. The commits of `side` are fine on their own, the last two conflict with `work`.
fn progress_env() -> Env {
    let env = Env::new();
    env.steps(&["config gc.auto 0", "config maintenance.auto false", "config rerere.enabled true"]);
    env.steps(&["a=base", "b=base", "k=base", ".gitignore=ignored", "add .", "commit -qm base", "branch base"]);
    env.steps(&["switch -qc other", "a=other", "add a", "commit -qm o1", "b=other", "add b", "commit -qm o2"]);
    env.steps(&["switch -qc side base", "s=side", "add s", "commit -qm s1", "a=side", "add a", "commit -qm s2"]);
    env.steps(&["b=side", "add b", "commit -qm s3"]);
    env.steps(&["switch -qc work base", "a=work", "add a", "commit -qm w1", "n=new", "add n", "commit -qm w2"]);
    env.steps(&["b=work", "add b", "commit -qm w3", "u=untracked"]);
    awk_editor(&env, "edit-first", r#"NR == 1 { sub(/^pick/, "edit") } { print }"#);
    env
}

impl Env {
    /// All that `undo` and `redo` have to bring back. Without `files`, not what is in the working tree.
    fn everything(&self, files: bool) -> String {
        fn read(path: &std::path::Path, name: String, out: &mut String) {
            if path.is_dir() {
                let mut names: Vec<_> = std::fs::read_dir(path).unwrap().map(|e| e.unwrap().file_name()).collect();
                names.sort();
                out.push_str(&format!("{name}/\n"));
                for file in names {
                    read(&path.join(&file), format!("{name}/{}", file.to_string_lossy()), out);
                }
            } else if let Ok(content) = std::fs::read(path) {
                out.push_str(&format!("{name}: {:?}\n", String::from_utf8_lossy(&content)));
            }
        }
        let git = |args: &[&str]| String::from_utf8(git_cmd(self, args).output().unwrap().stdout).unwrap();
        let mut out = format!(
            "HEAD {}{}{}{}",
            std::fs::read_to_string(self.repo.join(".git/HEAD")).unwrap(),
            git(&["for-each-ref", "--exclude=refs/veyra"]),
            git(&["ls-files", "-s"]),
            git(&["stash", "list", "--format=%gd %H %gs"]),
        );
        for note in NOTES {
            read(&self.repo.join(".git").join(note), (*note).to_owned(), &mut out);
        }
        if files {
            out.push_str(&format!("{}\n{:?}\n", git_status(self), exact_files(&self.repo)));
        }
        out
    }

    /// The files that say what is in progress, without those that mean nothing on their own. (Git leaves them behind,
    /// and an empty `MERGE_RR`.)
    fn in_progress(&self) -> Vec<&'static str> {
        let there = |note: &&'static str| {
            let path = self.repo.join(".git").join(note);
            path.exists() && (*note != "MERGE_RR" || std::fs::read(&path).unwrap() != b"")
        };
        let means_something = |note: &&'static str| !["ORIG_HEAD", "AUTO_MERGE", "REBASE_HEAD"].contains(note);
        NOTES.iter().copied().filter(means_something).filter(there).collect()
    }

    /// What Git and Veyra can be compared by: the last commit, the branches, the index, the files, the stash list, and
    /// what is in progress.
    fn outcome(&self) -> String {
        let git = |args: &[&str]| String::from_utf8(git_cmd(self, args).output().unwrap().stdout).unwrap();
        format!(
            "{}{}{}{}{}{}{:?}\n{:?}\n",
            git(&["log", "-1", "--format=%s|%an|%T|%P"]),
            git(&["rev-parse", "--abbrev-ref", "HEAD"]),
            git(&["for-each-ref", "--format=%(refname)", "refs/heads"]),
            git(&["ls-files", "-s"]),
            git_status(self),
            self.stashes(),
            exact_files(&self.repo),
            self.in_progress(),
        )
    }

    /// `v …` for Veyra, or `g …` for Git.
    fn run(&self, command: &str) -> std::process::Output {
        let (tool, args) = command.split_once(' ').unwrap();
        let args: Vec<&str> = args.split(' ').collect();
        let mut cmd = if tool == "v" { self.veyra(&args) } else { git_cmd(self, &args) };
        cmd.env("GIT_EDITOR", "true").env("GIT_SEQUENCE_EDITOR", self.edit_first());
        cmd.output().unwrap()
    }

    /// Like [`Env::steps`], with `v …` for Veyra, both of which may fail, and with `fix`, which resolves conflicts.
    fn go(&self, steps: &[&str]) {
        for step in steps {
            match step.split_once(' ').map_or(*step, |(tool, _)| tool) {
                "v" | "g" => _ = self.run(step),
                "fix" => {
                    for file in self.git(&["diff", "--name-only", "--diff-filter=U"]).lines() {
                        self.write(file, "resolved\n");
                    }
                    self.ok(&["add", "-u"]);
                }
                _ => self.steps(&[step]),
            }
        }
    }

    /// Its id in the journal.
    fn newest_operation(&self) -> String {
        let log: serde_json::Value = serde_json::from_str(&self.ok(&["op", "log", "--json"])).unwrap();
        log[0]["id"].as_str().unwrap().to_owned()
    }

    /// A sequence editor that stops at the first commit, for editing it. (Copies of a repository share it.)
    fn edit_first(&self) -> String {
        format!("sh {}", self.home.join("edit-first.sh").to_string_lossy().replace('\\', "/"))
    }
}

const THREE_STASHES: &[&str] =
    &["a=1", "g stash push -qm one", "a=2", "v stash push -m two", "k=3", "v stash push -m three"];

/// Everything that one command changes about what is in progress is taken back by `undo`, and done again by `redo`.
#[test]
fn undo_and_redo_restore_what_is_in_progress() {
    require_git!();
    let template = progress_env();
    // What comes before, and the command.
    let cases: &[(&[&str], &str)] = &[
        // It stops.
        (&[], "v rebase other"),
        // … again, at a later commit.
        (&["v rebase other", "fix"], "v rebase --continue"),
        // … and ends.
        (&["v rebase other", "fix", "v rebase --continue", "fix"], "v rebase --continue"),
        (&["v rebase other"], "v rebase --skip"),
        (&["v rebase other", "v rebase --skip"], "v rebase --skip"),
        (&["v rebase other"], "v rebase --abort"),
        (&["v rebase other", "fix", "v rebase --continue"], "v rebase --abort"),
        (&["v rebase other"], "v add a"),
        (&["v rebase other", "fix"], "v commit -m by-hand"),
        (&["v rebase other"], "v reset --hard"),
        (&["g checkout -q --detach"], "v rebase other"),
        // Git started it.
        (&["g rebase other", "fix"], "v rebase --continue"),
        (&["g rebase other"], "v rebase --skip"),
        (&["g rebase other"], "v rebase --abort"),
        (&["g rebase --apply other", "fix"], "v commit -m by-hand"),
        // … and had put changes aside. They come back when it ends.
        (&["k=edited", "g rebase --autostash other"], "v rebase --abort"),
        (&["a=edited", "g rebase --autostash other"], "v rebase --abort"),
        (&["k=edited", "g rebase --autostash other", "fix"], "v rebase --continue"),
        (&["k=edited", "g rebase --autostash other", "fix", "v rebase --continue", "fix"], "v rebase --continue"),
        (&["k=edited", "g rebase --autostash other", "v rebase --skip"], "v rebase --skip"),
        (&["a=edited", "g rebase --autostash other", "fix", "v rebase --continue", "fix"], "v rebase --continue"),
        // Interactive.
        (&[], "v rebase -i base"),
        (&["v rebase -i base", "a=amended", "v add a"], "v commit --amend -m amended"),
        (&["v rebase -i base", "a=amended", "v add a"], "v rebase --continue"),
        (&["v rebase -i base"], "v rebase --abort"),
        (&["g rebase -i base"], "v rebase --continue"),
        (&[], "v rebase -i other"),
        (&["v rebase -i other", "fix"], "v rebase --continue"),
        // Merges.
        (&[], "v merge other"),
        (&[], "v merge --no-ff other"),
        (&["v merge --no-ff other", "fix"], "v commit -m merged"),
        (&["v merge --no-ff other", "fix"], "v merge --continue"),
        (&["v merge --no-ff other"], "v merge --abort"),
        (&["g merge --no-ff other"], "v merge --abort"),
        (&["g merge --no-ff other", "fix"], "v commit -m merged"),
        (&["g merge --no-ff other"], "v reset --hard"),
        (&["k=edited", "g merge --autostash other", "fix"], "v commit -m merged"),
        (&["a=edited", "g merge --autostash other", "fix"], "v commit -m merged"),
        (&["k=edited", "g merge --autostash other"], "v merge --abort"),
        (&["k=edited", "g merge --autostash other"], "v reset"),
        (&["k=edited", "g merge --autostash other"], "v reset --hard HEAD~1"),
        (&["k=edited", "g merge --autostash other"], "v switch --force side"),
        (&["g merge -q --squash side~2"], "v commit -m squashed"),
        (&["k=edited", "g merge -q --squash --autostash side~2"], "v commit -m squashed"),
        // One commit.
        (&[], "v cherry-pick other"),
        (&["v cherry-pick other", "fix"], "v cherry-pick --continue"),
        (&["v cherry-pick other", "fix"], "v commit -m picked"),
        (&["v cherry-pick other"], "v cherry-pick --skip"),
        (&["v cherry-pick other"], "v cherry-pick --abort"),
        (&["b=later", "add b", "commit -qm w4"], "v revert HEAD~1"),
        (&["b=later", "add b", "commit -qm w4", "v revert HEAD~1", "fix"], "v revert --continue"),
        (&["b=later", "add b", "commit -qm w4", "v revert HEAD~1"], "v revert --abort"),
        // Several.
        (&["g cherry-pick side~2 side~1 side"], "v cherry-pick --abort"),
        (&["g cherry-pick side~2 side~1 side"], "v cherry-pick --skip"),
        (&["g cherry-pick side~2 side~1 side", "fix"], "v commit -m picked"),
        (&["v cherry-pick side~2 side~1 side"], "v cherry-pick --abort"),
        (&["v cherry-pick side~2 side~1 side", "fix", "v cherry-pick --continue"], "v cherry-pick --abort"),
        (&["v cherry-pick side~2 side~1 side", "fix", "v cherry-pick --continue", "fix"], "v cherry-pick --continue"),
        (&["v cherry-pick side~2 side~1 side", "v cherry-pick --skip"], "v cherry-pick --skip"),
        // Bisection.
        (&[], "v bisect start"),
        (&["v bisect start"], "v bisect bad HEAD"),
        (&["v bisect start HEAD"], "v bisect good base"),
        (&["v bisect start HEAD base"], "v bisect skip"),
        (&["v bisect start HEAD base"], "v bisect reset"),
        (&["g bisect start HEAD base"], "v bisect good"),
        (&["g bisect start HEAD base"], "v bisect reset"),
        // Neither.
        (&["a=stashed", "g stash -q", "a=other", "add a", "commit -qm x"], "v stash pop"),
        (&["g bisect start HEAD base", "g checkout -q work"], "v merge other"),
        // They end because their changes are put away, or because HEAD goes elsewhere.
        (&["g merge --no-ff --no-commit side~2"], "v stash"),
        (&["g merge --no-ff --no-commit side~2", "k=edited"], "v stash push -u"),
        (&["g merge --no-ff --no-commit side~2"], "v stash push --keep-index"),
        (&["g merge other", "fix"], "v stash"),
        (&["n=edited", "g merge --autostash other", "fix"], "v stash"),
        (&["g merge -q --squash side~2"], "v stash"),
        (&["g merge -q --squash side~2"], "v reset --hard"),
        (&["g cherry-pick side~2 side~1 side", "fix"], "v stash"),
        (&["g revert -n HEAD~1"], "v stash"),
        (&["g rebase other", "fix"], "v stash"),
        (&["g merge --no-ff --no-commit side~2"], "v checkout -b new HEAD~1"),
        (&["n=edited", "g merge --autostash side~2 --no-ff --no-commit"], "v checkout HEAD~1"),
        (&["g cherry-pick side~2 side~1 side", "fix"], "v checkout -b new HEAD~1"),
        (&["g revert -n HEAD~1"], "v checkout HEAD~0"),
        (&["g rebase other", "fix"], "v checkout -b new"),
        (&["g cherry-pick other", "fix"], "v reset --soft HEAD~1"),
        (&["g revert -n HEAD~1"], "v reset --soft"),
        (&["g merge -q --squash side~2"], "v reset --soft HEAD~1"),
        (&["v rebase -i base", "k=staged", "v add k"], "v rebase --skip"),
        (&["v rebase -i base", "g merge other"], "v rebase --skip"),
        (&["v rebase -i base", "g merge --no-ff --no-commit side~2"], "v rebase --abort"),
        (&["g merge --no-ff --no-commit side~2"], "v bisect start HEAD base"),
        (&["g bisect start HEAD base", "g merge --no-ff --no-commit side~2"], "v bisect good"),
        (&["g bisect start HEAD base", "g merge --no-ff --no-commit side~2"], "v bisect reset"),
        (&["g switch -qc oct base", "g merge --no-ff --no-commit side~2 work"], "v commit -m done"),
        // The stash list.
        (&["a=1"], "v stash push -m one"),
        (&["a=1", "v stash push -m one"], "v stash drop"),
        (&["a=1", "v stash push -m one"], "v stash pop"),
        (&["a=1", "v stash push -m one"], "v stash clear"),
        (&["a=1", "v stash push -m one", "a=2"], "v stash push -m two"),
        (&["a=1", "v stash push -m one", "a=2", "v stash push -m two"], "v stash drop"),
        (&["a=1", "v stash push -m one", "a=2", "v stash push -m two"], "v stash drop stash@{1}"),
        (&["a=1", "v stash push -m one", "a=2", "v stash push -m two"], "v stash pop stash@{1}"),
        (&["a=1", "v stash push -m one", "a=2", "v stash push -m two"], "v stash clear"),
        (THREE_STASHES, "v stash drop"),
        (THREE_STASHES, "v stash drop stash@{1}"),
        (THREE_STASHES, "v stash drop stash@{2}"),
        (THREE_STASHES, "v stash pop"),
        (THREE_STASHES, "v stash clear"),
    ];
    let failures = std::sync::Mutex::new(Vec::new());
    let check = |(before, command): &(&[&str], &str)| {
        let env = template.copy();
        env.go(before);
        let start = env.everything(true);
        let differs = |what: &str, is: &str, was: &str| {
            let lines = |a: &str, b: &str| {
                a.lines().filter(|l| !b.lines().any(|o| o == *l)).map(|l| format!("\n    {l}")).collect::<String>()
            };
            let text = format!("{before:?}, {command}: {what}\n  is:{}\n  was:{}", lines(is, was), lines(was, is));
            failures.lock().unwrap().push(text);
        };
        let earlier = env.operations().len();
        env.go(&[command]);
        let end = env.everything(true);
        if start == end {
            return differs("changed nothing", "", "");
        }
        // One for every commit. (What Git did before the command is recorded, too.)
        let log = env.operations();
        let steps = log[..log.len() - earlier].iter().filter(|kind| *kind != "external").count();
        for round in 1..3 {
            (0..steps).for_each(|_| env.go(&["v undo"]));
            let is = env.everything(true);
            if is != start {
                return differs(&format!("undo {round}"), &is, &start);
            }
            (0..steps).for_each(|_| env.go(&["v redo"]));
            let is = env.everything(true);
            if is != end {
                return differs(&format!("redo {round}"), &is, &end);
            }
        }
        env.git(&["fsck", "--strict", "--no-dangling"]);
    };
    std::thread::scope(|s| {
        for part in cases.chunks(cases.len().div_ceil(4)) {
            s.spawn(move || part.iter().for_each(check));
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{} of {}:\n{}", failures.len(), cases.len(), failures.join("\n"));
}

/// What `undo` and `redo` bring back isn't only the same files: Git and Veyra can go on with it.
#[test]
fn what_undo_and_redo_restore_can_be_continued_and_aborted() {
    require_git!();
    let template = progress_env();
    let subjects = |env: &Env| env.git(&["log", "--format=%s", "-6"]).replace('\n', " ");
    // What comes before, and what is in progress then.
    let cases: &[(&[&str], &str)] = &[
        (&["v rebase other", "v undo", "v redo"], "rebase"),
        (&["v rebase other", "fix", "v rebase --continue", "v undo"], "rebase"),
        (&["v rebase other", "fix", "v rebase --continue", "v undo", "v redo"], "rebase"),
        (&["v rebase other", "v rebase --abort", "v undo"], "rebase"),
        (&["v rebase other", "fix", "v rebase --continue", "fix", "v rebase --continue", "v undo"], "rebase"),
        (&["v rebase other", "v rebase --skip", "v undo"], "rebase"),
        (&["g rebase other", "v checkpoint", "g rebase --abort", "v undo"], "rebase"),
        (&["v merge --no-ff other", "v undo", "v redo"], "merge"),
        (&["v merge --no-ff other", "v merge --abort", "v undo"], "merge"),
        (&["v cherry-pick side~2 side~1 side", "v undo", "v redo"], "cherry-pick"),
        (&["v cherry-pick side~2 side~1 side", "v cherry-pick --abort", "v undo"], "cherry-pick"),
    ];
    let check = |(steps, what): &(&[&str], &str)| {
        for tool in ["v", "g"] {
            let env = template.copy();
            env.go(steps);
            let said = env.git(&["status"]);
            let phrase = match *what {
                "rebase" => "You are currently rebasing branch 'work'",
                "merge" => "All conflicts fixed but you are still merging",
                _ => "currently cherry-picking",
            };
            let phrase = if *what == "merge" && !said.contains(phrase) { "You have unmerged paths" } else { phrase };
            assert!(said.contains(phrase), "{steps:?}: {said}");
            for _ in 0..4 {
                env.go(&["fix", &format!("{tool} {what} --continue")]);
            }
            let expected = match *what {
                "rebase" => "w3 w2 w1 o2 o1 base ",
                "merge" => "Merge branch 'other' into work",
                _ => "s3 s2 s1 w3 w2 w1 ",
            };
            assert!(subjects(&env).starts_with(expected), "{steps:?} with {tool}: {}", subjects(&env));
            assert_eq!(git_status(&env), "?? u\n", "{steps:?}");
            let said = env.git(&["status"]);
            assert!(!said.contains("currently") && said.contains("On branch work"), "{steps:?} with {tool}: {said}");

            let env = template.copy();
            let work = env.git(&["rev-parse", "work"]);
            env.go(steps);
            env.go(&[&format!("{tool} {what} --abort")]);
            assert_eq!(env.git(&["rev-parse", "HEAD"]), work, "{steps:?} aborted with {tool}");
            let said = env.git(&["status"]);
            assert!(!said.contains("currently") && said.contains("On branch work"), "{steps:?} with {tool}: {said}");
            assert_eq!(git_status(&env), "?? u\n", "{steps:?} aborted with {tool}");
        }
    };
    std::thread::scope(|s| {
        for part in cases.chunks(cases.len().div_ceil(4)) {
            s.spawn(move || part.iter().for_each(check));
        }
    });
}

/// After undoing a rebase that stopped, nothing is in progress.
#[test]
fn undo_of_a_stopped_rebase_ends_it() {
    require_git!();
    let env = progress_env();
    let status = env.git(&["status"]);
    env.veyra(&["rebase", "other"]).assert().failure();
    let said = env.ok(&["undo"]);
    assert!(said.contains("state    no longer in progress: a rebase"), "{said}");
    assert_eq!(env.git(&["status"]), status);
    assert!(!env.repo.join(".git/rebase-merge").exists());
    assert!(!git_quiet(&env, &["rebase", "--continue"]).status.success());
    // Another one can start.
    let said = env.ok(&["redo"]);
    assert!(said.contains("state    rebase in progress again"), "{said}");
    env.ok(&["undo"]);
    env.veyra(&["rebase", "other"]).assert().failure().stdout(predicate::str::contains("CONFLICT"));
}

/// Undo doesn't put one thing in progress in the place of another that began since.
#[test]
fn undo_refuses_to_end_what_began_since() {
    require_git!();
    let env = progress_env();
    env.go(&["v rebase other", "v rebase --abort"]);
    let id = env.newest_operation();
    env.go(&["g bisect start HEAD base", "g checkout -q work", "v checkpoint"]);
    env.go(&["v cherry-pick other"]);
    let before = env.everything(true);
    let said = env.veyra(&["undo", "--op", &id]).assert().failure().get_output().stderr.clone();
    let said = String::from_utf8_lossy(&said).into_owned();
    assert!(said.contains("what is in progress (now a cherry-pick and a bisection)"), "{said}");
    assert_eq!(env.everything(true), before);
    env.ok(&["undo", "--force", "--op", &id]);
    assert!(env.git(&["status"]).contains("You are currently rebasing"));
    assert!(!env.repo.join(".git/CHERRY_PICK_HEAD").exists());
    // (With everything that --force replaced.)
    env.ok(&["op", "restore", "--before", &env.newest_operation()]);
    assert_eq!(env.everything(true), before);
}

/// A commit made while a rebase is stopped uses up the message that was prepared for it, like Git's.
#[test]
fn a_commit_during_a_rebase_leaves_no_message_behind() {
    require_git!();
    let template = progress_env();
    for (start, stop) in [("v", "rebase other"), ("g", "rebase other"), ("v", "rebase -i base")] {
        let notes = |tool: &str| {
            let env = template.copy();
            env.go(&[&format!("{start} {stop}"), "a=resolved", "add a", &format!("{tool} commit -m by-hand")]);
            let git = env.repo.join(".git");
            let there: Vec<_> = ["MERGE_MSG", "SQUASH_MSG", "CHERRY_PICK_HEAD", "MERGE_HEAD", "AUTO_MERGE", "MERGE_RR"]
                .into_iter()
                .filter(|f| std::fs::read(git.join(f)).is_ok_and(|content| !content.is_empty()))
                .collect();
            env.go(&[&format!("{tool} rebase --continue")]);
            (there, env.git(&["log", "-3", "--format=%s"]), git.join("rebase-merge").exists())
        };
        assert_eq!(notes("v"), notes("g"), "{start} {stop}");
    }
}

/// What waits for its commit or for being continued, as Git leaves it, and the word for it when a command refuses to
/// switch branches because of it. Without one, nothing is in the way.
const UNFINISHED: &[(&str, &[&str])] = &[
    ("merging", &["g merge --no-ff --no-commit side~2"]),
    ("merging", &["g merge other", "fix"]),
    ("merging", &["n=edited", "g merge --autostash other", "fix"]),
    ("cherry-picking", &["g cherry-pick other", "fix"]),
    ("cherry-picking", &["g cherry-pick side~2 side~1 side", "fix"]),
    // Only the rest of a sequence is left.
    ("cherry-picking", &["g cherry-pick side~2 side~1 side", "fix", "commit -qm by-hand"]),
    ("reverting", &["g revert -n HEAD~1"]),
    ("reverting", &["b=later", "add b", "commit -qm w4", "g revert HEAD~1", "fix"]),
    ("rebasing", &["g rebase other", "fix"]),
    ("rebasing", &["g rebase --apply other", "fix"]),
    ("am session", &["format-patch -q -1 -o .git/patches other", "g am .git/patches/0001-o2.patch"]),
    // Of these, only a message is left.
    ("", &["g merge -q --squash side~2"]),
    ("", &["g cherry-pick -n side~2"]),
    ("", &["g bisect start HEAD base", "g checkout -q work"]),
];

/// [`progress_env`] with a branch `same` at the commit of `work`, and `near`, which only differs from it in `z`.
fn branches_env() -> Env {
    let env = progress_env();
    env.steps(&["branch same", "switch -qc near", "z=z", "add z", "commit -qm near", "switch -q work"]);
    env
}

/// Run `check` for all of `cases`, four at the same time. It returns what is wrong.
fn in_parallel<T: Sync>(cases: &[T], check: impl Fn(&T) -> Vec<String> + Sync) {
    let wrong = std::sync::Mutex::new(Vec::new());
    let check = |case: &T| {
        let found = check(case);
        wrong.lock().unwrap().extend(found);
    };
    std::thread::scope(|s| {
        for part in cases.chunks(cases.len().div_ceil(4)) {
            s.spawn(move || part.iter().for_each(check));
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(wrong.is_empty(), "{} in {} cases:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
}

/// The lines that differ, if any do. That includes a line that is there more often on one side.
fn different(what: String, veyra: &str, git: &str) -> Option<String> {
    let only = |a: &str, b: &str| {
        let mut others: Vec<&str> = b.lines().collect();
        let mut found = String::new();
        for line in a.lines() {
            match others.iter().position(|other| *other == line) {
                Some(i) => drop(others.swap_remove(i)),
                None => found.push_str(&format!("\n    {line}")),
            }
        }
        found
    };
    (veyra != git).then(|| format!("{what}\n  veyra:{}\n  git:{}", only(veyra, git), only(git, veyra)))
}

/// `stash` puts away what a merge or the like has done, so it ends it, as Git does. Otherwise the next commit would
/// count the other branch as merged, without its changes.
#[test]
fn stash_ends_what_is_in_progress_as_in_git() {
    require_git!();
    let template = branches_env();
    let mut cases: Vec<(&[&str], &str)> = UNFINISHED.iter().map(|(_, steps)| (*steps, "stash")).collect();
    for (_, steps) in &UNFINISHED[..4] {
        cases.extend([(*steps, "stash push -u -m mine"), (*steps, "stash push --keep-index")]);
    }
    in_parallel(&cases, |(steps, command)| {
        let start = template.copy();
        start.go(steps);
        start.steps(&["k=edited"]);
        let after = ["v", "g"].map(|tool| {
            let env = start.copy();
            let out = env.run(&format!("{tool} {command}"));
            assert!(out.status.success(), "{tool}, {steps:?}, {command}: {out:?}");
            let stashed = env.outcome();
            env.go(&["k=next", &format!("{tool} commit -qam next")]);
            let committed = env.outcome();
            env.go(&["reset -q --hard", &format!("{tool} stash pop")]);
            [stashed, committed, env.outcome()]
        });
        let what = ["", ", and then a commit", ", and then `stash pop`"];
        (0..3)
            .filter_map(|i| different(format!("{steps:?}, {command}{}", what[i]), &after[0][i], &after[1][i]))
            .collect()
    });
}

/// A merge that was stashed isn't recorded, so its changes still arrive later. After `undo`, it goes on.
#[test]
fn a_stashed_merge_can_be_done_again() {
    require_git!();
    let env = progress_env();
    let parents = |env: &Env| env.git(&["log", "-1", "--format=%P"]).split_whitespace().count();
    env.go(&["g merge --no-ff --no-commit side~2"]);
    let merging = env.everything(true);
    let said = String::from_utf8_lossy(&env.run("v stash").stderr).into_owned();
    let undone = env.copy();
    env.go(&["k=next", "v commit -qam next"]);
    assert_eq!((parents(&env), env.read("s")), (1, None));
    env.ok(&["merge", "side~2"]);
    assert_eq!((parents(&env), env.read("s").as_deref()), (2, Some("side\n")));
    assert!(said.contains("the merge is over") && said.contains("veyra undo"), "{said}");

    undone.ok(&["undo"]);
    assert_eq!(undone.everything(true), merging);
    undone.ok(&["commit", "-m", "merged"]);
    assert_eq!((parents(&undone), undone.read("s").as_deref()), (2, Some("side\n")));
    assert_eq!(git_status(&undone), "?? u\n");

    // If there is nothing to put away, the merge goes on.
    let env = progress_env();
    env.go(&["g merge -s ours --no-ff --no-commit side"]);
    let merging = env.everything(true);
    assert!(env.ok(&["stash"]).contains("No local changes"));
    assert_eq!(env.everything(true), merging);
}

/// `switch` refuses while something is in progress, and `checkout` ends a merge, cherry-pick or revert, both as in Git.
/// Otherwise the next commit on the other branch would conclude it there.
#[test]
fn switch_and_checkout_take_nothing_along() {
    require_git!();
    let template = branches_env();
    let mut cases: Vec<(&(&str, &[&str]), &str)> = Vec::new();
    cases.extend(UNFINISHED.iter().flat_map(|state| [(state, "switch near"), (state, "checkout near")]));
    for state in [&UNFINISHED[0], &UNFINISHED[3], &UNFINISHED[8]] {
        let switch = ["switch same", "switch --detach near", "switch --detach HEAD", "switch -c new near"];
        let checkout = ["checkout same", "checkout near~0", "checkout -b new near"];
        cases.extend(switch.iter().chain(&checkout).map(|command| (state, *command)));
    }
    // It would overwrite a file, so nothing ends.
    cases.push((&UNFINISHED[1], "checkout other"));
    in_parallel(&cases, |((name, steps), command)| {
        let start = template.copy();
        start.go(steps);
        start.steps(&["k=edited"]);
        let mut wrong = Vec::new();
        let after = ["v", "g"].map(|tool| {
            let env = start.copy();
            let before = env.everything(true);
            let out = env.run(&format!("{tool} {command}"));
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            if !out.status.success() && env.everything(true) != before {
                wrong.push(format!("{steps:?}, {tool} {command}: refused, but something changed: {said}"));
            }
            let refuses = !name.is_empty() && command.starts_with("switch");
            if refuses && (out.status.success() || (tool == "v" && !said.contains(name))) {
                wrong.push(format!("{steps:?}, {tool} {command}: {said}"));
            }
            let moved = format!("{}\n{}", out.status.success(), env.outcome());
            env.go(&[&format!("{tool} commit -qam next")]);
            [moved, env.outcome()]
        });
        let what = ["", ", and then a commit"];
        let differs = |i: usize| different(format!("{steps:?}, {command}{}", what[i]), &after[0][i], &after[1][i]);
        wrong.extend((0..2).filter_map(differs));
        wrong
    });
}

/// A refusal says how to go on, and leaves no branch behind. A new branch where HEAD is goes on with the merge.
#[test]
fn a_refused_switch_changes_nothing() {
    require_git!();
    let template = branches_env();
    template.steps(&["config remote.origin.url .", "update-ref refs/remotes/origin/far near"]);
    template.steps(&["config remote.origin.fetch +refs/heads/*:refs/remotes/origin/*"]);
    for (name, steps) in UNFINISHED.iter().filter(|(name, _)| !name.is_empty()) {
        let env = template.copy();
        env.go(steps);
        let state = || env.everything(true) + &std::fs::read_to_string(env.repo.join(".git/config")).unwrap();
        let (before, operations) = (state(), env.operations().len());
        for command in ["v switch far", "v switch near", "v switch -c new near", "v switch --detach HEAD"] {
            let out = env.run(command);
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!out.status.success() && out.stdout.is_empty(), "{steps:?}, {command}: {out:?}");
            let way_out: &[&str] = match *name {
                "merging" => &["`veyra commit`", "`veyra merge --abort`"],
                "cherry-picking" => &["`veyra cherry-pick --continue`", "`veyra cherry-pick --abort`"],
                "reverting" => &["`veyra revert --continue`", "`veyra revert --abort`"],
                // (Veyra can't go on with one that applies patches.)
                "rebasing" => &["rebase --continue`", "rebase --abort`"],
                _ => &["`git am --continue`", "`git am --abort`"],
            };
            let all_there = said.contains(name) && way_out.iter().all(|part| said.contains(part));
            assert!(all_there, "{steps:?}, {command}: {said}");
            assert_eq!(state(), before, "{steps:?}, {command}");
        }
        assert_eq!(env.operations().len(), operations, "{steps:?}");
        // This changes nothing anyway.
        if env.git(&["branch", "--show-current"]) == "work\n" {
            env.ok(&["switch", "work"]);
            assert_eq!(state(), before, "{steps:?}");
        }
    }

    for (name, steps) in [&UNFINISHED[0], &UNFINISHED[1], &UNFINISHED[4], &UNFINISHED[7]] {
        for command in ["switch -c new", "checkout -b new"] {
            let env = template.copy();
            env.go(steps);
            let commit = |env: &Env| {
                env.ok(&["commit", "-m", "done"]);
                env.git(&["log", "-1", "--format=%ae %T %P"])
            };
            let here = commit(&env.copy());
            let notes = env.in_progress();
            env.ok(&command.split(' ').collect::<Vec<_>>());
            assert_eq!(env.in_progress(), notes, "{steps:?}, {command}");
            assert_eq!(commit(&env), here, "{steps:?}, {command}");
            assert_eq!(env.git(&["branch", "--show-current"]), "new\n");
            assert_eq!(here.split_whitespace().count(), if *name == "merging" { 4 } else { 3 }, "{here}");
        }
    }
}

/// `checkout` says what it ended.
#[test]
fn checkout_says_what_it_ended() {
    require_git!();
    let template = branches_env();
    let cases = [
        (0, "v checkout near", "the merge is over"),
        (3, "v checkout near", "the cherry-pick is over"),
        (6, "v checkout near", "the revert is over"),
        // The rebase goes on.
        (8, "v checkout other", ""),
    ];
    for (state, command, expected) in cases {
        let (_, steps) = UNFINISHED[state];
        let env = template.copy();
        env.go(steps);
        let before = env.everything(true);
        let out = env.run(command);
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{steps:?}: {said}");
        match expected {
            "" => assert_eq!(said, "", "{steps:?}"),
            _ => assert!(said.contains(expected) && said.contains("veyra undo"), "{steps:?}: {said}"),
        }
        env.ok(&["undo"]);
        assert_eq!(env.everything(true), before, "{steps:?}");
    }
}

/// `reset --soft` ends a cherry-pick or revert, as in Git. Otherwise the commit that follows, in which there is more
/// now, would get the message and author of the one that was picked. During a merge, it refuses to leave the commit.
#[test]
fn a_soft_reset_takes_nothing_along() {
    require_git!();
    let template = branches_env();
    let other_author = "-c user.name=Other commit -q --amend --no-edit --reset-author";
    template.steps(&["switch -q other", other_author, "switch -q work"]);
    let mut cases: Vec<(&[&str], &str)> = UNFINISHED.iter().map(|(_, steps)| (*steps, "reset --soft HEAD~1")).collect();
    // (During a merge, Git refuses this, too.)
    cases.extend(UNFINISHED[3..].iter().map(|(_, steps)| (*steps, "reset --soft HEAD")));
    in_parallel(&cases, |(steps, command)| {
        let start = template.copy();
        start.go(steps);
        let mut wrong = Vec::new();
        let after = ["v", "g"].map(|tool| {
            let env = start.copy();
            let before = env.everything(true);
            let out = env.run(&format!("{tool} {command}"));
            if !out.status.success() && env.everything(true) != before {
                wrong.push(format!("{steps:?}, {tool} {command}: refused, but something changed"));
            }
            let reset = format!("{}\n{}", out.status.success(), env.outcome());
            env.go(&[&format!("{tool} commit -qm next")]);
            [reset, env.outcome()]
        });
        let what = ["", ", and then a commit"];
        let differs = |i: usize| different(format!("{steps:?}, {command}{}", what[i]), &after[0][i], &after[1][i]);
        wrong.extend((0..2).filter_map(differs));
        wrong
    });

    let env = template.copy();
    env.go(UNFINISHED[0].1);
    let before = env.everything(true);
    let said = String::from_utf8_lossy(&env.run("v reset --soft HEAD~1").stderr).into_owned();
    assert!(said.contains("merging") && said.contains("`veyra merge --abort`"), "{said}");
    env.ok(&["reset", "--soft"]);
    assert_eq!(env.everything(true), before);
    let env = template.copy();
    env.go(UNFINISHED[3].1);
    let said = String::from_utf8_lossy(&env.run("v reset --soft HEAD~1").stderr).into_owned();
    assert!(said.contains("the cherry-pick is over") && said.contains("veyra undo"), "{said}");
}

/// A merge can't begin during a cherry-pick or revert. (Both could not be concluded: if the merge stopped, too, the
/// next commit was only the cherry-pick, and the one after it became a merge.)
#[test]
fn no_merge_begins_during_a_cherry_pick() {
    require_git!();
    let template = branches_env();
    let remote = template.home.join("remote.git").to_string_lossy().replace('\\', "/");
    template.steps(&[&format!("init -q --bare {remote}"), &format!("remote add origin {remote}")]);
    template.steps(&["push -q origin work near", "branch -q -u origin/near"]);
    for state in [3, 4, 6, 7] {
        let (name, steps) = UNFINISHED[state];
        let env = template.copy();
        env.go(steps);
        let before = env.everything(true);
        for command in ["merge near", "merge --no-ff side~2", "merge -s ours near", "merge side~2 near", "pull"] {
            let out = env.run(&format!("v {command}"));
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!out.status.success() && said.contains(name), "{steps:?}, {command}: {said}");
            assert_eq!(env.everything(true), before, "{steps:?}, {command}");
            // (During a revert, Git only refuses if it would overwrite something.)
            let git = name == "cherry-picking" && env.run(&format!("g {command}")).status.success();
            assert!(!git, "{steps:?}, {command}");
        }
        // It is over when its changes are put away.
        env.ok(&["stash"]);
        env.ok(&["merge", "near"]);
    }
}

/// What Git had begun and Veyra commits has the parents that it has in Git: all of them, also if the merge began during
/// a revert.
#[test]
fn a_commit_concludes_every_merge_as_in_git() {
    require_git!();
    let template = branches_env();
    template.steps(&["switch -qc third base", "t=t", "add t", "commit -qm t", "switch -q work"]);
    // Nothing is staged, but the revert isn't over.
    let reverting = ["b=later", "add b", "commit -qm w4", "g revert HEAD~1", "checkout -q HEAD -- b"];
    let cases: Vec<(&[&str], &[&str])> = vec![
        (&[], &["g merge --no-commit side~2 third"]),
        (&[], &["g merge --no-ff --no-commit side~2 near"]),
        (&reverting, &["g merge --no-ff --no-commit side~2"]),
        (&reverting, &["g merge other", "fix"]),
    ];
    let mut both: Vec<(&[&str], &[&str], &str)> = Vec::new();
    for (before, merge) in &cases {
        both.extend(["commit -qm done", "merge --continue"].map(|conclude| (*before, *merge, conclude)));
    }
    in_parallel(&both, |(before, merge, conclude)| {
        let start = template.copy();
        start.go(before);
        start.go(merge);
        assert!(start.in_progress().contains(&"MERGE_HEAD"), "{merge:?}");
        let [veyra, git] = ["v", "g"].map(|tool| {
            let env = start.copy();
            let out = env.run(&format!("{tool} {conclude}"));
            assert!(out.status.success(), "{tool}, {merge:?}, {conclude}: {out:?}");
            env.outcome()
        });
        different(format!("{before:?}, {merge:?}, {conclude}"), &veyra, &git).into_iter().collect()
    });
}

/// `rebase --continue` commits what is staged for the commit that stopped. It refuses if something else would be in it,
/// or be left out, as in Git.
#[test]
fn rebase_continue_refuses_what_is_not_part_of_it() {
    require_git!();
    let template = branches_env();
    type Steps<'a> = &'a [&'a str];
    let cases: &[(Steps, Steps, &str, Steps)] = &[
        // What stopped, what is wrong, what Veyra says, and what helps.
        (&["g rebase other", "fix"], &["k=dirty"], "\n    k\n", &["add k"]),
        (&["v rebase other", "fix"], &["k=dirty"], "\n    k\n", &["checkout -q -- k"]),
        (&["v rebase other", "fix"], &["!k"], "\n    k\n", &["add k"]),
        (&["v rebase other", "fix"], &["add -N u"], "\n    u\n", &["add u"]),
        (&["g rebase -i base"], &["k=dirty"], "\n    k\n", &["add k"]),
        (&["v rebase -i base"], &["k=dirty"], "\n    k\n", &["add k"]),
        // Here, it stopped between two commits.
        (&["g rebase -x false base"], &["k=dirty"], "\n    k\n", &["checkout -q -- k"]),
        (&["g rebase -x false base"], &["k=staged", "add k"], "staged changes", &["commit -qm k"]),
        (&["g rebase -x false base"], &["g cherry-pick side~1"], "unresolved conflicts", &["g cherry-pick --abort"]),
        (&["v rebase -i base"], &["g merge other"], "unresolved conflicts", &["g merge --abort"]),
        (&["v rebase -i base"], &["g merge other", "fix"], "while merging", &["commit -qm merged"]),
        (&["g rebase -i base"], &["g merge --no-ff --no-commit side~2"], "while merging", &["commit -qm merged"]),
        (&["v rebase -i base"], &["g cherry-pick side~1", "fix"], "while cherry-picking", &["commit -qm picked"]),
    ];
    in_parallel(cases, |(stop, extra, expected, help)| {
        let start = template.copy();
        start.go(stop);
        start.go(extra);
        let what = format!("{stop:?}, {extra:?}");
        let mut wrong = Vec::new();
        let after = ["v", "g"].map(|tool| {
            let env = start.copy();
            let before = env.everything(true);
            let out = env.run(&format!("{tool} rebase --continue"));
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            if out.status.success() || env.everything(true) != before || (tool == "v" && !said.contains(expected)) {
                wrong.push(format!("{what}, {tool}: {said}"));
            }
            env.go(help);
            env.go(&[&format!("{tool} rebase --continue"), "fix", &format!("{tool} rebase --continue")]);
            let log = env.git(&["log", "--format=%s|%an|%T", "-8"]);
            format!("{log}{}{:?}", env.git(&["branch", "--show-current"]), env.in_progress())
        });
        wrong.extend(different(what, &after[0], &after[1]));
        wrong
    });

    // What is staged changes the commit to edit, also with `revert -n`.
    for extra in [&["k=staged", "add k"][..], &["g revert -n HEAD"]] {
        let start = template.copy();
        start.go(&["g rebase -i base"]);
        start.go(extra);
        let log = |tool: &str| {
            let env = start.copy();
            env.go(&[&format!("{tool} rebase --continue")]);
            format!("{}{:?}", env.git(&["log", "--format=%s|%T"]), env.in_progress())
        };
        assert_eq!(log("v"), log("g"), "{extra:?}");
    }

    // A merge that `git rebase -r` makes again is concluded as a merge, not as the commit of a rebase.
    let start = template.copy();
    start.go(&["switch -qc merged", "g merge other", "fix", "commit -qm merged", "g rebase -r near", "fix"]);
    let log = |steps: &[&str]| {
        let env = start.copy();
        env.go(steps);
        format!("{}{:?}", env.git(&["log", "--graph", "--format=%s|%T"]), env.in_progress())
    };
    let concluded = log(&["v rebase --continue", "v commit -qm merged", "v rebase --continue"]);
    assert_eq!(concluded, log(&["g rebase --continue"]));

    // A submodule may be at another commit, because a rebase doesn't update it.
    let env = template.copy();
    env.steps(&["switch -q other", "init -q sub", "-C sub commit -q --allow-empty -m one", "add sub"]);
    env.steps(&["commit -qm sub", "-C sub commit -q --allow-empty -m two", "switch -q work"]);
    env.go(&["g rebase other", "a=resolved", "add a", "v rebase --continue", "b=resolved", "add b"]);
    env.go(&["v rebase --continue"]);
    assert_eq!(env.git(&["log", "--format=%s", "-4"]), "w3\nw2\nw1\nsub\n");
    assert_eq!(git_status(&env), " M sub\n?? u\n");

    // The hint works: the rest is put aside, and comes back.
    let env = template.copy();
    env.go(&["v rebase other", "fix", "k=dirty"]);
    env.ok(&["stash", "push", "--keep-index"]);
    env.go(&["v rebase --continue", "fix", "v rebase --continue", "v stash pop"]);
    assert_eq!((env.git(&["branch", "--show-current"]), env.read("k").as_deref()), ("work\n".into(), Some("dirty\n")));
    assert_eq!(env.git(&["log", "--format=%s", "-3"]), "w3\nw2\nw1\n");
}

/// `rebase --skip` leaves out what is staged, also where the rebase stopped to edit a commit or because a command
/// failed, and nothing that was begun there goes on after `--skip` or `--abort`.
#[test]
fn rebase_skip_and_abort_end_what_began_meanwhile() {
    require_git!();
    let template = branches_env();
    let extras: &[&[&str]] = &[
        &["k=staged", "add k"],
        &["g merge other"],
        &["g merge --no-ff --no-commit side~2"],
        &["k=edited", "g merge --no-ff --no-commit --autostash side~2"],
        &["g cherry-pick side~1"],
    ];
    let mut cases = Vec::new();
    for stop in ["g rebase -i base", "g rebase -x false base"] {
        for extra in extras {
            cases.extend(["rebase --skip", "rebase --abort"].map(|command| (stop, *extra, command)));
        }
    }
    in_parallel(&cases, |(stop, extra, command)| {
        let start = template.copy();
        start.go(&[stop]);
        start.go(extra);
        let after = ["v", "g"].map(|tool| {
            let env = start.copy();
            env.go(&[&format!("{tool} {command}"), "k=next", "add k", &format!("{tool} commit -qm next")]);
            let state = [&["log", "--format=%s|%T", "-8"][..], &["log", "-1", "--format=%P"], &["ls-files", "-s"]];
            let parents = env.git(state[1]).split_whitespace().count();
            let list = env.git(&["stash", "list", "--format=%gs"]);
            format!("{}{parents}\n{}{list}{:?}", env.git(state[0]), env.git(state[2]), env.in_progress())
        });
        different(format!("{stop}, {extra:?}, {command}"), &after[0], &after[1]).into_iter().collect()
    });
}

/// `cherry-pick --skip` and `revert --skip` discard all changes, so they need something to skip.
#[test]
fn skip_needs_a_commit_that_stopped() {
    require_git!();
    let template = branches_env();
    for (state, command) in [
        (None, "cherry-pick --skip"),
        (None, "revert --skip"),
        (Some(0), "cherry-pick --skip"),
        (Some(1), "revert --skip"),
        (Some(3), "revert --skip"),
        // It is committed by hand already.
        (Some(5), "cherry-pick --skip"),
        (Some(7), "cherry-pick --skip"),
        (Some(8), "cherry-pick --skip"),
        (Some(11), "cherry-pick --skip"),
    ] {
        let env = template.copy();
        env.go(state.map_or(&[], |state: usize| UNFINISHED[state].1));
        env.steps(&["k=edited"]);
        let before = env.everything(true);
        for tool in ["g", "v"] {
            let out = env.run(&format!("{tool} {command}"));
            assert!(!out.status.success(), "{state:?}, {tool} {command}");
            assert_eq!(env.everything(true), before, "{state:?}, {tool} {command}");
        }
    }
}

/// A bisection checks out other commits, which ends a merge, as in Git.
#[test]
fn a_bisection_takes_no_merge_along() {
    require_git!();
    let template = branches_env();
    let bisecting = "g bisect start near base";
    for (steps, command) in [
        (&["g merge --no-ff --no-commit side~2"][..], "bisect start near base"),
        (&["g cherry-pick side~1", "fix"], "bisect start near base"),
        (&[bisecting, "g merge --no-ff --no-commit side~2"], "bisect good"),
        (&[bisecting, "g merge --no-ff --no-commit side~2"], "bisect reset"),
    ] {
        let start = template.copy();
        start.go(steps);
        let after = ["v", "g"].map(|tool| {
            let env = start.copy();
            let out = env.run(&format!("{tool} {command}"));
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{steps:?}, {tool} {command}: {said}");
            assert!(tool == "g" || (said.contains("is over") && said.contains("veyra undo")), "{command}: {said}");
            // (Which commit is tested first may differ, and the notes about the bisection.)
            let notes: Vec<_> = env.in_progress().into_iter().filter(|note| !note.starts_with("BISECT")).collect();
            env.go(&[&format!("{tool} commit -qm next")]);
            let parents = env.git(&["log", "-1", "--format=%P"]).split_whitespace().count();
            (notes, parents, env.git(&["show", "--format=", "--name-status"]))
        });
        assert_eq!(after[0], after[1], "{steps:?}, {command}");
        assert_eq!((after[0].0.len(), after[0].1), (0, 1), "{steps:?}, {command}");
    }
    // With conflicts, it doesn't begin to leave.
    let env = template.copy();
    env.go(&[bisecting, "g merge other"]);
    let before = env.everything(true);
    env.veyra(&["bisect", "reset"]).assert().failure();
    assert_eq!(env.everything(true), before);
}

/// What is in progress belongs to a worktree. In another one, nothing ends, and nothing is refused because of it.
#[test]
fn a_merge_belongs_to_its_worktree() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    env.steps(&["switch -qc side", "s=s", "add s", "commit -qm side", "switch -q main"]);
    env.steps(&["merge -q --no-ff --no-commit w"]);
    linked.git(&["merge", "-q", "--no-ff", "--no-commit", "side"]);
    let merging = |git_dir: PathBuf| git_dir.join("MERGE_HEAD").exists();
    let here = || merging(PathBuf::from(linked.git(&["rev-parse", "--absolute-git-dir"]).trim()));
    let there = || merging(env.repo.join(".git"));
    assert!(here() && there());
    let before = linked.everything();

    let out = linked.veyra(&["switch", "--detach", "HEAD"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("while merging"), "{out:?}");
    assert_eq!(linked.everything(), before);
    assert!(linked.veyra(&["stash"]).status.success());
    assert!(!here() && there());
    assert!(linked.veyra(&["switch", "--detach", "HEAD"]).status.success());
    assert!(linked.veyra(&["undo"]).status.success() && linked.veyra(&["undo"]).status.success());
    assert!(here() && there());
    env.ok(&["commit", "-m", "merged"]);
    assert!(here() && !there());
    assert!(linked.veyra(&["commit", "-m", "merged"]).status.success());
    for parents in [env.git(&["log", "-1", "--format=%P"]), linked.git(&["log", "-1", "--format=%P"])] {
        assert_eq!(parents.split_whitespace().count(), 2);
    }
}

/// A repository with a linked worktree `wt` on branch `w`, which has a commit and ignored files of its own.
struct Linked {
    env: Env,
    dir: PathBuf,
}

impl Linked {
    fn new() -> Linked {
        let env = Env::new();
        env.steps(&["config gc.auto 0", "config maintenance.auto false"]);
        env.steps(&[".gitignore=*.log\ncache/\ndeps/", "a=base", "add .", "commit -qm base"]);
        let dir = env.home.join("wt");
        env.ok(&["worktree", "add", dir.to_str().unwrap(), "-b", "w"]);
        let linked = Linked { env, dir };
        linked.write("b", "b\n");
        linked.git(&["add", "b"]);
        linked.git(&["commit", "-qm", "w1"]);
        linked.write("debug.log", "one\r\ntwo\n");
        linked.write("cache/deep/x", "cached\n");
        linked
    }

    fn write(&self, file: &str, content: &str) {
        let file = self.dir.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.env, &self.dir, args)
    }

    fn veyra(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::cargo_bin("veyra").unwrap();
        self.env.apply(&mut cmd);
        cmd.current_dir(&self.dir).args(args).output().unwrap()
    }

    /// The command `worktree remove`, with what it said.
    fn remove(&self, args: &[&str]) -> String {
        let out = self.env.veyra(&["worktree", "remove", self.dir.to_str().unwrap()]).args(args).output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        assert!(out.status.success(), "{said}");
        assert!(!self.dir.exists(), "{said}");
        said
    }

    /// Everything in the worktree and about it.
    fn everything(&self) -> String {
        let mut files = Vec::new();
        fn read(dir: &std::path::Path, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    read(&path, files);
                } else if path.file_name().unwrap() != ".git" {
                    let content = std::fs::read(&path).unwrap();
                    files.push(format!("{}: {:?}", path.display(), String::from_utf8_lossy(&content)));
                }
            }
        }
        read(&self.dir, &mut files);
        files.sort();
        let mut out = files.join("\n");
        for args in [
            &["status", "--porcelain=v2", "--branch"][..],
            &["status"],
            &["ls-files", "-s"],
            &["reflog", "--format=%H %gs"],
            &["worktree", "list", "--porcelain"],
        ] {
            out.push_str(&format!("\n{}", self.git(args)));
        }
        out + &self.env.git(&["for-each-ref", "--exclude=refs/veyra"])
    }
}

/// `undo` after `worktree remove` brings the worktree back, and not an older state of something else.
#[test]
fn undo_of_worktree_remove_brings_the_worktree_back() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    assert!(linked.veyra(&["commit", "--allow-empty", "-m", "w2"]).status.success());
    let before = linked.everything();
    let said = linked.remove(&[]);
    assert!(!said.contains("without these"), "{said}");
    assert_eq!(env.git(&["rev-parse", "--verify", "w"]), env.git(&["rev-parse", "refs/heads/w"]));
    // Nothing that is needed goes away.
    env.git(&["gc", "-q", "--prune=now"]);

    for _ in 0..2 {
        let said = env.ok(&["undo"]);
        assert!(said.contains("remove worktree") && said.contains("worktree"), "{said}");
        assert_eq!(linked.everything(), before);
        env.git(&["fsck", "--strict", "--no-dangling"]);
        env.ok(&["redo"]);
        assert!(!linked.dir.exists());
        assert!(!env.git(&["worktree", "list"]).contains("wt"));
        assert!(!env.repo.join(".git/worktrees/wt").exists());
        assert!(env.git(&["branch", "--list", "w"]).contains('w'), "the branch stays");
    }
    env.ok(&["undo"]);
    // It works like before, and knows what was done there.
    let out = linked.veyra(&["undo"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(linked.git(&["log", "-1", "--format=%s"]).contains("w1"));
}

/// With `--force`, `worktree remove` also deletes what isn't committed, and `undo` brings that back, too.
#[test]
fn undo_of_worktree_remove_restores_what_was_not_committed() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    env.steps(&["b=main", "a=main", "add .", "commit -qm m1"]);
    // A merge that stopped, with something resolved and more.
    linked.write("a", "w\n");
    linked.git(&["commit", "-qam", "w2"]);
    git_cmd(env, &["-C", linked.dir.to_str().unwrap(), "merge", "--no-ff", "main"]).output().unwrap();
    linked.write("a", "resolved\n");
    linked.git(&["add", "a"]);
    linked.write("staged", "staged\n");
    linked.git(&["add", "staged"]);
    linked.write("staged", "and edited\n");
    linked.write("dir/untracked", "untracked\n");
    let before = linked.everything();
    assert!(before.contains("You have unmerged paths"), "{before}");
    let refused = env.veyra(&["worktree", "remove", linked.dir.to_str().unwrap()]).assert().failure();
    assert!(String::from_utf8_lossy(&refused.get_output().stderr).contains("--force"));
    assert_eq!(linked.everything(), before);

    linked.remove(&["--force"]);
    env.git(&["gc", "-q", "--prune=now"]);
    env.ok(&["undo"]);
    assert_eq!(linked.everything(), before);
    linked.write("b", "resolved\n");
    linked.git(&["add", "b"]);
    linked.git(&["-c", "core.editor=true", "merge", "--continue"]);
    assert_eq!(linked.git(&["log", "-1", "--format=%s"]).trim(), "Merge branch 'main' into w");

    // Git can abort it, too, without looking at the files first.
    let linked = Linked::new();
    let env = &linked.env;
    env.steps(&["b=main", "k=main", "add .", "commit -qm m1"]);
    git_cmd(env, &["-C", linked.dir.to_str().unwrap(), "merge", "main"]).output().unwrap();
    linked.remove(&["--force"]);
    env.ok(&["undo"]);
    linked.git(&["merge", "--abort"]);
    assert_eq!(linked.git(&["status", "--porcelain"]), "");
}

/// Commits that only the HEAD of the removed worktree led to are kept.
#[test]
fn undo_of_worktree_remove_restores_a_detached_head() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    linked.git(&["checkout", "-q", "--detach"]);
    linked.write("b", "detached\n");
    linked.git(&["commit", "-qam", "nowhere else"]);
    let head = linked.git(&["rev-parse", "HEAD"]);
    linked.remove(&[]);
    env.git(&["reflog", "expire", "--expire=now", "--all"]);
    env.git(&["gc", "-q", "--prune=now"]);
    env.ok(&["undo"]);
    assert_eq!(linked.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(linked.git(&["status", "--porcelain"]), "");
    env.git(&["fsck", "--strict", "--no-dangling"]);
}

/// What can't be restored is named before it is deleted.
#[test]
fn worktree_remove_names_what_undo_cannot_restore() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    env.steps(&["config veyra.checkpointExclude secret.log", "config veyra.checkpointMaxFileSize 1000"]);
    linked.write("secret.log", "secret\n");
    for i in 0..12 {
        linked.write(&format!("deps/{i}/file"), &"x".repeat(1000));
    }
    linked.git(&["init", "-q", "cache/clone"]);
    let said = linked.remove(&[]);
    let warned = said.split("Removed worktree").next().unwrap();
    for lost in ["\n    secret.log", "\n    deps/", "\n    cache/clone/"] {
        assert!(warned.contains(lost), "{lost}: {said}");
    }
    assert!(!warned.contains("debug.log"), "{said}");
    // (Its content isn't in the repository. `hash-object` without -w only says what the object would be.)
    env.write("probe", "secret\n");
    let secret = env.git(&["hash-object", "probe"]);
    assert!(!git_quiet(env, &["cat-file", "-e", secret.trim()]).status.success());
    std::fs::remove_file(env.repo.join("probe")).unwrap();

    let out = env.veyra(&["undo"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success() && said.contains("secret.log") && said.contains("deps/"), "{said}");
    assert!(linked.dir.join("debug.log").exists() && linked.dir.join("cache/deep/x").exists());
    assert!(!linked.dir.join("secret.log").exists() && !linked.dir.join("deps").exists());
    assert_eq!(linked.git(&["status", "--porcelain"]), "");
}

/// If the worktree can't be restored as it was, nothing is changed.
#[test]
fn undo_of_worktree_remove_overwrites_nothing() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    linked.remove(&[]);
    let removal = env.newest_operation();
    let refused = |hint: &str| {
        for args in [&["undo", "--op", &removal][..], &["undo", "--force", "--op", &removal]] {
            let out = env.veyra(args).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!out.status.success() && said.contains(hint), "{said}");
            assert!(!env.repo.join(".git/worktrees/wt/HEAD").exists());
        }
    };
    // Something else is there now.
    linked.write("mine", "mine\n");
    refused("isn't empty");
    assert_eq!(std::fs::read_dir(&linked.dir).unwrap().count(), 1);
    std::fs::remove_dir_all(&linked.dir).unwrap();
    // The branch is checked out elsewhere.
    env.git(&["switch", "-q", "w"]);
    refused("checked out");
    env.git(&["switch", "-q", "main"]);
    // The branch is gone.
    let tip = env.git(&["rev-parse", "w"]);
    env.git(&["branch", "-D", "w"]);
    let id = env.git(&["rev-parse", "main"]);
    assert_ne!(id, tip);
    refused("w (now deleted)");
    assert!(!linked.dir.exists());
    // It can come back after the branch.
    env.git(&["branch", "w", tip.trim()]);
    env.ok(&["undo", "--op", &removal]);
    assert_eq!(linked.git(&["status", "--porcelain"]), "");
}

/// `undo` of `worktree add` removes the worktree with its branch, unless something happened there.
#[test]
fn undo_of_worktree_add_removes_it_again() {
    require_git!();
    let env = Env::new();
    env.steps(&[".gitignore=*.log", "a=base", "add .", "commit -qm base"]);
    let dir = env.home.join("wt");
    env.ok(&["worktree", "add", dir.to_str().unwrap(), "-b", "w"]);
    let status = || git_in(&env, &dir, &["status", "--branch", "--porcelain=v2"]);
    let added = status();
    let addition = env.newest_operation();
    for _ in 0..2 {
        env.ok(&["undo"]);
        assert!(!dir.exists() && !env.repo.join(".git/worktrees/wt").exists());
        assert_eq!(env.git(&["branch", "--list", "w"]), "");
        env.ok(&["redo"]);
        assert_eq!(status(), added);
        assert_eq!(std::fs::read_to_string(dir.join("a")).unwrap(), "base\n");
    }
    // (Even an ignored file is something. What Git does there may be the newest operation, so say which one is meant.)
    let undo = ["undo", "--op", addition.as_str()];
    for file in ["new", "new.log", "a"] {
        let old = std::fs::read(dir.join(file)).ok();
        std::fs::write(dir.join(file), "mine\n").unwrap();
        let out = env.veyra(&undo).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && said.contains("worktree remove"), "{said}");
        assert_eq!(std::fs::read_to_string(dir.join(file)).unwrap(), "mine\n");
        assert!(env.git(&["branch", "--list", "w"]).contains('w'));
        match old {
            Some(old) => std::fs::write(dir.join(file), old).unwrap(),
            None => std::fs::remove_file(dir.join(file)).unwrap(),
        }
    }
    git_in(&env, &dir, &["commit", "-q", "--allow-empty", "-m", "w1"]);
    env.veyra(&undo).assert().failure();
    assert!(dir.join("a").exists());
    git_in(&env, &dir, &["reset", "-q", "--hard", "HEAD~1"]);
    // Removed in the meantime, only the branch is left to undo.
    env.git(&["worktree", "remove", dir.to_str().unwrap()]);
    env.ok(&undo);
    assert_eq!(env.git(&["branch", "--list", "w"]), "");
}

/// `worktree prune` forgets worktrees whose directories are gone, and `undo` remembers them again.
#[test]
fn undo_of_worktree_prune_restores_what_was_noted() {
    require_git!();
    let linked = Linked::new();
    let env = &linked.env;
    let away = env.home.join("away");
    let before = linked.everything();
    std::fs::rename(&linked.dir, &away).unwrap();
    let listed = env.git(&["worktree", "list", "--porcelain"]);
    env.ok(&["worktree", "prune"]);
    assert!(!env.repo.join(".git/worktrees/wt").exists());
    env.ok(&["undo"]);
    assert_eq!(env.git(&["worktree", "list", "--porcelain"]), listed);
    std::fs::rename(&away, &linked.dir).unwrap();
    assert_eq!(linked.everything(), before);
    let ops = env.operations();
    assert!(env.ok(&["worktree", "prune"]).contains("Nothing to prune"));
    assert_eq!(env.operations(), ops, "that is no operation");
}

/// The newest command may be one that `undo` can't take back. Then it says so when it goes further back.
#[test]
fn undo_says_what_it_passed_over() {
    require_git!();
    let env = Env::new();
    env.commit_file("a", "a\n", "one");
    env.steps(&["a=two", "add a"]);
    env.ok(&["commit", "-m", "two"]);
    env.ok(&["remote", "add", "far", "https://example.invalid/x.git"]);
    let out = env.veyra(&["undo"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success() && said.contains("add remote far"), "{said}");
    env.ok(&["redo"]);
    env.steps(&["a=three", "add a"]);
    env.ok(&["commit", "-m", "three"]);
    env.ok(&["config", "x.y", "z"]);
    env.git(&["branch", "newest"]);
    for passes_over in [false, true] {
        let out = env.veyra(&["undo"]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!said.contains("add remote far"), "only what is newer matters: {said}");
        assert_eq!(said.contains("config x.y"), passes_over, "{said}");
    }
}

/// Records from before Veyra 1.3.37 say less about what is in progress. They are still undone and redone, as before.
#[test]
fn older_records_of_what_stopped_can_be_undone() {
    require_git!();
    let template = progress_env();
    for (command, head) in [("v merge --no-ff other", "MERGE_HEAD"), ("v cherry-pick other", "CHERRY_PICK_HEAD")] {
        let env = template.copy();
        let start = env.stopped_state();
        env.go(&[command]);
        env.take_from_records("in_progress");
        let stopped = env.stopped_state();
        env.ok(&["undo"]);
        assert_eq!(env.stopped_state(), start, "{command}");
        assert!(!env.repo.join(".git").join(head).exists(), "{command}");
        env.ok(&["redo"]);
        assert_eq!(env.stopped_state(), stopped, "{command}");
        assert!(env.repo.join(".git").join(head).exists(), "{command}");
        assert_eq!(env.operations().iter().filter(|kind| *kind == "external").count(), 0, "{command}");
    }
}

/// Files that nobody asked Veyra to touch: ignored, or not tracked. They must survive whatever is undone.
const BYSTANDERS: [&str; 5] = ["nm/x/f", "nm/top", "ignored", "d/e/v.vec", "untracked"];

const IGNORE_RULES: &str = "ignored\nnm/\n*.vec\n";

/// The bystanders are ignored (except the last one) by rules in the place `source`, and there is a journal.
fn bystanders_env(source: &str) -> Env {
    let env = Env::new();
    env.steps(&["config gc.auto 0", "config maintenance.auto false", "t=t", "add t", "commit -qm base"]);
    env.set_ignore_rules(source, IGNORE_RULES);
    if source == ".gitignore" {
        env.steps(&["add .gitignore", "commit -qm rules"]);
    }
    env.write_bystanders();
    env.steps(&["t=two"]);
    env.ok(&["commit", "-am", "two"]);
    env
}

impl Env {
    /// Rewrite the journal, as an earlier version would have written it.
    fn edit_records(&self, edit: impl FnOnce(&mut Vec<serde_json::Value>)) {
        let journal = self.repo.join(".git/veyra/oplog.jsonl");
        let text = std::fs::read_to_string(&journal).unwrap();
        let mut ops = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        edit(&mut ops);
        std::fs::write(&journal, ops.iter().map(|op| format!("{op}\n")).collect::<String>()).unwrap();
    }

    /// Remove a field that earlier versions didn't have.
    fn take_from_records(&self, field: &str) {
        self.edit_records(|ops| {
            let views = ops.iter_mut().flat_map(|op| {
                let op = op.as_object_mut().unwrap();
                op.iter_mut().filter(|(name, _)| ["before", "after"].contains(&name.as_str())).map(|(_, view)| view)
            });
            let taken = views.filter_map(|view| view.as_object_mut().unwrap().remove(field)).count();
            assert!(taken > 0, "{field} is what is new");
        });
    }

    /// Make the last record what a version before 1.3.35 would have written: its snapshot from before the command lacks
    /// ignored files, although the command put them into the index. (It is from `seconds` later.)
    fn age_last_record(&self, seconds: i64) {
        self.take_from_records("ignored");
        self.edit_records(|ops| {
            let (last, earlier) = ops.split_last_mut().unwrap();
            let snapshot = earlier.iter().rev().find_map(|op| op["after"]["worktree"].as_str()).expect("a snapshot");
            assert_ne!(last["before"]["worktree"], snapshot, "the newer snapshot has them");
            last["before"]["worktree"] = snapshot.into();
            last["time"] = (last["time"].as_i64().unwrap() + seconds).into();
        });
    }

    fn write_bystanders(&self) {
        BYSTANDERS.iter().for_each(|file| self.write(file, &format!("{file}\n")));
    }

    fn set_ignore_rules(&self, source: &str, rules: &str) {
        let file = match source {
            ".gitignore" => self.repo.join(".gitignore"),
            "info/exclude" => self.repo.join(".git/info/exclude"),
            _ => {
                // (Another file each time, so that the configuration changes.)
                let file = self.home.join(format!("rules-{}", rules.len()));
                self.git(&["config", "core.excludesFile", &file.to_str().unwrap().replace('\\', "/")]);
                file
            }
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, rules).unwrap();
    }

    fn assert_bystanders(&self, when: &str) {
        for file in BYSTANDERS {
            let content =
                std::fs::read_to_string(self.repo.join(file)).unwrap_or_else(|err| panic!("{when}: {file} {err}"));
            assert_eq!(content, format!("{file}\n"), "{when}");
        }
    }

    /// Undo everything, redo everything, and undo it all again.
    fn undo_and_redo_all(&self, when: &str) {
        for round in ["undo", "redo", "undo"] {
            for n in 1.. {
                let done = self.veyra(&[round]).output().unwrap();
                // (Between a `stash` and its `pop`, they were gone.)
                if !done.status.success() || !when.contains("v stash") {
                    self.assert_bystanders(&format!("{when}, {round} {n}"));
                }
                if !done.status.success() {
                    let said = String::from_utf8_lossy(&done.stderr).into_owned();
                    assert!(n > 1 && said.contains(&format!("nothing to {round}")), "{when}, {round} {n}: {said}");
                    break;
                }
            }
        }
    }
}

/// `undo`, `redo`, `op restore` and `checkpoint restore` don't delete a file because it isn't ignored any more, or because
/// it is staged now, wherever the rules are and whoever changed them.
#[test]
fn undo_never_deletes_what_was_there_before() {
    require_git!();
    // `~` changes the rules, `v` is for Veyra.
    let cases: [&[&str]; 9] = [
        &["~", "add .", "switch -qc work"],
        &["~", "add .", "switch -qc work", "commit -qm all", "v branch later"],
        &["~", "switch -qc work", "add .", "v commit -m all"],
        &["~", "v add .", "switch -qc work", "v commit -m all"],
        &["~", "v switch -c work", "add .", "commit -qm all", "switch -q main"],
        &["~", "add .", "switch -q --detach", "rm -rq --cached .", "add t"],
        &["add -f .", "switch -qc work", "rm -rq --cached nm", "switch -qc more", "~"],
        &["v checkpoint", "~", "v checkpoint", "add nm", "switch -qc work", "v checkpoint"],
        &["~", "add .", "v stash", "v stash pop", "switch -qc work"],
    ];
    std::thread::scope(|scope| {
        for source in [".gitignore", "info/exclude", "core.excludesFile"] {
            scope.spawn(move || {
                let template = bystanders_env(source);
                let first = template.newest_operation();
                for case in cases {
                    let env = template.copy();
                    for step in case {
                        match *step {
                            "~" => env.set_ignore_rules(source, "only\n"),
                            _ => env.go(&[step]),
                        }
                    }
                    let when = format!("{source} {case:?}");
                    // (A stash, or a commit without them, is meant to take away what is tracked.)
                    env.ok(&["op", "log"]);
                    let there = BYSTANDERS.iter().all(|file| env.repo.join(file).exists());
                    if !there {
                        assert!(case.contains(&"switch -q main"), "{when}");
                        continue;
                    }
                    let copy = env.copy();
                    env.undo_and_redo_all(&when);
                    for args in [["checkpoint", "restore", &first], ["op", "restore", &first]] {
                        let env = copy.copy();
                        env.ok(&args);
                        env.assert_bystanders(&format!("{when}, {args:?}"));
                        env.ok(&["undo"]);
                        env.assert_bystanders(&format!("{when}, {args:?}, undo"));
                    }
                }
            });
        }
    });
}

/// What is known not to have been there goes away again, as before. What may have been stays, and `undo` says so.
#[test]
fn undo_of_a_switch_by_git_removes_only_what_it_added() {
    require_git!();
    let env = bystanders_env(".gitignore");
    env.steps(&["switch -qc other", "new=other", "add new", "nm/theirs=other", "add -f nm/theirs", "commit -qm o"]);
    env.steps(&["switch -q main"]);
    env.ok(&["branch", "later"]);
    assert!(!env.repo.join("new").exists());
    env.git(&["switch", "-q", "other"]);
    let out = env.veyra(&["undo"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{said}");
    assert!(!env.repo.join("new").exists(), "this can't have been there");
    // `nm` was ignored, so nobody knows what was in it.
    assert!(env.repo.join("nm/theirs").exists());
    assert!(said.contains("may have been there") && said.contains("nm/theirs") && !said.contains("nm/top"), "{said}");
    env.assert_bystanders("undo");
    env.ok(&["redo"]);
    assert!(env.repo.join("new").exists());
    env.assert_bystanders("redo");
    let json: serde_json::Value = serde_json::from_str(&env.ok(&["undo", "--json"])).unwrap();
    assert_eq!(json["kept"], serde_json::json!(["nm/theirs"]), "{json}");
}

/// A file that the user made since the last Veyra command isn't one that Git checked out.
#[test]
fn undo_keeps_a_new_file_that_was_staged_or_committed_with_git() {
    require_git!();
    let template = bystanders_env(".gitignore");
    for case in [
        &["switch -qc work", "add new"][..],
        &["add new", "switch -qc work", "commit -qm new"],
        &["switch -qc work", "add new", "commit -qm new", "switch -q --detach"],
    ] {
        let env = template.copy();
        env.steps(&["new=made by hand"]);
        env.steps(case);
        let out = env.veyra(&["undo"]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success() && said.contains("may have been there") && said.contains("new"),
            "{case:?}: {said}"
        );
        assert_eq!(env.git(&["branch", "--show-current"]).trim(), "main", "{case:?}");
        assert_eq!(std::fs::read_to_string(env.repo.join("new")).unwrap(), "made by hand\n", "{case:?}");
        env.undo_and_redo_all(&format!("{case:?}"));
        assert!(env.repo.join("new").exists(), "{case:?}");
    }
}

/// What was in a file when Git moved HEAD is what `undo` and `redo` leave there, if Git left it there.
#[test]
fn undo_and_redo_leave_files_alone_that_git_left_alone() {
    require_git!();
    let template = bystanders_env(".gitignore");
    // `git reset` doesn't touch the file. Neither does staging it, but it had this content before.
    for (edit, steps) in [(false, &["switch -qc work", "reset -q HEAD~1"][..]), (true, &["add t", "switch -qc work"])] {
        let env = template.copy();
        if edit {
            env.steps(&["t=edited"]);
        }
        env.ok(&["checkpoint"]);
        let content = std::fs::read_to_string(env.repo.join("t")).unwrap();
        env.steps(steps);
        for command in ["undo", "redo", "undo", "redo"] {
            env.ok(&[command]);
            assert_eq!(std::fs::read_to_string(env.repo.join("t")).unwrap(), content, "{steps:?}, {command}");
        }
        assert_eq!(env.git(&["branch", "--show-current"]).trim(), "work");
    }
}

/// Neither removing a worktree with a junction in it, nor `undo` and `redo` of that, touch what the junction points to.
/// `undo` brings it back as a symbolic link. If the repository has none, removing the worktree says that it can't.
#[cfg(windows)]
#[test]
fn worktree_remove_leaves_what_a_junction_points_to() {
    require_git!();
    for has_links in [true, false] {
        let linked = Linked::new();
        linked.env.git(&["config", "core.symlinks", &has_links.to_string()]);
        let target = linked.env.home.join("target");
        std::fs::create_dir_all(target.join("d")).unwrap();
        std::fs::write(target.join("d/f"), "precious\n").unwrap();
        let is_whole = || std::fs::read_to_string(target.join("d/f")).is_ok_and(|text| text == "precious\n");
        // (Can this user make symbolic links at all?)
        let probe = std::os::windows::fs::symlink_dir(&target, linked.env.home.join("probe"));
        if has_links && probe.is_err() {
            continue;
        }
        let link = linked.dir.join("link");
        let made = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&target).output().unwrap();
        assert!(made.status.success() && link.join("d/f").exists());
        let said = linked.remove(&["--force"]);
        assert_eq!(said.contains("without these") && said.contains("link"), !has_links, "{said}");
        assert!(!linked.dir.exists() && is_whole());
        for command in ["undo", "redo", "undo"] {
            linked.env.ok(&[command]);
            assert!(is_whole(), "{command}");
            assert_eq!(link.join("d/f").exists(), has_links && command == "undo", "{command}");
        }
    }
}

/// Earlier versions didn't record what was ignored, so with their records nothing is certain.
#[test]
fn with_older_records_undo_keeps_what_may_have_been_there() {
    require_git!();
    for (steps, undo) in [
        (&["add .", "switch -qc work"][..], &["undo"][..]),
        (&["v checkpoint"], &["checkpoint", "restore"]),
        (&["v checkpoint"], &["op", "restore"]),
    ] {
        let env = bystanders_env(".gitignore");
        let first = env.newest_operation();
        env.set_ignore_rules(".gitignore", "only\n");
        env.go(steps);
        env.ok(&["checkpoint"]);
        env.take_from_records("ignored");
        let args = if undo == ["undo"] { undo.to_vec() } else { [undo, &[first.as_str()]].concat() };
        let out = env.veyra(&args).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success() && said.contains("may have been there"), "{args:?}: {said}");
        env.assert_bystanders(&format!("{args:?}"));
    }
}

/// The files that Veyra said it kept because they may have been there.
fn kept_files(said: &str) -> Vec<&str> {
    let lines = said.lines().skip_while(|line| !line.contains("may have been there")).skip(1);
    lines.take_while(|line| line.starts_with("    ")).map(str::trim).collect()
}

/// Before Veyra 1.3.35, the snapshot before a `switch` lacked ignored files, also if they are tracked on the other branch.
/// So `undo` keeps what may have been ignored, wherever the rules were, and all of it if they may have changed since. It
/// still removes other files of that branch.
#[test]
fn with_older_records_undo_of_a_switch_keeps_what_may_have_been_ignored() {
    require_git!();
    for source in [".gitignore", "info/exclude", "core.excludesFile"] {
        let template = bystanders_env(source);
        template.steps(&["switch -qc other", "add -f nm ignored d", "theirs=new", "add theirs", "commit -qm theirs"]);
        template.steps(&["switch -q main"]);
        template.write_bystanders();
        template.ok(&["checkpoint"]);
        template.ok(&["switch", "other"]);
        for rules_changed in [false, true] {
            let env = template.copy();
            // (A `.gitignore` is in the snapshot, so it doesn't matter if it changes.)
            let is_unknown = rules_changed && source != ".gitignore";
            env.age_last_record(if is_unknown { -100_000 } else { 100_000 });
            if rules_changed {
                env.set_ignore_rules(source, "only\n");
            }
            for round in 1..=2 {
                let when = format!("{source}, rules changed: {rules_changed}, round {round}");
                let out = env.veyra(&["undo"]).output().unwrap();
                let said = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(out.status.success(), "{when}: {said}");
                env.assert_bystanders(&when);
                assert_eq!(env.git(&["branch", "--show-current"]).trim(), "main", "{when}");
                let mut kept = vec!["d/e/v.vec", "ignored", "nm/top", "nm/x/f"];
                kept.extend(is_unknown.then_some("theirs"));
                assert_eq!(kept_files(&said), kept, "{when}: {said}");
                assert_eq!(env.repo.join("theirs").exists(), is_unknown, "{when}");
                env.ok(&["redo"]);
                env.assert_bystanders(&when);
                assert!(env.repo.join("theirs").exists(), "{when}");
            }
        }
    }
}

/// A file in conflict was put there by the merge, too, so `undo` and `merge --abort` remove it, also with older records. They
/// keep one that may have been ignored before, and say so.
#[test]
fn older_records_of_a_conflict_about_a_deleted_file_can_be_undone() {
    require_git!();
    let template = Env::new();
    template.steps(&[
        ".gitignore=ignored",
        "a=base",
        "b=base",
        "add .",
        "commit -qm base",
        "switch -qc other",
        "a=theirs",
    ]);
    template.steps(&["c=new", "ignored=mine", "add -f .", "commit -qm theirs", "switch -q main", "rm -q a"]);
    template.steps(&["commit -qm ours", "ignored=mine"]);
    template.ok(&["checkpoint"]);
    for back in [&["undo"][..], &["merge", "--abort"]] {
        let env = template.copy();
        env.go(&["v merge other"]);
        assert!(["a", "c", "ignored"].iter().all(|file| env.repo.join(file).exists()));
        assert!(env.repo.join(".git/MERGE_HEAD").exists(), "it stops because `a` was deleted");
        env.age_last_record(100_000);
        env.take_from_records("in_progress");
        let out = env.veyra(back).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{back:?}: {said}");
        assert_eq!(kept_files(&said), ["ignored"], "{back:?}: {said}");
        assert_eq!(env.read("ignored").unwrap(), "mine\n", "{back:?}");
        assert!(!env.repo.join("a").exists() && !env.repo.join("c").exists(), "{back:?}");
        assert_eq!(env.git(&["status", "--porcelain"]), "", "{back:?}");
        assert!(!env.repo.join(".git/MERGE_HEAD").exists(), "{back:?}");
    }
}

impl Env {
    /// What an autostash can change, and what is left of it: files, status, stash entries and notes.
    fn after_autostash(&self) -> String {
        let notes =
            ["MERGE_AUTOSTASH", "MERGE_HEAD", "rebase-merge"].map(|n| (n, self.repo.join(".git").join(n).exists()));
        format!(
            "{}{}{}\n{:?}\n{notes:?}\n{:?}",
            git_status(self),
            self.stashes(),
            self.git(&["log", "-1", "--format=%s %T %D"]),
            exact_files(&self.repo),
            self.git(&["ls-files", "-s"]),
        )
    }

    fn stashes(&self) -> String {
        self.git(&["stash", "list", "--format=%gd %gs"])
    }

    /// Put `k=edited` aside, as if a merge had done so that is over by now.
    fn put_aside(&self) -> String {
        self.steps(&["k=edited"]);
        let id = self.git(&["stash", "create", "autostash"]);
        self.steps(&["checkout -q -- k"]);
        self.write(".git/MERGE_AUTOSTASH", &id);
        id.trim().to_owned()
    }
}

/// What became of an autostash, by what a command says about it. (Git 2.52 and 2.56 put it in different words.)
fn about_stash(out: &std::process::Output) -> Vec<&'static str> {
    let said = String::from_utf8_lossy(&out.stderr);
    let mut about = Vec::new();
    for (what, words) in [
        ("it is in the files", &["Applied autostash"][..]),
        ("it was given up, so it is an entry", &["Autostash exists"]),
        (
            "it conflicts, so it is an entry",
            &["autostash resulted in conflicts", "not apply autostash", "however applying them"],
        ),
    ] {
        if words.iter().any(|words| said.contains(words)) {
            about.push(what);
        }
    }
    about
}

/// Whatever ends a merge or rebase that Git began with `--autostash` brings the changes back, as Git does: into the files,
/// or into the stash list. (`undo` and `redo` of that are in the table above.)
#[test]
fn autostashes_come_back_as_in_git() {
    require_git!();
    let template = progress_env();
    template.steps(&["switch -qc ahead", "z=z", "add z", "commit -qm z", "switch -q work"]);
    // What was edited, what Git began, what follows, and what ends it.
    let mut cases: Vec<(&[&str], &[&str], &str)> = Vec::new();
    const REBASE: &[&str] = &["g rebase --autostash other"];
    const LAST_STOP: &[&str] = &["g rebase --autostash other", "fix", "g rebase --continue", "fix"];
    const MERGE: &[&str] = &["g merge --autostash other"];
    const RESOLVED: &[&str] = &["g merge --autostash other", "fix"];
    const SQUASH: &[&str] = &["g merge -q --squash --autostash side~2"];
    for edits in [&["k=edited"][..], &["a=edited", "k=edited"]] {
        cases.extend([
            (edits, REBASE, "rebase --abort"),
            (edits, LAST_STOP, "rebase --continue"),
            (edits, LAST_STOP, "rebase --skip"),
            (edits, MERGE, "merge --abort"),
            (edits, RESOLVED, "commit -m merged"),
            (edits, RESOLVED, "merge --continue"),
            (edits, MERGE, "reset"),
            (edits, MERGE, "reset --hard"),
            (edits, MERGE, "reset --hard base"),
            (edits, MERGE, "reset -- a"),
        ]);
    }
    for edits in [&["k=edited", "add k"][..], &["x=new", "add x"], &["rm -q k"]] {
        cases.extend([
            (edits, REBASE, "rebase --abort"),
            (edits, LAST_STOP, "rebase --continue"),
            (edits, RESOLVED, "commit -m merged"),
            (edits, MERGE, "reset --hard"),
        ]);
    }
    cases.push((&["k=edited"], SQUASH, "commit -m squashed"));
    cases.push((&["k=edited"], SQUASH, "reset --hard"));
    // The settings do the same as the option.
    cases.push((&["k=edited"], &["g -c rebase.autoStash=true rebase other"], "rebase --abort"));
    cases.push((&["k=edited"], &["g -c merge.autoStash=true merge other"], "reset --hard"));
    // The file was edited again, or another one.
    cases.push((&["k=edited"], &["g merge --autostash other", "fix", "k=again"], "commit -m merged"));
    cases.push((&["k=edited"], &["g merge --autostash other", "fix", "n=again"], "commit -m merged"));
    let failures = std::sync::Mutex::new(Vec::new());
    let compare = |veyra: &Env, git: &Env, by_veyra: &str, by_git: &str, what: String| {
        let (v, g) = (veyra.run(&format!("v {by_veyra}")), git.run(&format!("g {by_git}")));
        let said = |out: &std::process::Output| (out.status.success(), about_stash(out));
        let (is, expected) = ((said(&v), veyra.after_autostash()), (said(&g), git.after_autostash()));
        let [v, g] = [v, g].map(|out| String::from_utf8_lossy(&out.stderr).into_owned());
        let way_out = "Your changes are safe in the stash.\nYou can run \"veyra stash pop\" or \"veyra stash drop\"";
        if is != expected || is.0.1.iter().any(|what| what.ends_with("entry")) != v.contains(way_out) {
            failures.lock().unwrap().push(format!("{what}\n  veyra: {is:?}\n{v}\n  git:   {expected:?}\n{g}"));
        }
    };
    std::thread::scope(|s| {
        for part in cases.chunks(cases.len().div_ceil(4)) {
            let (template, compare) = (&template, &compare);
            s.spawn(move || {
                for (edits, begins, ends) in part {
                    let veyra = template.copy();
                    veyra.steps(edits);
                    veyra.go(begins);
                    let git = veyra.copy();
                    compare(&veyra, &git, ends, ends, format!("{edits:?}, {begins:?}, {ends}"));
                }
            });
        }
    });
    // Git only ends a merge like this with `checkout`.
    template.go(&["k=edited", "g merge --autostash other"]);
    compare(&template.copy(), &template.copy(), "switch --force side", "checkout -q -f side", "switch --force".into());
    // The merge is over, but not what it had put aside.
    template.steps(&["reset -q --hard", "stash clear"]);
    template.put_aside();
    for ends in [
        "commit --allow-empty -m x",
        "commit --amend -m x",
        "switch side",
        "switch -c new",
        "merge base",
        "merge ahead",
        "reset --hard",
    ] {
        compare(&template.copy(), &template.copy(), ends, ends, format!("only a note, {ends}"));
    }
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{}:\n{}", failures.len(), failures.join("\n"));
}

/// Where Veyra can't bring back what was put aside, it says so, and doesn't forget it.
#[test]
fn an_autostash_stays_noted_until_it_is_somewhere() {
    require_git!();
    let env = progress_env();
    let id = env.put_aside();
    env.write(".git/refs/stash.lock", "");
    let out = env.run("v reset --hard");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success() && said.contains(&id) && said.contains("can't be written"), "{said}");
    assert_eq!((env.read("k").as_deref(), env.stashes().as_str()), (Some("base\n"), ""));
    std::fs::remove_file(env.repo.join(".git/refs/stash.lock")).unwrap();
    env.ok(&["commit", "--allow-empty", "-m", "x"]);
    assert_eq!((env.read("k").as_deref(), env.repo.join(".git/MERGE_AUTOSTASH").exists()), (Some("edited\n"), false));
    // A note that says nothing.
    env.steps(&["checkout -q -- k"]);
    env.write(".git/MERGE_AUTOSTASH", "nothing\n");
    let out = env.run("v commit --allow-empty -m y");
    assert!(out.status.success() && String::from_utf8_lossy(&out.stderr).contains("'nothing' is not a stash"));
    assert!(!env.repo.join(".git/MERGE_AUTOSTASH").exists());
}

/// Undoing what Git began also brings back what it had put aside. If that is nowhere else, it gets into the stash list.
#[test]
fn undo_of_what_git_began_keeps_the_autostash() {
    require_git!();
    let template = progress_env();
    for begin in ["g rebase --autostash other", "g merge --autostash other"] {
        let env = template.copy();
        env.go(&["v checkpoint", "k=edited", "x=new", "add x", "v checkpoint"]);
        let start = env.everything(false);
        env.go(&[begin]);
        let stopped = env.everything(false);
        assert_eq!((env.read("k").as_deref(), env.read("x")), (Some("base\n"), None), "{begin}");
        for round in 1..=2 {
            env.ok(&["undo"]);
            assert_eq!(env.everything(false), start, "{begin}, round {round}");
            assert_eq!(
                (env.read("k").as_deref(), env.read("x").as_deref()),
                (Some("edited\n"), Some("new\n")),
                "{begin}"
            );
            env.ok(&["redo"]);
            assert_eq!(env.everything(false), stopped, "{begin}, round {round}");
            assert_eq!((env.read("k").as_deref(), env.read("x")), (Some("base\n"), None), "{begin}");
        }
        // Edited again: then it doesn't fit.
        let other = env.copy();
        other.steps(&["k=again"]);
        let out = other.run("v undo");
        assert!(String::from_utf8_lossy(&out.stderr).contains("goes into the stash list"), "{begin}: {out:?}");
        assert_eq!((other.read("k").as_deref(), other.stashes().as_str()), (Some("again\n"), "stash@{0} autostash\n"));
        // `op restore` leaves the files of an operation without a snapshot alone.
        let external = env.operations().iter().position(|kind| kind == "external").unwrap();
        let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
        env.ok(&["op", "restore", "--before", log[external]["id"].as_str().unwrap()]);
        assert_eq!(
            (env.read("k").as_deref(), env.stashes().as_str()),
            (Some("base\n"), "stash@{0} autostash\n"),
            "{begin}"
        );
        env.ok(&["undo"]);
        assert_eq!(env.everything(false), stopped, "{begin}");
    }
}

/// `git merge --abort` only takes back what the merge did. So does Veyra, also if Git began it and did more just before.
#[test]
fn merge_abort_leaves_other_changes_alone() {
    require_git!();
    let template = progress_env();
    for steps in [
        &["g merge --no-ff other", "k=edited", "v2=new"][..],
        &["v checkpoint", "g merge --no-ff other", "k=edited"],
        &["v checkpoint", "k=committed", "g commit -qam outside", "g merge --no-ff other"],
        &["v checkpoint", "k=edited", "g merge --autostash other", "n=edited"],
        &["v checkpoint", "g merge --no-ff --no-commit side~2", "k=edited"],
        // The one that Veyra remembers was another one.
        &["v merge --no-ff other", "v merge --abort", "a=later", "g commit -qam later", "g merge --no-ff other"],
        &["v merge --no-ff other", "g merge --abort", "a=later", "g commit -qam later", "g merge --no-ff other"],
    ] {
        let veyra = template.copy();
        veyra.go(steps);
        let git = veyra.copy();
        assert!(veyra.repo.join(".git/MERGE_HEAD").exists(), "{steps:?}");
        let (v, g) = (veyra.run("v merge --abort"), git.run("g merge --abort"));
        assert!(v.status.success() && g.status.success(), "{steps:?}: {v:?}");
        assert_eq!(veyra.after_autostash(), git.after_autostash(), "{steps:?}");
        assert!(!veyra.repo.join(".git/AUTO_MERGE").exists(), "{steps:?}");
    }
}

/// The list of stash entries is the reflog of `refs/stash`. The journal knows it, also when Git changed it, and what was
/// dropped survives `git gc`.
#[test]
fn undo_brings_back_stash_entries_that_git_dropped() {
    require_git!();
    let template = progress_env();
    for n in 1..=3 {
        for command in ["stash drop -q", "stash drop -q stash@{1}", "stash clear", "stash pop -q"] {
            if n == 1 && command.contains("@{1}") {
                continue;
            }
            let env = template.copy();
            for i in 1..=n {
                env.write("a", &format!("{i}\n"));
                env.git(&["stash", "push", "-q", "-m", &format!("entry {i}")]);
            }
            env.ok(&["checkpoint"]);
            let list = || env.git(&["stash", "list", "--format=%gd %H %gs"]);
            let before = list();
            assert_eq!(before.lines().count(), n);
            env.git(&command.split(' ').collect::<Vec<_>>());
            let after = list();
            env.steps(&["gc -q --prune=now"]);
            let what = format!("{command} with {n}");
            for (undo, expected) in [("undo", &before), ("redo", &after), ("undo", &before)] {
                env.ok(&[undo]);
                assert_eq!(&list(), expected, "{what}, {undo}");
            }
            env.steps(&["checkout -q -- a", "gc -q --prune=now", "fsck --strict --no-dangling"]);
            for i in 0..n {
                env.git(&["stash", "apply", "-q", &format!("stash@{{{i}}}")]);
                assert_eq!(env.read("a").unwrap(), format!("{}\n", n - i), "{what}");
                env.steps(&["checkout -q -- a"]);
            }
        }
    }
}

/// `op show` and `undo --json` name the stash entries that an operation changed.
#[test]
fn changed_stash_entries_are_named() {
    require_git!();
    let env = progress_env();
    env.go(THREE_STASHES);
    env.ok(&["stash", "drop", "1"]);
    let log: serde_json::Value = serde_json::from_str(&env.ok(&["op", "log", "--json"])).unwrap();
    let shown = env.ok(&["op", "show", log[0]["id"].as_str().unwrap()]);
    let lines: Vec<&str> = shown.lines().filter(|line| line.starts_with("Stash:    D ")).collect();
    assert!(lines.len() == 1 && lines[0].ends_with(" On work: two"), "{shown}");
    let undone: serde_json::Value = serde_json::from_str(&env.ok(&["undo", "--json"])).unwrap();
    assert_eq!(undone["stashes"], serde_json::json!([{"change": "back", "message": "On work: two"}]));
}

/// Undoing `git stash` puts the changes back into the files, because they would be nowhere else. If they don't fit there,
/// the entry stays.
#[test]
fn undo_of_git_stash_keeps_the_changes() {
    require_git!();
    let template = progress_env();
    template.ok(&["checkpoint"]);
    for (edits, stash) in [
        (&["a=edited"][..], "g stash"),
        (&["a=staged", "add a", "a=edited", "k=edited", "x=new", "add x"], "g stash push -m message"),
        (&["a=edited", "x=new"], "g stash -u"),
    ] {
        let env = template.copy();
        env.go(edits);
        env.ok(&["checkpoint"]);
        let start = env.everything(true);
        env.go(&[stash]);
        let entry = env.git(&["stash", "list", "--format=%H %gs"]);
        let said = env.ok(&["undo"]);
        assert!(said.contains("stash    entry removed: "), "{stash}: {said}");
        assert_eq!(env.everything(true), start, "{stash}");
        env.ok(&["redo"]);
        assert_eq!(env.git(&["stash", "list", "--format=%H %gs"]), entry, "{stash}");

        let env = template.copy();
        env.go(edits);
        env.go(&[stash, "a=other"]);
        let entry = env.git(&["stash", "list", "--format=%H %gs"]);
        let out = env.run("v undo");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success() && said.contains("these stash entries stay"), "{stash}: {said}");
        assert_eq!(env.git(&["stash", "list", "--format=%H %gs"]), entry, "{stash}");
        assert_eq!(env.read("a").as_deref(), Some("other\n"), "{stash}");
    }
}

/// Records from before Veyra 1.3.38 don't have the stash list, but the newest entry.
#[test]
fn older_records_about_stashes_can_be_undone() {
    require_git!();
    let template = progress_env();
    template.go(THREE_STASHES);
    let list = |env: &Env| env.git(&["stash", "list", "--format=%H"]);
    let three = list(&template);
    for (command, after_undo) in [("stash drop", 3), ("stash pop", 3), ("stash clear", 1), ("stash push -m four", 3)] {
        let env = template.copy();
        env.steps(&["b=4"]);
        env.go(&[&format!("v {command}")]);
        let after = list(&env);
        env.take_from_records("stash_log");
        env.ok(&["undo"]);
        assert_eq!(
            list(&env).lines().collect::<Vec<_>>(),
            three.lines().take(after_undo).collect::<Vec<_>>(),
            "{command}"
        );
        env.ok(&["redo"]);
        assert_eq!(list(&env), after, "{command}");
        env.git(&["fsck", "--strict", "--no-dangling"]);
    }
}

/// Stashes that are made within a second can be one and the same commit. Each is an entry of its own, as in Git, and
/// `undo` and `redo` tell them apart by their places, also with older records, which only have `refs/stash`.
#[test]
fn the_same_stash_can_be_in_the_list_twice() {
    require_git!();
    let run = |env: &Env, command: &str| {
        let (tool, args) = command.split_once(' ').unwrap();
        let args: Vec<&str> = args.split(' ').collect();
        let mut cmd = if tool == "v" { env.veyra(&args) } else { git_cmd(env, &args) };
        let now = "1792483200 +0000";
        let out = cmd.env("GIT_AUTHOR_DATE", now).env("GIT_COMMITTER_DATE", now).output().unwrap();
        assert!(out.status.success(), "{command}: {out:?}");
    };
    let state = |env: &Env| (env.git(&["stash", "list", "--format=%gd %H %gs"]), env.read("a").unwrap());
    // (The ids of the commits differ: Git doesn't end their messages with a newline.)
    let contents = |env: &Env| (env.git(&["stash", "list", "--format=%gd %T %gs"]), env.read("a").unwrap());
    let start = Env::new();
    start.steps(&["a=base", "add .", "commit -qm base"]);
    let [veyra, git] = ["v", "g"].map(|tool| {
        let env = start.copy();
        for content in ["1\n", "2\n", "1\n"] {
            env.write("a", content);
            run(&env, &format!("{tool} stash push"));
        }
        env
    });
    let three = state(&veyra);
    assert_eq!(contents(&veyra), contents(&git));
    let ids: Vec<&str> = three.0.lines().map(|line| line.split(' ').nth(1).unwrap()).collect();
    assert!(ids.len() == 3 && ids[0] == ids[2] && ids[0] != ids[1], "{ids:?}");

    // Older versions didn't record when an entry below the newest was dropped, and only that one comes back after `clear`.
    let on_top = ["stash drop", "stash pop"];
    let others =
        ["stash drop stash@{1}", "stash drop stash@{2}", "stash pop stash@{1}", "stash pop stash@{2}", "stash clear"];
    let newer = on_top.iter().chain(&others).map(|command| (*command, false));
    for (command, older) in newer.chain(on_top.map(|command| (command, true))) {
        let (veyra, git) = (veyra.copy(), git.copy());
        run(&veyra, &format!("v {command}"));
        run(&git, &format!("g {command}"));
        let after = state(&veyra);
        assert_eq!(contents(&veyra), contents(&git), "{command}");
        if older {
            veyra.take_from_records("stash_log");
        }
        for (back, expected) in [("undo", &three), ("redo", &after), ("undo", &three)] {
            run(&veyra, &format!("v {back}"));
            assert_eq!(&state(&veyra), expected, "{command}, {back}, older: {older}");
        }
    }
    for older in [false, true] {
        let env = veyra.copy();
        if older {
            env.take_from_records("stash_log");
        }
        run(&env, "v undo");
        let (list, a) = state(&env);
        let left: Vec<&str> = list.lines().map(|line| line.split(' ').nth(1).unwrap()).collect();
        assert_eq!((&left[..], a.as_str()), (&ids[1..], "1\n"), "older: {older}");
        run(&env, "v redo");
        assert_eq!(state(&env), three, "older: {older}");
    }
}

/// `stash apply` and `pop` start from what is staged, as in Git, and give back everything or nothing.
#[test]
fn stashes_are_applied_as_in_git() {
    require_git!();
    let template = progress_env();
    let mut not_staged = 0;
    for (steps, command) in [
        // The same change is staged, but not in the file.
        (&["k=edited", "g stash -q", "k=edited", "add k", "k=base"][..], "stash pop"),
        // Another one is staged.
        (&["a=edited", "g stash -q", "k=staged", "add k"], "stash pop"),
        (&["a=edited", "g stash -q", "a=staged", "add a"], "stash pop"),
        // The untracked file comes back also if the other one conflicts.
        (&["a=edited", "x=new", "g stash -q -u", "a=other", "add a", "commit -qm x"], "stash pop"),
        // What was staged comes back staged, also after another commit, but not if it conflicts.
        (&["k=staged", "add k", "a=edited", "g stash -q", "s=later", "add s", "commit -qm later"], "stash pop --index"),
        (
            &["k=staged", "add k", "a=edited", "g stash -q", "k=other", "add k", "commit -qm later"],
            "stash apply --index",
        ),
        // If a file conflicts, the others in the stash come back staged, also those that weren't. That is said.
        (
            &["k=staged", "add k", "a=edited", "b=edited", "g stash -q", "a=other", "add a", "commit -qm later"],
            "stash pop --index",
        ),
        (&["x=new", "add x", "rm -q k", "g stash -q"], "stash pop"),
        // An edit in the way.
        (&["a=edited", "g stash -q", "a=again"], "stash pop"),
    ] {
        let veyra = template.copy();
        veyra.go(steps);
        let git = veyra.copy();
        let (v, g) = (veyra.run(&format!("v {command}")), git.run(&format!("g {command}")));
        assert_eq!(v.status.success(), g.status.success(), "{steps:?}, {command}: {v:?}");
        assert_eq!(veyra.after_autostash(), git.after_autostash(), "{steps:?}, {command}");
        let says_so = |out: &std::process::Output| {
            String::from_utf8_lossy(&out.stderr).lines().any(|line| line == "Index was not unstashed.")
        };
        assert_eq!(says_so(&v), says_so(&g), "{steps:?}, {command}: {v:?}");
        not_staged += usize::from(says_so(&g));
    }
    assert_eq!(not_staged, 1);
}

/// Where nothing can be written, nothing is dropped.
#[test]
fn a_stash_outside_the_sparse_checkout_stays() {
    require_git!();
    let env = Env::new();
    env.steps(&["in/a=base", "out/b=base", "add .", "commit -qm base", "in/a=edited", "out/b=edited", "stash -q"]);
    env.steps(&["sparse-checkout set in"]);
    let before = env.everything(true);
    let out = env.run("v stash pop");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success() && said.contains("out/b") && said.contains("veyra sparse add"), "{said}");
    assert_eq!(env.everything(true), before);
    env.ok(&["sparse", "disable"]);
    env.ok(&["stash", "pop"]);
    assert_eq!((env.read("in/a").as_deref(), env.read("out/b").as_deref()), (Some("edited\n"), Some("edited\n")));
}

/// The stash list is written whatever `core.logAllRefUpdates` is, and an entry stays on one line, as in Git.
#[test]
fn the_stash_list_is_written_as_by_git() {
    require_git!();
    let list = |tool: &str| {
        let env = Env::new();
        env.steps(&["a=base", "add .", "commit -qm base", "config core.logAllRefUpdates false"]);
        for (i, message) in ["one", "two\n  lines ", "three"].iter().enumerate() {
            env.write("a", &format!("{i}\n"));
            let args = ["stash", "push", "-m", message];
            let out = if tool == "v" { env.veyra(&args).output() } else { git_cmd(&env, &args).output() }.unwrap();
            assert!(out.status.success(), "{tool}: {out:?}");
            assert_eq!(env.read("a").as_deref(), Some("base\n"));
        }
        assert_eq!(
            std::fs::read_to_string(env.repo.join(".git/logs/refs/stash")).unwrap().lines().count(),
            3,
            "{tool}"
        );
        // (Git doesn't end the messages of these commits with a newline.)
        let entries = env.git(&["stash", "list", "--format=%gd %gs%n%B"]);
        entries.lines().filter(|line| !line.is_empty()).map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(list("v"), list("g"));
}

/// In a linked worktree, a merge or rebase has its own notes, but the stash list is shared.
#[test]
fn autostashes_come_back_in_a_linked_worktree() {
    require_git!();
    let linked = Linked::new();
    linked.env.steps(&["b=main", "add b", "commit -qm m1"]);
    let list = || linked.env.stashes();
    let stop = |command: &str| {
        linked.write("a", "edited\n");
        assert!(
            !git_cmd(&linked.env, &["-C", linked.dir.to_str().unwrap(), command, "--autostash", "main"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(std::fs::read_to_string(linked.dir.join("a")).unwrap(), "base\n");
    };
    let run = |args: &[&str]| {
        let out = linked.veyra(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let read = || std::fs::read_to_string(linked.dir.join("a")).unwrap();
    for command in ["rebase", "merge"] {
        stop(command);
        assert!(run(&[command, "--abort"]).contains("Applied autostash."), "{command}");
        assert_eq!((read().as_str(), list().as_str()), ("edited\n", ""), "{command}");
        run(&["undo"]);
        assert_eq!(read(), "base\n", "{command}");
        run(&["redo"]);
        assert_eq!(
            (read().as_str(), linked.git(&["status", "--porcelain"]).as_str()),
            ("edited\n", " M a\n"),
            "{command}"
        );
        linked.git(&["checkout", "-q", "--", "a"]);
    }
    stop("merge");
    assert!(run(&["reset", "--hard"]).contains("creating a new stash entry"));
    assert_eq!((read().as_str(), list().as_str()), ("base\n", "stash@{0} autostash\n"));
    run(&["undo"]);
    assert_eq!(list(), "");
    linked.git(&["merge", "--abort"]);
    assert_eq!(read(), "edited\n");

    // An entry that was made in another worktree isn't for this one to take back.
    run(&["checkpoint"]);
    linked.env.steps(&["a=main", "stash -q"]);
    let entry = list();
    assert!(run(&["undo"]).contains("these stash entries stay"));
    assert_eq!((read().as_str(), list()), ("edited\n", entry));
}

/// `checkpoint restore` brings back files, and nothing else. What is in progress goes on, and it says so.
#[test]
fn checkpoint_restore_says_what_is_still_in_progress() {
    require_git!();
    let start = Env::new();
    start.steps(&["a=base", "k=base", "add .", "commit -qm base", "switch -qc side", "a=side", "commit -qam side"]);
    start.steps(&["n=side", "add n", "commit -qm more", "switch -q main", "a=main", "commit -qam main"]);
    let patch = start.git(&["format-patch", "-1", "--stdout", "side~1"]);
    std::fs::write(start.home.join("p.patch"), patch).unwrap();
    let mail = start.home.join("p.patch").to_str().unwrap().to_owned();
    start.write("a", "mine\n");
    start.ok(&["checkpoint", "-m", "mine"]);
    let id = start.newest_operation();
    start.steps(&["checkout -q ."]);
    for (steps, name, tool) in [
        (&["g merge side"][..], "merge", "veyra"),
        (&["v merge side"], "merge", "veyra"),
        (&["g merge -s ours --no-commit side"], "merge", "veyra"),
        (&["v cherry-pick side~1"], "cherry-pick", "veyra"),
        (&["g cherry-pick side~1 side"], "cherry-pick", "veyra"),
        (&["v revert HEAD~1"], "revert", "veyra"),
        (&["v rebase side"], "rebase", "veyra"),
        (&["g rebase --merge side"], "rebase", "veyra"),
        (&["g rebase --apply side"], "rebase", "git"),
        (&[&format!("g am -3 {mail}")], "am", "git"),
        (&[], "", ""),
    ] {
        let env = start.copy();
        env.go(steps);
        let in_progress = env.in_progress();
        assert_eq!(in_progress.is_empty(), name.is_empty(), "{steps:?}");
        let out = env.veyra(&["checkpoint", "restore", &id]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success() && env.read("a").as_deref() == Some("mine\n"), "{steps:?}: {said}");
        assert_eq!(env.in_progress(), in_progress, "{steps:?}");
        assert_eq!(said.contains("in progress"), !name.is_empty(), "{steps:?}: {said}");
        if name.is_empty() {
            continue;
        }
        for way in ["--abort", "--quit"] {
            assert!(said.contains(&format!("`{tool} {name} {way}`")), "{steps:?}: {said}");
        }
        // Nothing is changed the second time, so there is nothing to say.
        let again = env.veyra(&["checkpoint", "restore", &id]).output().unwrap();
        assert!(again.status.success() && !String::from_utf8_lossy(&again.stderr).contains("in progress"), "{steps:?}");
        env.ok(&["undo"]);
        let json: serde_json::Value =
            serde_json::from_str(&env.ok(&["checkpoint", "restore", &id, "a", "--json"])).unwrap();
        assert_eq!((&json["in_progress"], &json["files"]), (&name.into(), &serde_json::json!(["a"])), "{steps:?}");
        // The way out that it names is one.
        let mut quit = if tool == "git" { git_cmd(&env, &[name, "--quit"]) } else { env.veyra(&[name, "--quit"]) };
        assert!(quit.output().unwrap().status.success(), "{steps:?}");
        let json = env.ok(&["checkpoint", "restore", &id, "--json"]);
        assert!(
            json.contains("\"in_progress\": null") && env.read("a").as_deref() == Some("mine\n"),
            "{steps:?}: {json}"
        );
    }
    let json: serde_json::Value = serde_json::from_str(&start.ok(&["checkpoint", "restore", &id, "--json"])).unwrap();
    assert!(json["in_progress"].is_null() && json["checkpoint"].as_str().unwrap().starts_with(&id), "{json}");
}

mod dropped;
mod options;
mod policy;
mod prune;
