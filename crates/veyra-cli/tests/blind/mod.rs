//! A check that doesn't see everything says so, or stops. It never passes because it didn't look.

use super::*;

const SECRETS: &str = ".veyra/secrets.toml";
const INTENT: &str = ".veyra/intents/int-keep.toml";

/// The ways to have `.veyra/` and `docs/` in the index, but not in the working tree. (Each is a list of Git commands.)
const LEFT_OUT: [&[&str]; 4] = [
    &["sparse-checkout set --cone --no-sparse-index src"],
    &["sparse-checkout set --cone --sparse-index src"],
    &["sparse-checkout set --no-cone src/"],
    &[
        "update-index --skip-worktree .veyra/secrets.toml .veyra/analyzers.toml .veyra/scopes.toml .veyra/intents/int-keep.toml docs/keep",
    ],
];

impl Env {
    /// A project with its own rules in `.veyra/`, committed, and all files there.
    fn with_policies() -> Env {
        let env = Env::new();
        let rule = |more: &str| format!("[[rule]]\nid = \"own\"\npattern = \"ACME-[0-9]{{6}}\"\n{more}\n");
        env.write(SECRETS, &rule("description = \"ACME key\"\nconfidence = \"high\""));
        env.write(".veyra/analyzers.toml", &rule("message = \"own rule\"\npaths = [\"src/**\"]\nseverity = \"high\""));
        env.write(".veyra/scopes.toml", "[scope.docs]\npaths = [\"docs\"]\n");
        env.write(
            INTENT,
            "id = \"int-keep\"\ntitle = \"Keep it\"\ncreated = \"2026-01-01\"\n\n\
             [[guard]]\npaths = [\"docs/keep\"]\nmust_contain = \"kept\"\n\n\
             [[guard]]\npaths = [\"src/a\"]\nmust_contain = \"keep_me\"\n",
        );
        env.write("docs/keep", "kept\n");
        env.write("src/a", "keep_me()\n");
        env.git(&["add", "."]);
        env.git(&["commit", "-qm", "base"]);
        env.git(&["config", "veyra.intentPolicy", "block"]);
        env
    }

    /// Run the Git commands in one of [`LEFT_OUT`].
    fn leave_out(&self, how: &[&str]) {
        for command in how {
            self.git(&command.split(' ').collect::<Vec<_>>());
        }
        let _ = std::fs::remove_dir_all(self.repo.join(".veyra"));
        let _ = std::fs::remove_dir_all(self.repo.join("docs"));
        assert_eq!(self.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn rules_that_are_not_checked_out_count() {
    require_git!();
    let start = Env::with_policies();
    let log = fake_ai(&start);
    for how in LEFT_OUT {
        let env = start.copy();
        env.leave_out(how);
        let case = how.join(", ");
        let head = env.git(&["rev-parse", "HEAD"]);

        assert!(env.ok(&["intent", "list"]).contains("int-keep"), "{case}");
        assert!(env.ok(&["intent", "show", "int-keep"]).contains("Keep it"), "{case}");
        // (The file of the other guard isn't there either.)
        assert!(env.ok(&["intent", "verify"]).contains("1 intent"), "{case}");
        assert!(env.ok(&["intent", "verify", "--staged"]).contains("1 intent"), "{case}");

        env.write("src/leak", "key = ACME-123456\n");
        env.refuses(&["security", "scan"], "", &case);
        env.git(&["add", "src/leak"]);
        assert!(env.ok(&["analyze"]).contains("own rule"), "{case}");
        env.refuses(&["security", "scan", "--staged"], "", &case);
        env.refuses(&["commit", "-m", "x"], "commit blocked", &case);
        env.refuses(&["commit", "-m", "x", "src/leak"], "commit blocked", &case);
        env.refuses(&["ai", "explain", "--staged"], "nothing was sent", &case);
        assert!(!log.exists(), "{case}");
        env.git(&["rm", "-qf", "src/leak"]);

        env.write("src/a", "gone\n");
        env.refuses(&["intent", "verify"], "", &case);
        env.git(&["add", "src/a"]);
        env.refuses(&["commit", "-m", "x"], "intentPolicy", &case);
        assert_eq!(env.git(&["rev-parse", "HEAD"]), head, "{case}");
        env.ok(&["commit", "--no-verify", "--intent", "int-keep", "-m", "x"]);
        assert!(env.git(&["log", "-1", "--format=%B"]).contains("Intent: int-keep"), "{case}");
        assert_eq!(env.git(&["diff", "--name-only", "HEAD~1", "HEAD"]), "src/a\n", "{case}");
        env.git(&["fsck", "--strict", "--no-dangling"]);

        env.ok(&["sparse", "set", "--scope", "docs"]);
        assert!(env.read("docs/keep").is_some() && env.read("src/a").is_none(), "{case}");
    }
}

/// Windows can't have files with such names, so there they can only be left out. They count like the others.
#[test]
fn files_with_names_that_windows_cannot_have_count() {
    require_git!();
    let env = Env::with_policies();
    env.git(&["config", "core.protectNTFS", "false"]);
    let intent = env.read(INTENT).unwrap().replace("int-keep", "int-other").replace("docs/keep", "docs/a|b");
    env.write("intent", &intent);
    let names = [(".veyra/intents/a|b.toml", "intent"), ("docs/a|b", "docs/keep")];
    for (name, like) in names {
        let blob = env.git(&["hash-object", "-w", like]);
        env.git(&["update-index", "--add", "--cacheinfo", &format!("100644,{},{name}", blob.trim())]);
        env.git(&["update-index", "--skip-worktree", name]);
    }
    std::fs::remove_file(env.repo.join("intent")).unwrap();
    env.git(&["commit", "-qm", "names"]);
    assert_eq!(env.git(&["status", "--porcelain"]), "");

    assert!(env.ok(&["intent", "list"]).contains("int-other"));
    assert!(env.ok(&["intent", "verify"]).contains("2 intents"));
    env.ok(&["security", "scan"]);
    env.write("src/a", "gone\n");
    let out = env.veyra(&["intent", "verify"]).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains("int-other"));
}

/// What the user deleted stays deleted. Only what isn't checked out counts as it is staged.
#[test]
fn rules_that_were_deleted_do_not_count() {
    require_git!();
    let env = Env::with_policies();
    std::fs::remove_dir_all(env.repo.join(".veyra")).unwrap();
    assert!(!env.ok(&["intent", "list"]).contains("int-keep"));
    env.write("src/leak", "key = ACME-123456\n");
    env.ok(&["security", "scan"]);
    assert!(!env.ok(&["analyze"]).contains("own rule"));
    env.ok(&["security", "allow", "0123456789abcdef"]);
}

/// To change a file, it has to be there. Otherwise the new one would lack what the staged one has.
#[test]
fn rules_that_are_not_checked_out_are_not_replaced() {
    require_git!();
    let start = Env::with_policies();
    for (i, how) in LEFT_OUT.into_iter().enumerate() {
        let env = start.copy();
        env.leave_out(how);
        let case = how.join(", ");
        let hint = if i < 3 { "veyra sparse add .veyra" } else { "--no-skip-worktree" };
        env.refuses(&["security", "allow", "0123456789abcdef"], hint, &case);
        env.refuses(&["intent", "close", "int-keep"], hint, &case);
        assert!(!env.repo.join(".veyra").exists(), "{case}");
        assert_eq!(env.git(&["status", "--porcelain"]), "", "{case}");
        if i < 3 {
            env.ok(&["sparse", "add", ".veyra"]);
            assert!(env.read("docs/keep").is_none(), "{case}");
        } else {
            env.git(&["update-index", "--no-skip-worktree", SECRETS, INTENT]);
            env.ok(&["restore", SECRETS, INTENT]);
        }
        env.ok(&["security", "allow", "0123456789abcdef"]);
        env.ok(&["intent", "close", "int-keep"]);
        let text = env.read(SECRETS).unwrap();
        assert!(text.contains("ACME") && text.contains("0123456789abcdef"), "{case}: {text}");
        assert!(env.read(INTENT).unwrap().contains("closed"), "{case}");
        assert!(env.git(&["status", "--porcelain"]).starts_with(" M .veyra/"), "{case}");
    }
}

#[test]
fn rules_that_cannot_be_read_stop_the_command() {
    require_git!();
    let start = Env::with_policies();
    start.write("src/new", "new\n");
    start.git(&["add", "src/new"]);

    // In conflict, and not there.
    for file in [SECRETS, INTENT, ".veyra/analyzers.toml"] {
        let env = start.copy();
        let ids = [":", "HEAD:"].map(|at| env.git(&["rev-parse", &format!("{at}{file}")]));
        let entries = format!(
            "0 {}\t{file}\n100644 {} 1\t{file}\n100644 {} 2\t{file}\n",
            "0".repeat(40),
            ids[0].trim(),
            ids[1].trim()
        );
        std::fs::write(env.home.join("entries"), entries).unwrap();
        let input = std::fs::File::open(env.home.join("entries")).unwrap();
        assert!(git_cmd(&env, &["update-index", "--index-info"]).stdin(input).status().unwrap().success());
        std::fs::remove_file(env.repo.join(file)).unwrap();
        let command: &[&str] = match file {
            SECRETS => &["security", "scan"],
            INTENT => &["intent", "verify"],
            _ => &["analyze"],
        };
        env.refuses(command, file, "in conflict");
    }

    // In a partial clone, they are fetched when they are needed. If that isn't possible, it's an error.
    start.git(&["reset", "-q", "--hard"]);
    start.git(&["config", "uploadpack.allowFilter", "true"]);
    start.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let url = format!("file://{}", start.repo.to_string_lossy().replace('\\', "/"));
    for is_there in [true, false] {
        let repo = start.home.join(format!("clone-{is_there}"));
        start.ok(&["clone", "--filter=blob:none", "--sparse", "src", &url, repo.to_str().unwrap()]);
        let env = Env { _tmp: tempfile::tempdir().unwrap(), home: start.home.clone(), repo };
        assert!(!has_object_locally(&env, &env.repo, &format!("HEAD:{SECRETS}")));
        let origin = start.home.join("moved");
        if !is_there {
            std::fs::rename(&start.repo, &origin).unwrap();
        }
        env.write("src/leak", "key = ACME-123456\n");
        env.git(&["add", "src/leak"]);
        env.refuses(&["commit", "-m", "x"], if is_there { "commit blocked" } else { SECRETS }, "a partial clone");
        env.refuses(&["security", "scan"], if is_there { "" } else { SECRETS }, "a partial clone");
        match is_there {
            true => assert!(env.ok(&["intent", "verify"]).contains("1 intent")),
            false => env.refuses(&["intent", "verify"], INTENT, "a partial clone"),
        }
    }
}

/// Git's sparse index has one entry for a folder that isn't checked out. Everything goes on as with a full one.
#[test]
fn a_sparse_index_is_an_index() {
    require_git!();
    let start = Env::new();
    for file in ["top", "src/a", "src/b", "docs/deep/c", "docs/d", "other/e"] {
        start.write(file, &format!("{file}\n"));
    }
    start.git(&["add", "."]);
    start.git(&["commit", "-qm", "base"]);
    start.git(&["switch", "-qc", "topic"]);
    start.write("docs/d", "topic\n");
    start.git(&["commit", "-qam", "topic"]);
    start.git(&["switch", "-q", "main"]);
    let files = start.git(&["ls-tree", "-r", "HEAD"]);
    start.git(&["sparse-checkout", "set", "--cone", "--sparse-index", "src"]);
    assert!(start.git(&["ls-files", "--sparse"]).contains("docs/\n"));

    let env = start.copy();
    assert_eq!(env.ok(&["status", "--short"]), "");
    assert_eq!(env.ok(&["ls-files"]), env.git(&["ls-files"]));
    env.write("src/a", "edited\n");
    env.write("docs/new", "new\n");
    assert_eq!(env.ok(&["status", "--short"]), " M src/a\n?? docs/new\n");
    std::fs::remove_dir_all(env.repo.join("docs")).unwrap();

    // (Each of these writes the index.)
    for commands in [
        &["add src/a", "commit -m x"][..],
        &["commit -am x"],
        &["commit -m x src/a"],
        &["mv src/b src/c", "commit -am x"],
        &["rm src/b", "commit -am x"],
        &["stash", "stash pop", "commit -am x"],
        &["add src/a", "unstage src/a", "commit -am x"],
    ] {
        let (ours, gits) = (start.copy(), start.copy());
        for (env, veyra) in [(&ours, true), (&gits, false)] {
            env.write("src/a", "edited\n");
            for command in commands {
                let args: Vec<&str> = command.split(' ').collect();
                match veyra {
                    true => drop(env.ok(&args)),
                    false if args[0] == "unstage" => drop(env.git(&["restore", "--staged", args[1]])),
                    false => drop(env.git(&args)),
                }
            }
        }
        let state = |env: &Env| {
            ["ls-tree -r HEAD", "ls-files -t", "status --porcelain"].map(|c| env.git(&c.split(' ').collect::<Vec<_>>()))
        };
        assert_eq!(state(&ours), state(&gits), "{commands:?}");
        ours.git(&["fsck", "--strict", "--no-dangling"]);
        ours.ok(&["undo"]);
        ours.ok(&["redo"]);
        assert_eq!(state(&ours), state(&gits), "{commands:?}, undone and done again");
    }

    let env = start.copy();
    env.ok(&["merge", "topic"]);
    assert_eq!(env.git(&["show", "HEAD:docs/d"]), "topic\n");
    env.ok(&["undo"]);
    assert_eq!(env.git(&["ls-tree", "-r", "HEAD"]), files);
    env.ok(&["sparse", "disable"]);
    assert_eq!(env.read("docs/deep/c").as_deref(), Some("docs/deep/c\n"));
    env.assert_git_clean_and_valid();
}

/// New files in a folder that isn't checked out: nothing may take them for not there, also where `a` and `A` are two names.
#[test]
fn new_files_outside_the_sparse_checkout_are_seen() {
    require_git!();
    let start = Env::new();
    for file in ["src/a", "docs/deep/c", "docs/d"] {
        start.write(file, "1\n");
    }
    start.git(&["add", "."]);
    start.git(&["commit", "-qm", "base"]);
    for index in ["--sparse-index", "--no-sparse-index"] {
        for ignore_case in ["true", "false"] {
            let (env, case) = (start.copy(), format!("{index}, {ignore_case}"));
            env.git(&["config", "core.ignorecase", ignore_case]);
            env.git(&["sparse-checkout", "set", "--cone", index, "src"]);
            env.write("docs/deep/new", "new\n");
            env.write("docs/new", "new\n");
            env.write("src/a", "2\n");

            let status = env.git(&["status", "--short", "--untracked-files=all"]);
            assert_eq!(status, " M src/a\n?? docs/deep/new\n?? docs/new\n", "{case}");
            assert_eq!(env.ok(&["status", "--short"]), status, "{case}");
            assert_eq!(env.git(&["status", "--short", "--untracked-files=all"]), status, "{case}");
            let would = env.ok(&["clean", "--dry-run"]);
            assert!(would.contains("docs/new") && would.contains("docs/deep/new"), "{case}: {would}");

            let made = env.ok(&["checkpoint"]);
            std::fs::remove_dir_all(env.repo.join("docs")).unwrap();
            env.ok(&["checkpoint", "restore", made.split(' ').nth(1).unwrap()]);
            assert_eq!(env.read("docs/new").as_deref(), Some("new\n"), "{case}");
            assert_eq!(env.read("docs/d"), None, "{case}");
            assert_eq!(env.git(&["status", "--short", "--untracked-files=all"]), status, "{case}");
        }
    }
}

/// Text as Windows programs save it: a name, and the bytes.
fn utf16(text: &str) -> [(&'static str, Vec<u8>); 4] {
    let little = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    let big = |text: &str| text.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
    let marked = format!("\u{feff}{text}");
    [
        ("UTF-16", little(&marked)),
        ("UTF-16BE", big(&marked)),
        ("UTF-16 without a mark", little(text)),
        ("UTF-16BE without a mark", big(text)),
    ]
}

fn fake_token(last: &str) -> String {
    format!("gh{}_{}{last}", "p", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R")
}

/// Windows PowerShell writes UTF-16 with `>`. For Git, that is a binary file.
#[test]
fn secrets_in_utf16_files_are_found() {
    require_git!();
    let start = Env::new();
    start.commit_file("a", "a\n", "base");
    let line = |token: &str| format!("first\r\nkey = '{token}'\r\nlast\r\n");
    let new = line(&fake_token("9")).replace("first", "new first");
    for ((case, first), (_, second)) in utf16(&line(&fake_token("8"))).into_iter().zip(utf16(&new)) {
        let env = start.copy();
        std::fs::write(env.repo.join("k.txt"), &first).unwrap();
        env.refuses(&["security", "scan"], "", case);
        env.git(&["add", "k.txt"]);
        env.refuses(&["commit", "-m", "x"], "k.txt:2", case);
        env.refuses(&["security", "scan", "--staged"], "", case);
        let out = env.veyra(&["security", "scan", "--json"]).output().unwrap();
        let found: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!((&found[0]["line"], &found[0]["path"]), (&2.into(), &"k.txt".into()), "{case}");
        env.git(&["commit", "-qm", "x"]);
        env.refuses(&["security", "scan", "--rev", "HEAD"], "", case);

        // Only the lines that are new count.
        let more = utf16(&line(&fake_token("8")).replace("last", "changed")).into_iter().find(|(c, _)| *c == case);
        std::fs::write(env.repo.join("k.txt"), more.unwrap().1).unwrap();
        env.ok(&["commit", "-am", "another line"]);
        std::fs::write(env.repo.join("k.txt"), &second).unwrap();
        env.refuses(&["commit", "-am", "x"], "k.txt:2", case);
        // For everything else it's as binary as for Git.
        assert!(env.git(&["diff"]).contains("Binary files"), "{case}");
        assert!(env.ok(&["diff"]).contains("Binary files"), "{case}");
        env.ok(&["security", "allow", found[0]["fingerprint"].as_str().unwrap()]);
        env.write("k.txt", "");
        env.ok(&["security", "scan"]);
    }
}

/// The other checks see the text, too.
#[test]
fn guards_and_rules_see_utf16_files() {
    require_git!();
    let start = Env::with_policies();
    for (case, data) in utf16("keep_me() // ACME-123456\r\n") {
        let env = start.copy();
        std::fs::write(env.repo.join("src/a"), data).unwrap();
        env.ok(&["intent", "verify"]);
        assert!(env.ok(&["analyze"]).contains("own rule"), "{case}");
    }
}

/// `ai resolve` sends whole files, whatever they are.
#[test]
fn secrets_in_utf16_files_are_not_sent() {
    require_git!();
    let env = Env::new();
    let log = fake_ai(&env);
    let write = |text: &str| std::fs::write(env.repo.join("a"), &utf16(text)[2].1).unwrap();
    write("base\r\n");
    env.git(&["add", "a"]);
    env.git(&["commit", "-qm", "base"]);
    env.git(&["switch", "-qc", "topic"]);
    write(&format!("key = '{}'\r\n", fake_token("8")));
    env.git(&["commit", "-qam", "topic"]);
    env.git(&["switch", "-q", "main"]);
    write("main\r\n");
    env.git(&["commit", "-qam", "main"]);
    env.veyra(&["merge", "topic"]).assert().failure();
    env.refuses(&["ai", "resolve", "a"], "nothing was sent", "a conflict");
    assert!(!log.exists());
}

/// A file that is too large isn't scanned, and that is said. For binary files there is nothing to say.
#[test]
fn files_that_are_not_scanned_are_named() {
    require_git!();
    let env = Env::new();
    env.commit_file("a", "a\n", "base");
    let large = format!("key = '{}'\n{}", fake_token("8"), "some text\n".repeat(120_000));
    env.write("large.sql", &large);
    let mut picture = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    std::fs::write(env.repo.join("small.png"), &picture).unwrap();
    picture.resize(1_200_000, 7);
    std::fs::write(env.repo.join("large.png"), &picture).unwrap();
    env.git(&["add", "."]);
    for args in [
        &["security", "scan", "--json"][..],
        &["security", "scan", "--staged"],
        &["commit", "-m", "x"],
        &["security", "scan", "--rev", "HEAD"],
    ] {
        let out = env.veyra(args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        let lines: Vec<&str> = err.lines().filter(|l| l.contains("not scanned")).collect();
        assert!(matches!(lines[..], [line] if line.contains("large.sql") && !line.contains("png")), "{args:?}: {err}");
        if args.contains(&"--json") {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "[]");
        }
    }
    assert!(env.veyra(&["doctor"]).output().unwrap().stdout.windows(18).any(|w| w == b"1 file not scanned"));
    env.git(&["rm", "-q", "large.sql"]);
    env.git(&["commit", "-qm", "without"]);
    let out = env.veyra(&["security", "scan"]).output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Until the proposed commits are approved, `--split -a` changes nothing, as it says.
#[test]
fn a_split_that_is_not_made_stages_nothing() {
    require_git!();
    let start = Env::new();
    let log = fake_ai(&start);
    start.write("c.txt", "c\n");
    start.write("a.txt", "a\n");
    start.commit_file("b.txt", "b\n", "base");
    start.git(&["add", "."]);
    start.git(&["commit", "-qm", "others"]);
    start.write("a.txt", "staged\n");
    start.git(&["add", "a.txt"]);
    start.write("a.txt", "new a\n");
    start.write("b.txt", "new b\n");
    let state =
        |env: &Env| (env.git(&["ls-files", "-s"]), env.git(&["log", "--format=%s"]), env.git(&["status", "-s"]));
    let before = state(&start);

    let env = start.copy();
    assert!(env.ok(&["commit", "--split", "-a", "--dry-run"]).contains("Would send"));
    assert_eq!(state(&env), before, "a dry run");
    // (There is nobody to ask.)
    env.refuses(&["commit", "--split", "-a"], "", "not approved");
    assert_eq!(state(&env), before, "not approved");
    std::fs::create_dir_all(env.repo.join(".git/hooks")).unwrap();
    write_script(&env.repo.join(".git/hooks/pre-commit"), "exit 1");
    env.refuses(&["commit", "--split", "-a", "--yes"], "", "a hook refuses");
    assert_eq!(state(&env), before, "a hook refuses");
    // A plan that leaves out a file can't be used.
    let env = start.copy();
    env.write("c.txt", "new c\n");
    let before = state(&env);
    env.refuses(&["commit", "--split", "-a", "--yes"], "nothing was changed", "an unusable plan");
    assert_eq!(state(&env), before, "an unusable plan");

    let env = start.copy();
    env.ok(&["commit", "--split", "-a", "--yes"]);
    assert_eq!(env.git(&["log", "--format=%s", "-2"]), "docs: add b\nfeat: add a\n");
    assert_eq!(env.git(&["show", "HEAD:a.txt"]) + &env.git(&["show", "HEAD:b.txt"]), "new a\nnew b\n");
    env.assert_git_clean_and_valid();
    assert!(log.exists());
}

/// The page of a commit says that the intents can't be read, and has everything else.
#[test]
fn serve_shows_that_an_intent_file_is_broken() {
    require_git!();
    use std::io::BufRead;
    let env = Env::with_policies();
    env.git(&["commit", "-q", "--allow-empty", "-m", "about it\n\nIntent: int-keep"]);
    env.write(".veyra/intents/broken.toml", "id = \n");
    let mut cmd = env.veyra(&["serve", "--no-open", "--port", "0"]);
    let mut child = KillOnDrop(cmd.stdout(std::process::Stdio::piped()).spawn().unwrap());
    let mut line = String::new();
    std::io::BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let url = line.split_whitespace().last().unwrap();
    let port: u16 = url.split(':').nth(2).unwrap().split('/').next().unwrap().parse().unwrap();
    let token = url.split("token=").nth(1).unwrap();
    let page = |rev: &str| -> serde_json::Value {
        let id = env.git(&["rev-parse", rev]);
        let head = format!("Host: 127.0.0.1:{port}\r\nX-Veyra-Token: {token}\r\nConnection: close");
        let (status, body) = http(port, &format!("GET /api/commit/{} HTTP/1.1\r\n{head}\r\n\r\n", id.trim()));
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let commit = page("HEAD");
    assert_eq!((&commit["summary"], &commit["intents"][0]["id"]), (&"about it".into(), &"int-keep".into()));
    assert!(commit["intents_error"].as_str().unwrap().contains("broken.toml"), "{commit}");
    assert_eq!(page("HEAD~1")["intents_error"], serde_json::Value::Null, "there is nothing to say about intents");
    std::fs::remove_file(env.repo.join(".veyra/intents/broken.toml")).unwrap();
    let commit = page("HEAD");
    assert_eq!(
        (&commit["intents"][0]["title"], &commit["intents_error"]),
        (&"Keep it".into(), &serde_json::Value::Null)
    );
}

/// `[id]` is a folder in some projects, and `i` or `d` in a pattern.
#[test]
fn guards_know_paths_with_brackets() {
    require_git!();
    let env = Env::new();
    env.write("src/[user-id]/page.tsx", "check()\n");
    env.write("src/[id]/page.tsx", "check()\n");
    env.git(&["add", "."]);
    env.git(&["commit", "-qm", "base"]);
    env.git(&["config", "veyra.intentPolicy", "block"]);
    let create = |path: &str| {
        let args = ["--json", "intent", "create", "--title", "x", "--guard-path", path, "--guard-contains", "check"];
        let out = env.veyra(&args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
        let made: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (made["id"].as_str().unwrap().to_owned(), made["path"].as_str().unwrap().to_owned(), err)
    };
    let [a, b] = ["src/[id]/page.tsx", "src/[user-id]/page.tsx"].map(|path| {
        let (id, _, err) = create(path);
        assert_eq!(err, "", "{path}");
        id
    });
    env.git(&["add", ".veyra"]);
    env.ok(&["commit", "-m", "intents"]);

    for (dir, id) in [("[id]", &a), ("[user-id]", &b)] {
        let env = env.copy();
        env.write(&format!("src/{dir}/page.tsx"), "gone\n");
        env.refuses(&["intent", "verify"], "", dir);
        env.refuses(&["commit", "-am", "x"], id, dir);
    }
    // The pattern still has its other meaning: the text has to be in one of the files.
    let other = env.copy();
    other.write("src/i/page.tsx", "check()\n");
    other.write("src/[id]/page.tsx", "gone\n");
    other.ok(&["intent", "verify"]);

    // One that matches nothing doesn't protect anything (yet).
    let (id, file, err) = create("src/[ab]/page.tsx");
    assert!(err.contains("matches no file: src/[ab]/page.tsx") && err.contains("[[]id]"), "{err}");
    assert_eq!(file, format!(".veyra/intents/{id}.toml"));
    env.ok(&["intent", "close", &id]);

    // Rules for `analyze` have the same patterns.
    let rule = "[[rule]]\nid = \"own\"\npattern = \"eval\"\nmessage = \"own rule\"\npaths = [\"src/[id]/page.tsx\"]\n";
    env.write(".veyra/analyzers.toml", rule);
    env.write("src/[id]/page.tsx", "check(); eval()\n");
    assert!(env.ok(&["analyze"]).contains("own rule"));
}

/// Names of submodules that aren't there, or that are only part of a path.
#[test]
fn submodule_commands_name_what_is_not_there() {
    require_git!();
    let env = Env::new();
    let other = env.copy();
    other.commit_file("x", "x\n", "x");
    env.commit_file("src/f", "f\n", "base");
    let url = other.repo.to_string_lossy().replace('\\', "/");
    for path in ["lib", "deps/two"] {
        env.git(&["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", &url, path]);
    }
    env.git(&["commit", "-qm", "submodules"]);
    let settings = |env: &Env| {
        let list = env.git(&["config", "--list", "--local", "--name-only"]);
        list.lines().filter(|key| key.starts_with("submodule.") && key.ends_with(".url")).collect::<Vec<_>>().join(" ")
    };
    for name in ["lib", "deps/two"] {
        env.git(&["config", "--remove-section", &format!("submodule.{name}")]);
    }
    for args in ["init nope", "init lib nope", "update nope", "update --init nope", "update --init lib nope", "init li"]
    {
        let args: Vec<&str> = ["submodule"].into_iter().chain(args.split(' ')).collect();
        let [veyra, git] = [true, false].map(|is_veyra| {
            let env = env.copy();
            let out = tool(&env, is_veyra, &args).output().unwrap();
            let named = String::from_utf8_lossy(&out.stderr).contains(&format!("'{}'", args[args.len() - 1]));
            (out.status.code(), named, settings(&env))
        });
        assert_eq!(veyra, git, "{args:?}");
        assert_eq!(veyra, (Some(1), true, String::new()), "{args:?}");
    }
    let (lib, two) = ("submodule.lib.url", "submodule.deps/two.url");
    let both = format!("{lib} {two}");
    for (arg, expected) in
        [("lib", lib), ("lib/", lib), ("deps", two), ("deps/two", two), (".", &both), ("src", ""), ("src/f", "")]
    {
        let args = ["submodule", "init", arg];
        let found = [true, false].map(|is_veyra| {
            let env = env.copy();
            let out = tool(&env, is_veyra, &args).output().unwrap();
            assert!(out.status.success(), "{arg}: {}", String::from_utf8_lossy(&out.stderr));
            let mut found: Vec<String> = settings(&env).split(' ').map(str::to_owned).collect();
            found.sort();
            found
        });
        let mut expected: Vec<&str> = expected.split(' ').collect();
        expected.sort();
        assert!(found.iter().all(|found| *found == expected), "{arg}: {found:?}");
    }
}

/// A folder on the way to a submodule can be a link to somewhere else. What is there is none of our business.
#[test]
fn submodules_are_not_looked_for_behind_a_link() {
    require_git!();
    let start = Env::new();
    if symlink("nowhere", &start.home.join("probe")).is_err() {
        eprintln!("skipping: symbolic links are not permitted here");
        return;
    }
    let other = start.copy();
    other.commit_file("x", "one\n", "one");
    let url = other.repo.to_string_lossy().replace('\\', "/");
    start.commit_file("f", "f\n", "base");
    start.git(&["config", "protocol.file.allow", "always"]);
    for path in ["a", "d/x"] {
        start.git(&["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", &url, path]);
    }
    start.git(&["commit", "-qm", "submodules"]);
    other.commit_file("x", "two\n", "two");

    // (where the link is, where it leads, is there a repository with other content)
    for (link, target, is_there) in [
        ("d", "../home/victim", false),
        ("d", "../home/victim", true),
        ("d", ".git", false),
        ("d", "inside", true),
        ("d/x", "../../home/victim/x", true),
        ("d/x", "../inside/x", false),
    ] {
        let case = format!("{link} -> {target}, {is_there}");
        let env = start.copy();
        let _ = std::fs::remove_dir_all(env.repo.join("a"));
        std::fs::remove_dir_all(env.repo.join("d")).unwrap();
        for section in ["submodule.a", "submodule.d/x"] {
            env.git(&["config", "--remove-section", section]);
        }
        for dir in ["a", "inside/x", "../home/victim/x"] {
            std::fs::create_dir_all(env.repo.join(dir)).unwrap();
        }
        if link == "d/x" {
            std::fs::create_dir(env.repo.join("d")).unwrap();
        }
        let place = env.repo.join(link).parent().unwrap().join(target);
        symlink(target, &env.repo.join(link)).unwrap();
        let there = if link == "d" { place.join("x") } else { place };
        if is_there {
            env.git(&["clone", "-q", &url, &there.to_string_lossy()]);
        }
        let listing = || {
            let mut names: Vec<_> = std::fs::read_dir(&there)
                .map(|dir| dir.map(|entry| entry.unwrap().file_name()).collect())
                .unwrap_or_default();
            names.sort();
            let head = is_there.then(|| env.git(&["-C", &there.to_string_lossy(), "rev-parse", "HEAD"]));
            (names, head, env.git(&["config", "--list", "--local"]), env.repo.join("a/.git").exists())
        };
        let before = listing();
        for args in [
            &["submodule", "update", "--init"][..],
            &["submodule", "update", "--init", "--recursive"],
            &["submodule", "update", "--init", "d/x"],
            &["submodule", "add", &url, "d/x"],
        ] {
            env.refuses(args, "d/x", &case);
            assert_eq!(listing(), before, "{case}: {args:?}");
        }
        // Reading is no harm, but what is there isn't the submodule.
        let status = env.ok(&["submodule", "status"]);
        assert!(status.lines().any(|line| line.starts_with('-') && line.ends_with(" d/x")), "{case}: {status}");
        if is_there {
            env.refuses(&["submodule", "foreach", "echo ran > ran"], "d/x", &case);
        } else {
            env.ok(&["submodule", "foreach", "echo ran > ran"]);
        }
        assert_eq!(listing(), before, "{case}");
        // The other one isn't affected.
        assert!(env.ok(&["submodule", "update", "--init", "a"]).contains("'a': checked out"), "{case}");
        env.git(&["config", "submodule.d/x.url", &url]);
        let before = listing();
        env.refuses(&["submodule", "update"], "d/x", &case);
        assert_eq!(listing(), before, "{case}");
    }
}

/// A submodule that was just cloned is news, also if its branch is where it should be. As in Git, it's detached.
#[test]
fn a_cloned_submodule_is_reported() {
    require_git!();
    let start = Env::new();
    let other = start.copy();
    other.commit_file("x", "x\n", "x");
    let url = other.repo.to_string_lossy().replace('\\', "/");
    start.git(&["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", &url, "lib"]);
    start.git(&["commit", "-qm", "submodule"]);
    let found = [true, false].map(|is_veyra| {
        let env = start.copy();
        std::fs::remove_dir_all(env.repo.join("lib")).unwrap();
        let _ = std::fs::remove_dir_all(env.repo.join(".git/modules"));
        env.git(&["config", "protocol.file.allow", "always"]);
        let mut said = Vec::new();
        for _ in 0..2 {
            let mut command = tool(&env, is_veyra, &["submodule", "update", "--init"]);
            let out = command.env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "protocol.file.allow");
            let out = out.env("GIT_CONFIG_VALUE_0", "always").output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            said.push(String::from_utf8_lossy(&out.stdout).contains("'lib': checked out"));
        }
        (said, env.git(&["-C", "lib", "rev-parse", "--abbrev-ref", "HEAD"]))
    });
    assert_eq!(found[0], found[1]);
    assert_eq!(found[0], (vec![true, false], "HEAD\n".to_owned()));
}

/// Git leaves a file with the skip-worktree mark alone, and says so if that is what was named.
#[test]
fn adding_a_marked_file_is_refused_as_in_git() {
    require_git!();
    let env = Env::new();
    for path in ["src/f", "src/g", "top"] {
        env.write(path, "1\n");
    }
    env.git(&["add", "."]);
    env.git(&["commit", "-qm", "base"]);
    for (mark, is_edited) in [("--skip-worktree", true), ("--skip-worktree", false), ("--assume-unchanged", true)] {
        let env = env.copy();
        env.git(&["update-index", mark, "src/f"]);
        match is_edited {
            true => env.write("src/f", "2\n"),
            false => std::fs::remove_file(env.repo.join("src/f")).unwrap(),
        }
        env.write("src/g", "2\n");
        // (The first ones are where the marks make a difference.)
        let commands = [
            "add src/f",
            "add .",
            "add -u src/f",
            "add src/f src/g",
            "add src",
            "add -u",
            "add -A",
            "add *f",
            "add -f src/f",
            "add src/f top",
            "add -N src/f",
        ];
        let count = if mark == "--skip-worktree" && is_edited { commands.len() } else { 4 };
        for args in &commands[..count] {
            let args: Vec<&str> = args.split(' ').collect();
            let [veyra, git] = [true, false].map(|is_veyra| {
                let env = env.copy();
                let out = tool(&env, is_veyra, &args).output().unwrap();
                let err = String::from_utf8_lossy(&out.stderr).into_owned();
                let state = env.git(&["ls-files", "-s"]) + &env.git(&["ls-files", "-v"]);
                (out.status.code(), err.contains("sparse"), state)
            });
            assert_eq!(veyra, git, "{mark}, {args:?}");
        }
    }
}

/// `mv` says what is in the way before it changes anything.
#[test]
fn moving_below_a_file_is_refused() {
    require_git!();
    let env = Env::new();
    for path in ["src/f", "src/g", "other/g", "gone/x"] {
        env.write(path, "1\n");
    }
    env.git(&["add", "."]);
    env.git(&["commit", "-qm", "base"]);
    // (Only in the index.)
    std::fs::remove_dir_all(env.repo.join("gone")).unwrap();
    let state = |env: &Env| (env.git(&["ls-files", "-s"]), env.git(&["status", "-s"]));
    let before = state(&env);
    for (args, why) in [
        ("mv other/g src/f/z", "'src/f' is a file"),
        ("mv other src/f/z", "'src/f' is a file"),
        ("mv -f other/g src/f/y/z", "'src/f' is a file"),
        ("mv other/g gone/x/y", "'gone/x' is a file"),
        ("mv src/f src/f/z", "inside it"),
        ("mv src src/new", "inside it"),
        ("mv src src", "inside it"),
        ("mv other/g gone", "'gone/x'"),
    ] {
        let args: Vec<&str> = args.split(' ').collect();
        let copy = env.copy();
        copy.refuses(&args, why, "");
        assert_eq!(state(&copy), before, "{args:?}");
        assert!(!copy.repo.join("gone").exists(), "{args:?}");
        if args[args.len() - 1] != "gone" && args[args.len() - 1] != "gone/x/y" {
            assert!(!tool(&env.copy(), false, &args).output().unwrap().status.success(), "{args:?}");
        }
    }
    env.ok(&["mv", "other", "src/new"]);
    env.ok(&["mv", "src/f", "src/new/f"]);
    assert!(env.repo.join("src/new/f").is_file() && env.repo.join("src/new/g").is_file());
}

/// The settings of a branch go with it, and come back with it.
#[test]
fn a_deleted_branch_takes_its_settings_along() {
    require_git!();
    let env = Env::new();
    env.commit_file("a", "a\n", "base");
    env.git(&["branch", "keep"]);
    for branch in ["x", "y/z"] {
        env.git(&["branch", "--track", branch, "keep"]);
        env.git(&["config", &format!("branch.{branch}.description"), "two words # and more"]);
    }
    env.git(&["branch", "plain"]);
    env.git(&["config", "branch.keep.rebase", "true"]);
    let settings = |env: &Env| {
        let mut all: Vec<String> = env
            .git(&["config", "--list", "--local"])
            .lines()
            .map(str::to_owned)
            .filter(|l| l.starts_with("branch."))
            .collect();
        all.sort();
        all
    };
    let before = settings(&env);
    assert_eq!(before.len(), 7);
    for names in [&["x"][..], &["x", "y/z"], &["plain"], &["plain", "y/z"]] {
        for command in [&["branch", "-d"][..], &["branch", "-D"]] {
            let args: Vec<&str> = command.iter().chain(names).copied().collect();
            let [veyra, git] = [env.copy(), env.copy()];
            veyra.ok(&args);
            git.git(&args);
            let after = settings(&git);
            assert_eq!(settings(&veyra), after, "{args:?}");
            veyra.ok(&["undo"]);
            assert_eq!(settings(&veyra), before, "undo {args:?}");
            veyra.ok(&["redo"]);
            assert_eq!(settings(&veyra), after, "redo {args:?}");
            veyra.ok(&["undo"]);
            assert_eq!(settings(&veyra), before, "undo {args:?} again");
            veyra.git(&["config", "--list"]);
        }
    }
    let gone = env.copy();
    gone.ok(&["branch", "cleanup", "--yes"]);
    assert_eq!(settings(&gone), [""; 0]);
    gone.ok(&["undo"]);
    assert_eq!(settings(&gone), before);
    // What is said about a branch of that name in the meantime counts.
    env.ok(&["branch", "-d", "x"]);
    env.git(&["config", "branch.x.description", "newer"]);
    env.ok(&["undo"]);
    assert_eq!(env.git(&["config", "--get-regexp", r"^branch\.x\."]), "branch.x.description newer\n");
}

/// The upstream of a branch can be a branch here: `git switch -c local --track main`.
#[test]
fn an_upstream_in_this_repository_is_no_remote() {
    require_git!();
    let env = Env::new();
    env.commit_file("a", "a\n", "base");
    env.git(&["switch", "-q", "-c", "local", "--track", "main"]);
    let head = |env: &Env| env.git(&["rev-parse", "local", "main"]);
    let before = head(&env);
    for args in [&["push"][..], &["push", "-n"], &["sync", "--push"]] {
        env.refuses(args, "'main', a branch in this repository", "");
        env.refuses(args, "`veyra remote add origin <url>`", "");
        assert!(
            !String::from_utf8_lossy(&env.veyra(args).output().unwrap().stderr).contains("remote add ."),
            "{args:?}"
        );
        assert!(!tool(&env, false, &["push"]).output().unwrap().status.success());
    }
    env.refuses(&["push", ".", "HEAD:main"], "'.' is this repository", "");
    assert_eq!(head(&env), before);

    // Everything else works without a remote.
    assert!(env.ok(&["sync"]).contains("local is up to date with main"));
    env.git(&["switch", "-q", "main"]);
    env.commit_file("b", "b\n", "on main");
    env.git(&["switch", "-q", "local"]);
    let diverged = env.copy();
    env.ok(&["sync"]);
    assert_eq!(env.git(&["rev-parse", "local"]), env.git(&["rev-parse", "main"]));
    env.ok(&["undo"]);
    assert_eq!(env.git(&["rev-parse", "local"]), env.git(&["rev-parse", "main~1"]));
    diverged.commit_file("c", "c\n", "on local");
    diverged.ok(&["sync"]);
    assert_eq!(diverged.git(&["log", "--format=%s"]), "on local\non main\nbase\n");

    // With a remote, the hint names it, and that works.
    let origin = env.home.join("there.git").to_string_lossy().replace('\\', "/");
    env.git(&["init", "-q", "--bare", &origin]);
    env.git(&["remote", "add", "there", &origin]);
    env.refuses(&["push"], "`veyra push there local`", "");
    env.ok(&["push", "there", "local"]);
}
