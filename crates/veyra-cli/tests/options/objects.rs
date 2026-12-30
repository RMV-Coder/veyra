//! Looking at commits, files, folders and ranges: `show`, `diff A...B`, `ls-tree`.

use super::*;

/// Files that are easy to spoil when they are printed, folders, tags, and branches that changed `a` or `b`.
fn objects_env() -> Env {
    let env = Env::new();
    let files: [(&str, &[u8]); 6] = [
        ("crlf", b"a\r\nb\r\n"),
        ("bin", b"\0\x01\xff\xfe"),
        ("esc", b"\x1b[31mred\x1b[0m\n"),
        ("end", b"no newline"),
        ("with space", b"x\n"),
        ("\u{fc}mlaut \u{e9}", b"x\n"),
    ];
    for (path, content) in files {
        std::fs::write(env.repo.join(path), content).unwrap();
    }
    env.steps(&["add .", "commit -qm first", "tag first"]);
    env.steps(&["a=base", "b=base", "k=base", "d/x=base", "d/e/z=base", "add .", "commit -qm base", "tag light"]);
    env.steps(&["tag -a v1 -m v1", "switch -qc side", "b=side", "commit -qam side"]);
    env.steps(&["switch -qc conf main", "a=conf", "commit -qam conf"]);
    env.steps(&["switch -q main", "a=main", "commit -qam main"]);
    env.steps(&["switch -qc twice", "a=twice", "b=twice", "commit -qam twice", "switch -q main"]);
    env
}

/// `show <commit>:<file>` is for getting the file back, so it prints its bytes and nothing else.
#[test]
fn show_prints_a_file_byte_for_byte() {
    require_git!();
    let env = objects_env();
    let blob = env.git(&["rev-parse", "HEAD:bin"]);
    let mut lines: Vec<String> = [
        "show HEAD:crlf",
        "show HEAD:bin",
        "show HEAD:esc",
        "show HEAD:end",
        "show \"HEAD:with space\"",
        "show \"HEAD:\u{fc}mlaut \u{e9}\"",
        "show v1:a",
        "show light:d/e/z",
        "show side:b HEAD:a",
        "show HEAD:end HEAD:a",
        "show HEAD:a HEAD:a",
        "show :a",
        "show :0:a",
        "@d show HEAD:./x",
        "@d show HEAD:../a",
        "@d show HEAD:./e/../x",
        "@d show :./x",
        "@d show :0:../a",
        "@d show HEAD:d/x",
        // These aren't there.
        "show HEAD:nothing",
        "show HEAD:a/",
        "show HEAD:../a",
        "show nothing:a",
        "show :nothing",
        "show :1:a",
        "@d show HEAD:x",
        "@d show HEAD:../../a",
        "@d show :x",
    ]
    .map(str::to_owned)
    .into();
    lines.push(format!("show {}", blob.trim()));
    in_parallel(&lines, |line| prints_something_else(&env, line));

    // What is staged, and the three versions of a file in conflict.
    let staged = env.copy_all();
    staged.steps(&["a=staged", "add a", "a=edited"]);
    in_parallel(&["show :a", "show HEAD:a"], |line| prints_something_else(&staged, line));
    let conflict = env.copy_all();
    conflict.go(&["g merge conf"]);
    let lines = ["show :1:a", "show :2:a", "show :3:a", "show :a", "show :0:a", "show :1:b", "show :b"];
    in_parallel(&lines, |line| prints_something_else(&conflict, line));

    // The words help to find the right name.
    for (line, words) in [
        ("@d show HEAD:x", "HEAD:./x"),
        ("@d show :x", ":./x"),
        ("show HEAD:nothing", "no 'nothing' in 'HEAD'"),
        ("show nothing:a", "unknown revision 'nothing'"),
    ] {
        let out = run_line(&env, true, line);
        assert!(said(&out).contains(words), "{line}: {}", said(&out));
    }
    assert!(said(&run_line(&conflict, true, "show :a")).contains(":2:a"));
}

#[test]
fn show_lists_what_is_in_a_folder() {
    require_git!();
    let env = objects_env();
    let lines = [
        "show HEAD:",
        "show HEAD:d",
        "show HEAD:d/",
        "show HEAD^{tree}",
        "show v1^{tree}",
        "show HEAD:d HEAD:d/e",
        "show HEAD:a HEAD:d",
        "show HEAD:d HEAD:a",
        "@d show HEAD:./",
        "@d show HEAD:./e",
        "show HEAD:d -- b",
    ];
    in_parallel(&lines, |line| prints_something_else(&env, line));
}

/// Several commits, files and folders at once, ranges, and only what changed in some paths.
#[test]
fn show_takes_several_objects_and_paths() {
    require_git!();
    let env = objects_env();
    // Git 2.55 also shows commits that change nothing in the paths. Its release notes for 2.56 call that a mistake ("restore
    // pathspec filtering"), and no other version does it. So there, the lines for that can't be compared.
    let leaves_out_the_others = env.git(&["show", "-s", "--format=%s", "HEAD", "--", "nothing"]).is_empty();
    let lines = [
        "show",
        "show @",
        "show side",
        "show side main",
        "show HEAD HEAD",
        "show --stat side main",
        "show HEAD HEAD:a side",
        "show HEAD:a HEAD",
        "show HEAD:d HEAD",
        "show HEAD HEAD:d side",
        "show HEAD^!",
        "show HEAD^@",
        "show ^HEAD",
        "show :/bas",
        "show side~1..side",
        "show light..twice",
        "show ..side",
        "show twice ^HEAD~1",
        "show -- a",
        "show side -- b",
        "show side b",
        "show light..twice -- b",
        "show side HEAD:a -- b",
        "show HEAD *",
        "show light d a",
        "@d show HEAD ../a",
        // Without `--`, paths have to exist, and names don't come after them.
        "show HEAD nothing",
        "show nothing",
        "show HEAD b nothing",
        "show HEAD b side",
        "show b side",
        "@d show HEAD a",
        "show nothing..side",
    ];
    in_parallel(&lines, |line| prints_something_else(&env, line));
    // Only commits that change something there.
    let lines = [
        "show HEAD -- b",
        "show side twice conf -- b",
        "show --stat side twice conf -- b",
        "show HEAD -- side",
        "show :!a",
        "show side :!b",
        "show HEAD -- nothing",
        "show HEAD d",
        "show HEAD :!a",
        "@d show HEAD x",
    ];
    if leaves_out_the_others {
        in_parallel(&lines, |line| prints_something_else(&env, line));
    }

    // A name that is also a file.
    env.steps(&["side=file"]);
    let lines = ["show side", "show side --", "show HEAD side", "show side -- b", "show side~0"];
    in_parallel(&lines, |line| prints_something_else(&env, line));
    if leaves_out_the_others {
        in_parallel(&["show -- side"], |line| prints_something_else(&env, line));
    }

    // The first commit of a shallow clone has parents that aren't there.
    env.steps(&["clone -q --bare . ../o.git"]);
    let url = format!("file://{}", env.repo.parent().unwrap().join("o.git").to_string_lossy().replace('\\', "/"));
    env.git(&["clone", "-q", "--depth", "1", "-c", "core.quotePath=false", &url, "../shallow"]);
    let lines = ["@../shallow show -- a b bin crlf d end", "@../shallow show --stat HEAD"];
    in_parallel(&lines, |line| prints_something_else(&env, line));
}

/// `diff A...B` shows what B changed since it left A. `A^!` is what the commit A changed.
#[test]
fn diff_takes_ranges() {
    require_git!();
    let env = objects_env();
    env.steps(&["checkout -q --orphan alone", "commit -qm alone", "switch -q main", "b=edited"]);
    let lines = [
        "diff main..side",
        "diff ..side",
        "diff side..",
        "diff main...side",
        "diff ...side",
        "diff side...",
        "diff --stat main...side",
        "diff --name-only v1...side",
        "diff --name-status main...twice -- b",
        "diff --name-only main...side -- a",
        "diff side^!",
        "diff twice^!",
        "diff twice^-",
        "diff twice^-1",
        "diff side^@",
        "diff main ^side",
        "diff ^side main",
        "diff main:d..side:d",
        "diff --name-only v1:..side:",
        "diff first^!",
        "diff ^side",
        "diff --staged side^@",
        // These don't work.
        "diff main...alone",
        "diff nothing...side",
        "diff main...nothing",
        "diff main:d...side:d",
        "diff main...side main",
        "diff main..side main..side",
        "diff --staged main...side",
        "diff --staged main..side",
        "diff --staged main side",
        "diff twice^-2",
    ];
    in_parallel(&lines, |line| prints_something_else(&env, line));

    // With several merge bases, one of them is taken, and that is said.
    env.steps(&["b=base", "switch -qc x main", "switch -qc y side", "merge -q -m m --no-ff main", "switch -q x"]);
    env.steps(&["merge -q -m m --no-ff side", "k=x", "commit -qam x"]);
    let bases = env.git(&["merge-base", "--all", "x", "y"]);
    assert_eq!(bases.lines().count(), 2, "{bases}");
    let out = run_line(&env, true, "diff --name-only y...x");
    let expected = |base: &str| env.git(&["diff", "--name-only", base, "x"]);
    assert!(out.status.success() && said(&out).contains("merge base"), "{}", said(&out));
    let names = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(bases.lines().any(|base| expected(base) == names), "{names}");
    // A merge has two parents, so `^!` alone doesn't say what to compare it with.
    let out = run_line(&env, true, "diff y^!");
    assert!(!out.status.success() && said(&out).contains("y^-"), "{}", said(&out));
}

/// `ls-tree` is for scripts, so it prints exactly what Git prints.
#[test]
fn ls_tree_prints_what_git_prints() {
    require_git!();
    let env = objects_env();
    let head = env.git(&["rev-parse", "HEAD"]);
    env.steps(&["../link=a"]);
    let link = env.git(&["hash-object", "-w", "../link"]);
    let submodule = format!("160000,{},sub", head.trim());
    env.git(&["update-index", "--add", "--cacheinfo", &submodule]);
    env.git(&["update-index", "--add", "--cacheinfo", &format!("120000,{},link", link.trim())]);
    env.steps(&["update-index --chmod=+x a", "commit -qm more", "tag -a v2 -m v2"]);
    let tree = env.git(&["rev-parse", "HEAD:d"]);
    let mut lines: Vec<String> = Vec::new();
    let mut add = |more: &[&str]| lines.extend(more.iter().map(|line| format!("ls-tree {line}")));
    add(&[
        "HEAD",
        "main",
        "v2",
        "light^{tree}",
        "HEAD~1",
        "HEAD:",
        "HEAD:d",
        "-r HEAD",
        "-r HEAD:d",
        "-l HEAD",
        "-rl HEAD",
    ]);
    add(&["-z HEAD", "-lz HEAD a sub", "-rtz HEAD d", "--long HEAD a", "--object-only HEAD", "--name-status HEAD"]);
    for options in ["", "-r", "-d", "-t", "-r -t", "-r -d", "-d -t", "-r -d -t"] {
        for paths in [
            "", "d", "d/", "d/x", "d/e", "d/e/", "d/e/z a", "d d/x", ".", "sub", "sub/", "link", "link/", "a/",
            "nothing",
        ] {
            add(&[&format!("{options} --name-only HEAD {paths}")]);
        }
    }
    for path in ["./a", "d/../a", "*x", ":(top)a", "-- d", "d -r", "HEAD", "\"with space\"", "d//x", "d\\x"] {
        add(&[&format!("--name-only HEAD {path}")]);
    }
    add(&[
        "--abbrev HEAD a sub",
        "--abbrev=10 HEAD a sub",
        "--abbrev=2 HEAD a",
        "--abbrev=0 HEAD a",
        "--abbrev=99 HEAD a",
    ]);
    add(&["--no-abbrev HEAD a", "--abbrev --no-abbrev HEAD a", "--abbrev=5 --object-only HEAD a"]);
    let all = "%(objectmode)|%(objecttype)|%(objectname)|%(objectsize)|%(objectsize:padded)|%(path)|%%|%x41";
    for format in [all, "%(path)%x00", "%(objectname)", "", "x", "%(zzz)", "%x4", "%q", "%", "%(path", "%xzz"] {
        add(&[&format!("--format={format} HEAD a d sub link")]);
        add(&[&format!("-z --abbrev=6 --format={format} HEAD a")]);
    }
    // What can't be combined, or isn't there.
    add(&["", "nothing", "HEAD:a", "--name-only --object-only HEAD", "-l --name-only HEAD", "-l --object-only HEAD"]);
    add(&[
        "--format=%(path) -l HEAD",
        "--format=%(path) --name-only HEAD",
        "--abbrev=x HEAD",
        "HEAD ../a",
        "HEAD \"\"",
    ]);
    add(&["HEAD :!a", "--name-only --name-status HEAD"]);
    lines.push(format!("ls-tree {}", tree.trim()));
    lines.push("-c core.quotePath=false ls-tree -r --name-only HEAD".into());
    lines.push("-c core.quotePath=false ls-tree --format=%(path) HEAD".into());
    lines.push("-c core.abbrev=12 ls-tree --abbrev HEAD a".into());
    // Names are relative to the folder.
    for line in [
        "HEAD",
        "HEAD:",
        "HEAD:d",
        "-r HEAD",
        "HEAD .",
        "HEAD ..",
        "HEAD ../d",
        "HEAD ../d/",
        "HEAD x e/z",
        "HEAD ../a",
    ] {
        lines.push(format!("@d ls-tree --name-only {line}"));
        lines.push(format!("@d ls-tree --name-only --full-name {line}"));
        lines.push(format!("@d ls-tree --name-only --full-tree {line}"));
    }
    for line in
        ["HEAD ../..", "-r HEAD ../..", "HEAD ..", "-t HEAD .", "HEAD ../x", "HEAD ../../..", "-r -t HEAD ../.."]
    {
        lines.push(format!("@d/e ls-tree --name-only {line}"));
    }
    // In a bare repository, and in one with a file name that has to be quoted.
    env.steps(&["clone -q --bare . ../o.git"]);
    lines.extend(["HEAD", "-r --name-only HEAD d", "HEAD ./a"].map(|line| format!("@../o.git ls-tree {line}")));
    let odd = ["\u{1}\u{7f}", "back\\slash", "line\nbreak", "quote\"name", "tab\tname"];
    let entries = odd.map(|name| format!("100644 blob {}\t{name}\0", link.trim())).concat();
    let made = run_with_stdin(&env, false, &["mktree", "-z"], &entries).success();
    let odd_tree = String::from_utf8_lossy(&made.get_output().stdout).trim().to_owned();
    for option in ["", "-z", "--name-only", "--format=%(path)"] {
        lines.push(format!("ls-tree {option} {odd_tree}"));
        lines.push(format!("-c core.quotePath=false ls-tree {option} {odd_tree}"));
    }
    in_parallel(&lines, |line| prints_something_else(&env, line));
}
