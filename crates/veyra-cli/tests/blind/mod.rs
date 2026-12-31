//! A check that doesn't see everything says so, or stops. It never passes because it didn't look.

use super::*;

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
