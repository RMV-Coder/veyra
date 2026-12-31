//! Options for the history: which commits, in which order, and how they are written.

use super::*;

/// Commits with everything that a format can get wrong: names from `.mailmap`, time zones, a subject over several lines, no
/// message at all, another encoding, notes, trailers, a merge, and refs of all kinds.
fn formats_env() -> Env {
    let env = Env::new();
    let commit = |message: &[u8], date: &str, author: (&str, &str)| {
        env.steps(&["add -A"]);
        let file = env.home.join("message");
        std::fs::write(&file, message).unwrap();
        let mut cmd =
            git_cmd(&env, &["commit", "-q", "--allow-empty", "--allow-empty-message", "--cleanup=verbatim", "-F"]);
        cmd.arg(&file).env("GIT_AUTHOR_DATE", date).env("GIT_COMMITTER_DATE", date);
        cmd.env("GIT_AUTHOR_NAME", author.0).env("GIT_AUTHOR_EMAIL", author.1);
        assert!(cmd.output().unwrap().status.success());
    };
    let (ann, zoe, bob) = (("Ann Lee", "ann@old.example"), ("Zoë Ünal", "zoe@example.com"), ("Bob", "bob@example.com"));
    env.steps(&["a=1"]);
    commit(b"Initial commit\n", "1700000000 +0800", ann);
    env.steps(&["a=2"]);
    let trailers = "A subject\nthat goes on\n  and on\n\nFirst paragraph\n\twith a tab\n\nSecond.  \n\nSigned-off-by: Ann Lee <ann@old.example>\nReviewed-by: Bob <bob@example.com>\n and more\nCo-authored-by: Zoë <zoe@example.com>\n";
    commit(trailers.as_bytes(), "1700003600 -0330", ann);
    env.steps(&["tag -a v1 -m one", "tag light", "switch -qc side", "b=1"]);
    commit(
        "side: ünïcode 漢字 and 🎉 in a long subject line that goes on for quite a while\n".as_bytes(),
        "1700007200 +0530",
        zoe,
    );
    env.steps(&["b=2"]);
    commit(b"From here\n\nFrom the start\n>From there\n", "1700010800 +0000", bob);
    env.steps(&["switch -q main", "a=3"]);
    commit(b"main 3\n", "1700014400 +0000", bob);
    let mut merge = git_cmd(&env, &["merge", "-q", "--no-ff", "side", "-m", "Merge branch 'side'"]);
    merge.env("GIT_AUTHOR_DATE", "1700018000 +0000").env("GIT_COMMITTER_DATE", "1700018000 +0000");
    assert!(merge.output().unwrap().status.success());
    env.steps(&["c=1"]);
    commit(b"", "1700021600 +0000", bob);
    env.steps(&["c=2"]);
    commit(b"\n\n  leading blanks\n\n\n\nbody after three blanks\n\n\n", "1700025200 +0000", bob);
    env.steps(&["config i18n.commitEncoding ISO-8859-1", "c=3"]);
    commit(b"Caf\xe9 latin\n\nbody \xfc\n", "1700028800 +0000", bob);
    env.steps(&["config --unset i18n.commitEncoding"]);
    env.write(".mailmap", "Ann New <ann@new.example> <ann@old.example>\n");
    commit(b"fix: the end [x] (y): a/b..c, d.\n\nTicket: 12\nnot a trailer\n", "1700032400 +0000", bob);
    env.steps(&["notes add -m note HEAD~1", "notes --ref=x add -m other HEAD~1"]);
    env.steps(&[
        "update-ref refs/remotes/origin/main HEAD~1",
        "symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main",
    ]);
    env.steps(&["branch other HEAD~1", "update-ref refs/other/y HEAD~2"]);
    without_examples(env)
}

/// Two branches with a commit that makes the same change in both, a merge of them, tags and a remote branch.
fn selection_env() -> Env {
    let env = Env::new();
    let mut time = 1_700_000_000;
    let mut commit = |files: &[&str], message: &str, author: &str| {
        env.steps(files);
        env.steps(&["add -A"]);
        time += 3600;
        let mut cmd = git_cmd(&env, &["commit", "-q", "--allow-empty", "-m", message]);
        cmd.env("GIT_AUTHOR_NAME", author).env("GIT_AUTHOR_EMAIL", format!("{author}@x.org"));
        cmd.env("GIT_AUTHOR_DATE", format!("{time} +0000")).env("GIT_COMMITTER_DATE", format!("{time} +0000"));
        assert!(cmd.output().unwrap().status.success(), "{message}");
    };
    commit(&["a=1\n2\n3\n4\n5", "b=1"], "base", "Test");
    commit(&["switch -qc side", "b=2"], "s1", "Zoe");
    commit(&["c=1"], "s2", "Test");
    commit(&["switch -q main", "a=0\n2\n3\n4\n5"], "m1\n\nBody One\nrefs #12", "Test");
    commit(&["b=2"], "s1", "Zoe");
    commit(&["a=0\n2\n3\n4\n6"], "m2", "Test");
    env.steps(&["tag light HEAD~1", "tag -a v1 -m v1 HEAD~2", "switch -qc both side"]);
    let mut merge = git_cmd(&env, &["merge", "-q", "main", "-m", "merge"]);
    merge.env("GIT_AUTHOR_DATE", "1700025200 +0000").env("GIT_COMMITTER_DATE", "1700025200 +0000");
    assert!(merge.output().unwrap().status.success());
    time = 1_700_028_800;
    let mut cmd = git_cmd(&env, &["commit", "-q", "--allow-empty", "-m", "after"]);
    cmd.env("GIT_AUTHOR_DATE", format!("{time} +0000")).env("GIT_COMMITTER_DATE", format!("{time} +0000"));
    assert!(cmd.output().unwrap().status.success());
    env.steps(&[
        "switch -q main",
        "update-ref refs/remotes/origin/x side",
        "symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/x",
    ]);
    env.steps(&["update-ref refs/other/y both"]);
    without_examples(env)
}

/// Merges of two and of three commits that share their parents, many of the same second, and a message that isn't UTF-8.
fn tangled_env() -> Env {
    let env = Env::new();
    // The minute, the parents, the message, and what changes in the files. (Without a text, the file goes.)
    type Commit = (u32, &'static [usize], &'static [u8], &'static [(&'static str, &'static str)]);
    let commits: [Commit; 9] = [
        (0, &[], b"base", &[("f1", "1"), ("f2", "0")]),
        (1, &[1], b"c2", &[("f1", "2"), ("f2", "")]),
        (1, &[2, 1], b"merge c3", &[]),
        (2, &[2], b"c4 \twith a tab", &[]),
        (3, &[3, 2], b"merge c5", &[("f2", "5")]),
        (4, &[2], b"c6 \ttab caf\xe9\nin two lines\n\nbody \xe9\n", &[]),
        (4, &[4], b"c7\n\n\tc\taf\xe9 \ta\tb\n", &[]),
        (5, &[6, 7, 5], b"merge c8", &[("f2", "0")]),
        (6, &[7, 5, 3], b"merge c9", &[]),
    ];
    let mut stream = Vec::new();
    for (n, (minute, parents, message, files)) in commits.iter().enumerate() {
        let who = if n % 3 == 1 { "Bob <bob@example.com>" } else { "Ann <ann@example.com>" };
        let time = 1_700_000_000 + 60 * minute;
        let branch = if n == 8 { "other" } else { "main" };
        stream.extend(format!("commit refs/heads/{branch}\nmark :{}\n", n + 1).bytes());
        stream.extend(format!("author {who} {time} +0000\ncommitter {who} {time} +0000\n").bytes());
        stream.extend(format!("data {}\n", message.len()).bytes().chain(message.iter().copied()).chain(*b"\n"));
        for (i, parent) in parents.iter().enumerate() {
            stream.extend(format!("{} :{parent}\n", if i == 0 { "from" } else { "merge" }).bytes());
        }
        for (file, text) in *files {
            let line = match text.len() {
                0 => format!("D {file}\n"),
                len => format!("M 100644 inline {file}\ndata {len}\n{text}\n"),
            };
            stream.extend(line.bytes());
        }
        stream.push(b'\n');
    }
    let file = env.home.join("stream");
    std::fs::write(&file, stream).unwrap();
    let input = std::fs::File::open(&file).unwrap();
    assert!(git_cmd(&env, &["fast-import", "--quiet"]).stdin(input).status().unwrap().success());
    env.steps(&["reset -q --hard", "tag light main^2", "tag -a v1 -m one main~2"]);
    without_examples(env)
}

/// Run each of `lines` with both, and say what they print differently, or where only one of them fails.
fn prints_like_git(env: &Env, lines: &[&str]) {
    in_parallel(lines, |line| {
        let [git, veyra] = [false, true].map(|veyra| {
            let out = run_line(env, veyra, line);
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            // After an error, only the exit code matters.
            (format!("succeeds: {}\n{}", out.status.success(), if out.status.success() { &text } else { "" }), out)
        });
        let found = different((*line).to_owned(), &veyra.0, &git.0);
        found
            .map(|text| format!("{text}\n  in full:\n{:?}\n{:?}\n  veyra says: {}", veyra.0, git.0, said(&veyra.1)))
            .into_iter()
            .collect()
    });
}

/// Which commits, and in which order.
const SELECTIONS: &[&str] = &[
    "--author=Zoe both",
    "--author=zoe both",
    "-i --author=zoe both",
    "--author=x.org both",
    "--author=^Zoe both",
    "--author=Zoe --author=Test both",
    "--committer=Zoe both",
    "--grep=m both",
    "--grep=m1 --grep=s2 both",
    "--grep=body both",
    "-i --grep=body both",
    "--grep=One$ both",
    "--grep=^refs both",
    "--all-match --grep=Body --grep=refs both",
    "--all-match --grep=Body --grep=s1 both",
    "--author=Zoe --grep=s2 both",
    "--invert-grep --grep=m both",
    "--invert-grep --all-match --grep=m1 --grep=s1 both",
    "--invert-grep --grep=m --author=Zoe both",
    "-E --grep=m1|s1 both",
    "--grep=m1|s1 both",
    "--grep=m1\\|s1 both",
    "-F --grep=#12 both",
    "--since=1700012000 both",
    "--until=1700012000 both",
    "--after=1700012000 --before=1700020000 both",
    "--merges both",
    "--no-merges both",
    "--min-parents=1 both",
    "--max-parents=0 both",
    "--merges --no-min-parents both",
    "--no-merges --no-max-parents both",
    "--no-min-parents --min-parents=2 both",
    "--first-parent both",
    "--first-parent --no-merges both",
    "--first-parent --topo-order --all",
    "--first-parent --date-order --all",
    "--first-parent --author-date-order --all",
    "--reverse both",
    "--reverse -n 2 both",
    "--skip=1 both",
    "--skip=1 -n 1 both",
    "--skip=100 both",
    "--skip=-1 -2 both",
    "--min-parents=-1 both",
    "--max-parents=-1 -2 both",
    "--merges --max-parents=-1 both",
    "--min-parents=3 --max-parents=1 both",
    "--branches",
    "--branches=si*",
    "--branches=side",
    "--tags",
    "--tags=v*",
    "--remotes",
    "--remotes=origin",
    "--remotes=orig*",
    "--glob=refs/other/*",
    "--glob=heads/s*",
    "--glob=heads",
    "--exclude=both --branches",
    "--exclude=refs/heads/both --all",
    "--all",
    "both --not main",
    "both --not main --not side",
    "--not main --not both",
    "--not main",
    "--branches --not main",
    "both ^main ^side",
    "--no-walk both main",
    "--no-walk=unsorted side main both",
    "--no-walk=sorted side main both",
    "--no-walk both~2..both",
    "main..both --no-walk",
    "both..main --no-walk",
    "main..both main --no-walk",
    "both^! --no-walk",
    "both^@ --no-walk",
    "main...side --no-walk",
    "--not main --not both --no-walk",
    "--no-walk --not main --not both",
    "--no-walk both^!",
    "--no-walk -3 both",
    "--no-walk --max-count=2 both",
    "-3 --no-walk both",
    "--no-walk --do-walk both",
    "--topo-order --no-walk=unsorted side main both",
    "--date-order --no-walk=unsorted side main both",
    "--left-only both",
    "--left-only main..both",
    "--left-only --no-walk both",
    "--cherry-pick --no-walk both main",
    "--no-walk --tags",
    "--date-order both",
    "--topo-order both",
    "--author-date-order both",
    "main...side",
    "--left-only main...side",
    "--right-only main...side",
    "--cherry-pick main...side",
    "--cherry main...side",
    "--cherry-pick --right-only main...side",
    "--ancestry-path side~1..both",
    "--ancestry-path=side main..both",
    "--ancestry-path v1..both",
    "both -- b",
    "--first-parent both -- b",
    "--reverse both -- a",
    "--skip=1 both -- a",
    "--max-count=0 both",
    "--max-count=-1 both",
    "-1 both",
    "-n1 both",
    "-n -1 both",
    "--max-count -1 -2 both",
    "--since=1700012000 -n 1 --reverse both",
    "both -- nosuch",
    "nosuch",
    "-g main",
    "-g both main",
];

#[test]
fn options_choose_the_commits_that_git_chooses() {
    require_git!();
    let env = selection_env();
    let lines: Vec<String> = SELECTIONS
        .iter()
        .map(|line| format!("log --format=%s {line}"))
        .chain(
            ["--left-right main...side", "--cherry-mark main...side", "--left-right --cherry-mark main...side"]
                .map(|line| format!("log --format=%m%s {line}")),
        )
        .chain(["", " -- b", " --no-merges", " --count", " -2"].map(|line| format!("rev-list both ^side~1{line}")))
        .collect();
    prints_like_git(&env, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    // The commits after the last ones: their order follows no rule, so they are compared as a set.
    for line in [
        "log --boundary --format=%m%s main..both",
        "log --boundary --format=%m%s main...side",
        "rev-list --boundary -2 both",
    ] {
        let [git, veyra] = [false, true].map(|veyra| {
            let out = String::from_utf8(run_line(&env, veyra, line).stdout).unwrap();
            let mut lines: Vec<_> = out.lines().map(str::to_owned).collect();
            lines.sort();
            lines
        });
        assert_eq!(veyra, git, "{line}");
    }
}

const PLACEHOLDERS: &[&str] = &[
    "%H %h %T %t %P %p",
    "%an|%aN|%ae|%aE|%al|%aL|%cn|%cN|%ce|%cE|%cl|%cL",
    "%ad|%aD|%at|%ai|%aI|%as|%cd|%cD|%ct|%ci|%cI|%cs",
    "%s",
    "%f",
    "%b",
    "%B",
    "%e",
    "%N",
    "%d",
    "%D",
    "%m",
    "%S",
    "%n%%%x41%x20x",
    "%G?",
    "%xzz %q %",
    "%+b",
    "%-b",
    "% b",
    "%+s%-n",
    "%(trailers)",
    "%(trailers:only)",
    "%(trailers:only,unfold)",
    "%(trailers:key=Reviewed-by)",
    "%(trailers:key=reviewed-by,valueonly)",
    "%(trailers:key=Signed-off-by,separator=%x2C )",
    "%(trailers:keyonly,only,separator=;)",
    "%(trailers:only,key_value_separator==)",
    "%(trailers:nosuch)",
    "%(decorate)",
    "%(decorate:prefix=<,suffix=>,separator=;,tag=T:,pointer=>)",
    "%(describe:tags)",
    "%<(20)%s|",
    "%<(20,trunc)%s|",
    "%<(20,ltrunc)%s|",
    "%<(20,mtrunc)%s|",
    "%>(20)%h|",
    "%><(20)%h|",
    "%h %>>(3)%s|",
    "%<|(12)%h%an|",
    "%<(3)%s|",
    "%<(0)%s|",
    "%<(16384)%h|",
    "%<(16385)%h|",
    "%<(99999999999)%h|",
    "%<|(16385)%h|",
    "%w(20,2,4)%B",
    "%w(20)%s%w()%n%b",
    "%C(red)%h%Creset %C(auto)%d %C(auto)%h",
    "%C(bold blue)x%C(reset)",
    "%C(always,green)x%C(always,reset)",
    "%Cgreen%h%Cblue%Cred",
    "%<(12)%C(red)%an%C(reset)|",
    "%>(12)%C(red)%an%C(reset)|",
    "%><(12)%C(red)%C(bold)%an%C(reset)|",
    "%an%>|(20)%C(red)%h|",
    "%>(4,trunc)%C(red)%an|",
    "%<(12)%C(auto)%h|",
    "%>(12)%C(red)%C(auto)%h|",
    "%<(12)%C(red)x%an|",
    "%<(12)%C(red)|",
    "%<(12)%C(red)%%|",
    "%<(12)%C(red)%q|",
    "%gd%gs",
];

#[test]
fn formats_write_what_git_writes() {
    require_git!();
    let env = formats_env();
    let mut lines: Vec<String> = Vec::new();
    for placeholder in PLACEHOLDERS {
        lines.push(format!("log \"--format={placeholder}\""));
        lines.push(format!("log --color=always \"--format=format:{placeholder}\""));
    }
    for name in [
        "oneline",
        "short",
        "medium",
        "full",
        "fuller",
        "raw",
        "reference",
        "email",
        "mboxrd",
        "o",
        "fulle",
        "EMAIL",
        "nosuch",
        "t",
    ] {
        for options in [
            "",
            " --color=always --decorate",
            " --abbrev-commit",
            " --notes",
            " --notes=x",
            " --no-notes",
            " --date=short",
        ] {
            lines.push(format!("log --pretty={name}{options}"));
        }
        lines.push(format!("rev-list --pretty={name} HEAD"));
        lines.push(format!("show -s --pretty={name} HEAD v1 side"));
    }
    prints_like_git(&env, &lines.iter().map(String::as_str).collect::<Vec<_>>());
}

/// An annotated tag comes before what it is for, with who made it as the format says, and its text as it is stored.
#[test]
fn tags_are_shown_in_every_format() {
    require_git!();
    let env = formats_env();
    env.steps(&["tag -a of-tag -m two v1", "tag -a of-file -m file HEAD:a", "tag -a of-tree -m tree HEAD^{tree}"]);
    let head = env.git(&["rev-parse", "HEAD"]);
    let tagger = "tagger J\u{fc}rg <t@e> 1700000000 +0130\n";
    for (name, rest) in [
        ("no-text", tagger.to_owned()),
        ("empty", format!("{tagger}\n")),
        ("no-tagger", "\nold\n".into()),
        ("no-end", format!("{tagger}\nno end")),
        ("spaces", format!("{tagger}\n\n\nsub  \n\n\n\tbody\n\n\n")),
        ("quoted", "tagger A. B (c) <t@e> 1700000000 +0000\n\nx\n".into()),
    ] {
        let file = env.home.join("tag");
        std::fs::write(&file, format!("object {}\ntype commit\ntag {name}\n{rest}", head.trim())).unwrap();
        let id = env.git(&["hash-object", "-t", "tag", "-w", "--literally", file.to_str().unwrap()]);
        env.git(&["update-ref", &format!("refs/tags/{name}"), id.trim()]);
    }
    let formats = [
        "",
        "--oneline",
        "--pretty=oneline",
        "--pretty=short",
        "--pretty=full",
        "--pretty=fuller",
        "--pretty=raw",
        "--pretty=email",
        "--pretty=mboxrd",
        "--pretty=reference",
        "--format=%h",
        "--format=format:%h",
        "--format=",
        "--date=iso",
        "--pretty=fuller --date=format:%Y",
        "--pretty=email --date=iso",
        "--color=always",
        "--color=always --oneline",
        "--mailmap",
    ];
    let objects = [
        "v1",
        "of-tag",
        "of-file",
        "of-tree",
        "HEAD v1",
        "HEAD of-file of-tree v1 v1",
        "HEAD:a of-tag HEAD",
        "no-text empty no-tagger",
        "no-end HEAD~1",
        "spaces of-file",
        "quoted",
        "v1^{tag} v1^{}",
        "HEAD~1..HEAD",
    ];
    let mut lines: Vec<String> =
        formats.iter().flat_map(|format| objects.map(|objects| format!("show -s {format} {objects}"))).collect();
    lines.extend(["show v1", "show --stat of-tag", "show --oneline v1 -- a"].map(String::from));
    prints_like_git(&env, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    // Not compared with Git: 2.55 also shows a commit that changes nothing in the paths, which 2.56 calls a mistake.
    let only_tag = env.ok(&["show", "v1", "--", "nosuch"]);
    assert!(only_tag.starts_with("tag v1\n") && !only_tag.contains("commit "), "{only_tag}");
}

/// Upper and lower case don't count when a line of `.mailmap` is looked for, but only a line with a new address changes one.
#[test]
fn names_are_looked_up_as_in_git() {
    require_git!();
    let env = Env::new();
    for (name, email) in [
        ("Ann", "ann@old.example"),
        ("ANN", "Ann@Old.Example"),
        ("bob", "BOB@X"),
        ("Carl", "carl@x"),
        ("cARL", "CARL@X"),
        ("Other", "carl@x"),
        ("Dora", "DORA@x"),
        ("Eve", "eve@x"),
        ("Eve B", "EVE@x"),
        ("Fay", "fay@x"),
        ("Gus", "gus@x"),
        ("Nobody", "nobody@x"),
    ] {
        let (name, email) = (format!("user.name={name}"), format!("user.email={email}"));
        env.git(&["-c", &name, "-c", &email, "commit", "-q", "--allow-empty", "-m", "one"]);
    }
    env.write(
        ".mailmap",
        "Proper Ann <ANN@OLD.example>\n<bob@new> <Bob@x>\nCarl C <carl@new> CARL <carl@X>\n\
         New Dora <DORA@X> dora <Dora@x>\n<eve@new> EVE <eve@x>\nCarl D <carl@newer> Carl <carl@x>\n\
         New Fay <fay@x>\n<fay@new> <fay@x>\n<gus@new> Gus <gus@x>\nNew Gus <gus@x>\n",
    );
    prints_like_git(
        &env,
        &[
            "log --format=%an|%ae|%aN|%aE|%cN|%cE",
            "log",
            "log --author=Proper --format=%aE",
            "log --author=@Old --format=%aE",
            "log --author=eve@new --format=%aN",
            "log --committer=CARL@X --format=%cN",
        ],
    );
}

#[test]
fn dates_are_written_as_in_git() {
    require_git!();
    let env = formats_env();
    let names = [
        "default",
        "short",
        "iso",
        "iso8601",
        "iso-strict",
        "rfc",
        "rfc2822",
        "unix",
        "raw",
        "relative",
        "human",
        "format:%Y/%m/%d %H:%M:%S %z %a %b %j %%",
        "nosuch",
    ];
    let mut lines: Vec<String> = Vec::new();
    for name in names {
        lines.push(format!("log \"--date={name}\" --format=%ad|%cd"));
        lines.push(format!("log -3 \"--date={name}-local\" --format=%ad"));
    }
    prints_like_git(&env, &lines.iter().map(String::as_str).collect::<Vec<_>>());
}

/// What stands between commits, and between a commit and its diffstat. What settings change. What isn't Git's business: `show`
/// of tags.
#[test]
fn the_layout_is_gits() {
    require_git!();
    let env = formats_env();
    prints_like_git(
        &env,
        &[
            "log --oneline -3",
            "log --format=format:%s -3",
            "log --format=tformat:%s -3",
            "log --stat -2",
            "log --stat --oneline -3",
            "log --stat --color=always -3",
            "log --stat --color=always --oneline HEAD~2",
            "log --stat --format=%s -3",
            "log --stat --format=format:%s -3",
            "log --stat --format= -3",
            "log --decorate -3",
            "log --decorate=full --oneline",
            "log --decorate=no --oneline",
            "log --decorate=nosuch",
            "log --no-decorate --oneline",
            "log --decorate --oneline --decorate-refs=refs/tags",
            "log --decorate --oneline --decorate-refs-exclude=refs/tags/*",
            "log --abbrev-commit -1",
            "log --abbrev-commit --abbrev=10 -1",
            "log --no-abbrev-commit --oneline -1",
            "log --no-abbrev --oneline -1",
            "log --oneline --format=%s -1",
            "log --format=%s --oneline -1",
            "log --pretty -1",
            "log --pretty= -1",
            "log --format=%an --author=Ann",
            "log --author=New --format=%an",
            "log --no-mailmap -1 light",
            "-c format.pretty=%s log -2",
            "-c format.pretty=nosuch log -1",
            "-c format.pretty=%s rev-list -1 HEAD",
            "-c pretty.mine=%h log --pretty=mine -2",
            "-c pretty.a=b -c pretty.b=a log --pretty=a",
            "-c log.date=short log -1",
            "-c log.date=nosuch log -1",
            "-c log.date=short rev-list --pretty -1 HEAD",
            "-c log.decorate=short log --oneline -3",
            "-c log.decorate=nosuch log --oneline -3",
            "-c log.abbrevCommit=true log -1",
            "-c core.abbrev=10 log --oneline -1",
            "-c log.mailmap=false log -1 light",
            "-c log.excludeDecoration=refs/tags/* log --decorate --oneline",
            "show -s",
            "show -s --format=%H",
            "show -s --oneline HEAD side",
            "show -s --format=format:%s HEAD side",
            "show -s v1",
            "show -s --format=%s v1",
            "show --no-patch side",
            "show --stat --format=%h HEAD~1",
            "show --format=%s HEAD:a",
            "show -s --format=%s side~1..side",
            "log --no-abbrev-commit --oneline -1",
            "log --oneline --no-abbrev-commit -1",
            "log --oneline --no-abbrev-commit --abbrev-commit -1",
            "log --no-abbrev --oneline -1",
            "log --abbrev=10 --oneline -1",
            "log --abbrev --oneline -1",
            "log --abbrev=0 --oneline -1",
            "log --abbrev=1 --oneline -1",
            "log --abbrev=-1 --oneline -1",
            "log HEAD:a",
            "log --max-age=1700020000 --format=%s",
            "log --min-age=1700010000 --format=%s",
            "-c log.mailmap=false log --author=New --format=%an",
            "log --no-mailmap --author=old.example --format=%an",
            "log --author=old.example --format=%an",
            "log --no-notes --format=[%N] -2",
            "log --notes=x --format=[%N] -3",
            "log --notes=nosuch --format=[%N] -2",
            "log --pretty=email --notes --stat -2 HEAD~1",
            "log --pretty=email --stat -2",
            "log --pretty=reference --stat -2",
        ],
    );
}

/// `text` without the spaces that Git puts at the ends of lines without text.
fn lanes(text: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(text);
    text.split('\n').map(|line| line.trim_end().to_owned()).collect()
}

/// A graph with the formats, signs and limits of `log`. (Where more than two lanes meet, Veyra draws them its own way.)
#[test]
fn a_graph_has_the_same_text_as_gits() {
    require_git!();
    let env = selection_env();
    let formats = [
        "--pretty=medium",
        "--pretty=short",
        "--pretty=full --abbrev-commit",
        "--pretty=raw",
        "--pretty=email",
        "--pretty=oneline",
        "--pretty=reference",
        "--oneline",
        "--oneline --no-abbrev-commit",
        "--pretty=format:%h:%s",
        "--pretty=format:%h%n%s",
        "--pretty=tformat:%h%n%s",
        "--format=%h%n%n%b|",
        "--format=%b",
        "--format=",
        "--pretty=format:",
        "--color=always --pretty=format:%h",
    ];
    let mut lines: Vec<String> = Vec::new();
    for format in formats {
        let revisions = ["main", "-2 main", "-1 main", "main~2", "-2 both", "both ^main", "--boundary main~2..main"];
        lines.extend(revisions.map(|revisions| format!("log --graph {format} {revisions}")));
        lines.push(format!("rev-list --graph {format} main"));
    }
    let signs = ["", "--left-right", "--cherry-mark", "--cherry-mark --left-right", "--cherry", "--boundary"];
    for sign in signs {
        for command in
            ["log --graph --oneline", "log --graph --format=%m%s", "log --graph --pretty=short", "rev-list --graph"]
        {
            lines.extend(
                ["main~2..main", "main~1...main", "side..main"].map(|range| format!("{command} {sign} {range}")),
            );
        }
    }
    in_parallel(&lines, |line| {
        let [git, veyra] = [false, true].map(|veyra| run_line(&env, veyra, line));
        let is_same = match line.contains("--color") {
            // The lanes have other colours, but the ends of the lines have to be the same.
            true => git.stdout.ends_with(b"\n") == veyra.stdout.ends_with(b"\n"),
            false => lanes(&git.stdout) == lanes(&veyra.stdout),
        };
        let text = || format!("{line}\n  veyra: {:?}\n  git:   {:?}", lanes(&veyra.stdout), lanes(&git.stdout));
        (!is_same || git.status.success() != veyra.status.success()).then(text).into_iter().collect()
    });
    // A merge looks like one, also if the limit leaves out what it brings.
    assert_eq!(env.ok(&["log", "--graph", "--format=%s", "-3", "both"]), "* after\n*   merge\n|\\\n| * m2\n");
}

/// `color.diff`, `color.ui` and, only in Veyra, `NO_COLOR` and `CLICOLOR_FORCE`.
#[test]
fn settings_decide_about_colours() {
    require_git!();
    let env = selection_env();
    let mut lines = Vec::new();
    let settings = [
        "color.ui=always",
        "color.ui=never",
        "color.ui=auto",
        "color.ui=true",
        "color.ui=false",
        "color.diff=always",
        "color.diff=always -c color.ui=never",
        "color.diff=never -c color.ui=always",
    ];
    for setting in settings {
        for command in [
            "log --oneline -1",
            "log -1 --format=%C(auto)%h%C(red)x",
            "log --no-color --oneline -1",
            "log --color=never --oneline -1",
            "show -s",
            "reflog -1",
            "rev-list --pretty -1 HEAD",
        ] {
            lines.push(format!("-c {setting} {command}"));
        }
    }
    prints_the_same_bytes(&env, &lines);
    for (settings, args, has_colours) in [
        (&["CLICOLOR_FORCE"][..], &["log", "--oneline", "-1"][..], true),
        (&["CLICOLOR_FORCE", "NO_COLOR"], &["log", "--oneline", "-1"], false),
        (&["CLICOLOR_FORCE"], &["-c", "color.ui=false", "log", "--oneline", "-1"], false),
        (&["CLICOLOR_FORCE"], &["log", "--oneline", "-1", "--no-color"], false),
        (&["NO_COLOR"], &["log", "--oneline", "-1", "--color=always"], true),
        (&[], &["log", "--oneline", "-1"], false),
    ] {
        let mut cmd = env.veyra(args);
        // (The other tests want no colours.)
        cmd.env_remove("NO_COLOR").envs(settings.iter().map(|name| (name, "1")));
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{args:?}");
        assert_eq!(out.stdout.contains(&0x1b), has_colours, "{settings:?} {args:?}");
    }
}

/// Everything that `--json` prints is one document.
#[test]
fn json_is_one_document() {
    require_git!();
    let env = formats_env();
    let read = |line: &str| -> serde_json::Value {
        let args = arguments(line);
        serde_json::from_str(&env.ok(&args.iter().map(String::as_str).collect::<Vec<_>>())).expect(line)
    };
    for line in
        ["log --json", "log --graph --json", "show --json", "show --json --stat side~1..side", "show --json HEAD side"]
    {
        let ids: Vec<String> =
            read(line).as_array().unwrap().iter().map(|item| item["id"].as_str().unwrap().to_owned()).collect();
        let git = line.replace(" --json", " --format=%H").replace(" --graph", " --topo-order").replace(" --stat", "");
        let git = if git.starts_with("show") { format!("{git} -s") } else { git };
        let git = env.git(&git.split(' ').collect::<Vec<_>>());
        assert_eq!(ids, git.lines().collect::<Vec<_>>(), "{line}");
    }
    let log = read("log --json -1 HEAD~1");
    assert_eq!((&log[0]["summary"], &log[0]["message"]), (&"Café latin".into(), &"Café latin\n\nbody ü\n".into()));
    for line in ["reflog --json", "log -g --json --stat"] {
        let entries = read(line);
        let git = env.git(&["reflog", "--format=%H %gD %gs"]);
        let found = entries.as_array().unwrap().iter().map(|item| {
            let part = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
            format!("{} {} {}", part(&item["id"]), part(&item["reflog"]["selector"]), part(&item["reflog"]["message"]))
        });
        assert_eq!(found.collect::<Vec<_>>(), git.lines().map(str::trim_end).collect::<Vec<_>>(), "{line}");
        assert_eq!(entries[0]["stat"].is_object(), line.contains("--stat"), "{line}");
    }
    assert_eq!(read("reflog list --json"), serde_json::json!(env.git(&["reflog", "list"]).lines().collect::<Vec<_>>()));
    env.veyra(&["rev-list", "--json", "HEAD"]).assert().code(1).stdout("");
    env.veyra(&["show", "--json", "HEAD:a"]).assert().code(1).stdout("");
}

/// Where `--show-signature` writes what the check says, and what if nobody can check.
#[test]
fn signatures_are_shown_where_git_shows_them() {
    require_git!();
    let env = Env::new();
    if !setup_ssh_signing(&env) {
        eprintln!("skipping: ssh-keygen not available");
        return;
    }
    env.steps(&["a=1", "add .", "commit -qm one", "a=2", "commit -qaS -m two", "a=3", "commit -qaS -m three"]);
    // (Nobody in it has the key. What `ssh-keygen` says about a file that isn't there is its own text.)
    std::fs::write(env.home.join("nobody"), "").unwrap();
    let nobody =
        format!("-c gpg.ssh.allowedSignersFile={} ", env.home.join("nobody").to_str().unwrap().replace('\\', "/"));
    let formats = ["medium", "oneline", "raw", "email", "reference", "%h", "format:%s", "format:", "tformat:"];
    let mut lines: Vec<String> = Vec::new();
    for setting in ["", &nobody] {
        lines.extend(formats.map(|format| format!("{setting}log --show-signature --pretty={format}")));
        lines.extend(
            [
                "log -g --show-signature",
                "log -g --oneline --show-signature",
                "log --oneline --show-signature",
                "show -s --show-signature --format=%h",
                "rev-list --show-signature --pretty HEAD",
                "-c log.showSignature=true log --format=%h",
                "-c log.showSignature=true log --no-show-signature --format=%h",
                "-c log.showSignature=true rev-list --pretty=email HEAD",
            ]
            .map(|line| format!("{setting}{line}")),
        );
    }
    prints_the_same_bytes(&env, &lines);
}

/// A commit can say that its text has another encoding than UTF-8. What makes a new commit of it must not lose a character.
#[test]
fn commits_in_other_encodings_keep_their_text() {
    require_git!();
    let env = Env::new();
    env.steps(&["a=1", "add .", "commit -qm base", "a=2"]);
    let file = env.home.join("message");
    std::fs::write(&file, b"Caf\xe9\n\nbody \xfc\n").unwrap();
    let mut cmd = git_cmd(&env, &["-c", "i18n.commitEncoding=ISO-8859-1", "commit", "-qaF"]);
    assert!(cmd.arg(&file).output().unwrap().status.success());
    env.steps(&["branch old", "switch -qc other main~1", "b=1", "add .", "commit -qm other"]);
    let text = |env: &Env| env.git(&["log", "-1", "--format=%s|%b"]).trim().to_owned();
    for line in [
        "cherry-pick old",
        "cherry-pick -x old",
        "rebase other",
        "commit --amend --no-edit --allow-empty",
        "commit --amend --allow-empty",
        "revert --no-edit old",
    ] {
        let [git, veyra] = [false, true].map(|veyra| {
            let env = env.copy_all();
            env.steps(&[if line.contains("cherry-pick") { "switch -q other" } else { "switch -q old" }]);
            let out = run_line(&env, veyra, line);
            assert!(out.status.success(), "{line}: {}", said(&out));
            text(&env)
        });
        assert_eq!(veyra, git, "{line}");
        assert!(git.contains("Café"), "{line}: {git}");
    }
}

/// `%S` and `--source`: the name on the command line that led to a commit.
#[test]
fn a_commit_has_the_name_that_led_to_it() {
    require_git!();
    let env = selection_env();
    let names = [
        "",
        "both",
        "main both",
        "both main",
        "main side",
        "side main",
        "main~1 main",
        "main ^side",
        "side..main",
        "side..",
        "..side",
        "main...side",
        "both^!",
        "both^@",
        "both^-1",
        "@",
        "v1 light",
        "--all",
        "HEAD --all",
        "--all HEAD",
        "--branches",
        "--tags",
        "--remotes",
        "--glob=heads/s*",
        "--exclude=main --branches",
        "main --not side",
        "--not side --not main",
        "main -- b",
        "--first-parent both main",
        "--reverse both main",
        "--topo-order main side",
        "--no-walk main side",
        "--no-walk --tags",
        "-2 both main",
        "--boundary side..main",
        "--graph main~1",
    ];
    let mut lines: Vec<String> = names.iter().map(|names| format!("log --format=%S|%s {names}")).collect();
    lines.extend(
        ["log --source --oneline both main", "log --source -1", "log -g --format=%S|%s -2 main"].map(String::from),
    );
    lines.extend(
        ["main side", "both", "side~1..side", "both^@", "main side..main", ""]
            .map(|names| format!("show -s --format=%S|%s {names}")),
    );
    prints_like_git(&env, &lines.iter().map(String::as_str).collect::<Vec<_>>());
}

#[test]
fn rev_list_prints_what_git_prints() {
    require_git!();
    let env = selection_env();
    prints_like_git(
        &env,
        &[
            "rev-list HEAD",
            "rev-list",
            "rev-list --count HEAD",
            "rev-list --count both ^main",
            "rev-list --all --count",
            "rev-list -n 1 HEAD",
            "rev-list -1 HEAD",
            "rev-list --max-count=2 HEAD",
            "rev-list --left-right --count main...side",
            "rev-list --left-right main...side",
            "rev-list --count main...side",
            "rev-list --count --cherry-pick main...side",
            "rev-list --count --cherry-mark main...side",
            "rev-list --count --left-right --cherry-mark main...side",
            "rev-list --cherry-mark main...side",
            "rev-list --objects HEAD",
            "rev-list --objects -1 HEAD",
            "rev-list --objects main..both",
            "rev-list --objects --all --count",
            "rev-list --objects v1",
            "rev-list --objects v1 --not v1~1",
            "rev-list --objects main -- a",
            "rev-list --objects --no-object-names -1 HEAD",
            "rev-list --parents both",
            "rev-list --children main",
            "rev-list --parents --children main",
            "rev-list --timestamp -2 HEAD",
            "rev-list --timestamp --left-right main...side",
            "rev-list --timestamp --format=%s -1 HEAD",
            "rev-list --abbrev-commit -2 HEAD",
            "rev-list --oneline -2 HEAD",
            "rev-list --pretty -1 HEAD",
            "rev-list --format=%s -2 HEAD",
            "rev-list --format=format:%s -2 HEAD",
            "rev-list --format= -2 HEAD",
            "rev-list --no-commit-header --format=%s -2 HEAD",
            "rev-list --header -2 HEAD",
            "rev-list --reverse HEAD",
            "rev-list --quiet HEAD",
            "rev-list --quiet nosuch",
            "rev-list --quiet --count HEAD",
            "rev-list nosuch",
            "rev-list HEAD -- b",
            "rev-list -- b",
            "rev-list --count HEAD -- b",
            "rev-list --branches=nosuch",
            "rev-list --tags --no-walk",
            "rev-list -g main",
            "rev-list --decorate HEAD",
            "rev-list HEAD:a",
            "rev-list --max-age=1700012000 both",
            "rev-list --min-age=1700012000 both",
            "rev-list --notes --pretty -1 HEAD",
            "rev-list --mailmap HEAD",
            "rev-list --source HEAD",
            "rev-list --decorate-refs=refs/tags HEAD",
            "rev-list --format=%d --all",
            "rev-list --format=%S|%N -1 HEAD",
            "rev-list --author=Zoe both",
            "rev-list HEAD^{tree}",
            "rev-list HEAD:a side",
            "rev-list HEAD:nosuch",
            "rev-list --objects HEAD:a",
            "rev-list --objects HEAD^{tree}",
            "rev-list --objects HEAD:a side",
            "rev-list --objects -1 HEAD ^HEAD:a",
            "rev-list --objects --count HEAD^{tree}",
            "rev-list -g",
            "rev-list -g light",
            "rev-list -g --count HEAD",
            "rev-list -g --all --count",
            "rev-list -g --parents -2 HEAD",
            "rev-list -g --pretty -1 HEAD",
            "rev-list -g --pretty=email -1 HEAD",
            "rev-list -g --oneline -2 main",
            "rev-list -g --format=%gd|%s -1 HEAD",
        ],
    );
}

#[test]
fn rev_list_reads_revisions_from_its_input() {
    require_git!();
    let env = selection_env();
    for input in [
        "main\n--not\nmain~1\n",
        "^side\nmain\n--\na\n",
        "\nmain\n",
        "main\n\nside\n",
        "--all\n",
        "--count\nmain\n",
        "nosuch\n",
        "--glob=heads/s*\n",
        "",
    ] {
        let [git, veyra] = [false, true].map(|veyra| {
            let mut child = tool(&env, veyra, &["rev-list", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), input.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap())
        });
        assert_eq!(veyra, git, "{input:?}");
    }
}

#[test]
fn reflog_prints_what_git_prints() {
    require_git!();
    let env = selection_env();
    prints_like_git(
        &env,
        &[
            "reflog",
            "reflog show",
            "reflog main",
            "reflog show main",
            "reflog -2",
            "reflog -n 1 main",
            "reflog --format=%gd|%gD|%gs|%gn|%ge|%h main",
            "reflog --date=iso -2 main",
            "reflog main@{1}",
            "reflog main@{0} side",
            "reflog HEAD main -3",
            "reflog --pretty=medium -2 main",
            "reflog --all",
            "reflog list",
            "reflog exists refs/heads/main",
            "reflog exists main",
            "reflog exists refs/heads/nosuch",
            "reflog nosuch",
            "reflog light",
            "reflog origin/x",
            "reflog --stat -1 main",
            "reflog -- b",
            "reflog main -- b",
            "reflog --reverse main",
            "reflog --skip=1 main",
            "reflog --author=Zoe main",
            "reflog --no-abbrev -1",
            "reflog --decorate -1",
            "reflog main..both",
            "log -g -1 main",
            "log -g --oneline -2 --date=iso main",
            "reflog heads/main",
            "reflog refs/heads/main",
            "reflog @",
            "reflog @{1}",
            "reflog refs/remotes/origin/x",
            "reflog remotes/origin/x",
            "reflog main~1",
            "reflog v1",
            "reflog --all -3 --format=%gd|%gD",
            "reflog origin/x --format=%gd|%gD",
            "reflog remotes/origin/x --format=%gd|%gD",
            "reflog refs/heads/main -1 --format=%gd|%gD",
            "reflog heads/main -1 --format=%gd|%gD",
            "reflog @{0} -1 --format=%gd|%gD",
            "reflog -1 --format=%S",
            "reflog --pretty=reference -2",
            "reflog --pretty=email -1",
        ],
    );
    // Veyra needs the reflog, so it deletes nothing in it.
    for line in ["reflog expire --all", "reflog delete HEAD@{0}"] {
        assert!(!run_line(&env, true, line).status.success(), "{line}");
    }
}

/// The parents and children that aren't shown, what is right behind a range, and which revision led there.
#[test]
fn what_is_next_to_the_chosen_commits() {
    require_git!();
    let env = tangled_env();
    let mut lines = Vec::new();
    for option in ["--parents", "--children", "--boundary", "--boundary --parents", "--boundary --children"] {
        for range in [
            "main",
            "--all",
            "-1 main",
            "--skip=1 -2 main",
            "--reverse -3 --all",
            "main^!",
            "main~1..main",
            "main~2..main",
            "main...other",
            "main --not light",
            "--topo-order --all",
            "--date-order main~1..other",
            "--first-parent main~1..main",
            "--first-parent main -- f2",
            "--author=Bob --all",
            "--merges --all",
            "--since=1700000060 main",
            "--no-walk main main~1",
            "--all -- f1",
            "main -- f2",
            "main~1..main -- f2",
            "main~2..main -- f2",
        ] {
            lines.push(format!("rev-list {option} {range}"));
        }
    }
    for range in [
        "main^!",
        "main^-",
        "main~1..main",
        "@~1..",
        "main ^main~1",
        "main ^main~1^!",
        "main ^main^@",
        "main --not main~1",
        "main --not --tags",
        "main --not --glob=tags/l*",
        "main...other",
        "other --not main other~1",
        "--first-parent --not main~1 --not main",
    ] {
        lines.push(format!("log --boundary --format=%m%S|%s {range}"));
    }
    for range in ["-1 main~2..main", "-1 main~1..main", "--reverse -2 main~1..main", "--author=Ann main~2..main"] {
        lines.extend(["", " -- f2"].map(|paths| format!("rev-list --objects {range}{paths}")));
    }
    lines.extend(
        [
            "log --stat --first-parent --format=%s main",
            "log --stat --first-parent --merges --format=%s main -- f2",
            "log --stat --format=%s main",
            "log --ancestry-path main",
            "rev-list --ancestry-path --all",
            "log --ancestry-path --format=%s main~2..main",
            "log --ancestry-path --format=%s main~2..main -- f2",
            "log --ancestry-path --format=%s main~3..main -- f1",
            "log --ancestry-path --format=%s main~3..main -- f2",
            "log --ancestry-path --format=%s light..other -- f2",
            "log --ancestry-path=light --format=%s --all -- f2",
            "log --ancestry-path --no-walk --format=%s main",
            "log --first-parent --topo-order --format=%s --all",
            "log --first-parent --date-order --format=%s --all",
            "log --first-parent --author-date-order --format=%s --all -- f2",
            "rev-list --count --boundary main~2..main",
            "rev-list --count --boundary --left-right main...other",
            "rev-list --count --boundary --cherry-mark main...other",
            "rev-list --count --boundary --cherry-mark --left-right main...other",
            "rev-list --count --boundary --left-right other...main",
            "rev-list --count --boundary --left-right --first-parent other...main",
            "rev-list --count --boundary --left-right -n 1 main...other",
            "rev-list --count --boundary --left-right -n 1 other...main",
            "rev-list --count --boundary --left-right main...main~1",
            "rev-list --count --boundary --left-right main~1...main",
            "rev-list --count --boundary --left-right main~1..main",
        ]
        .map(str::to_owned),
    );
    prints_like_git(&env, &lines.iter().map(String::as_str).collect::<Vec<_>>());
}

/// Git counts the bytes of a text that isn't UTF-8, and never cuts it.
#[test]
fn text_that_is_not_utf_8_is_written_as_git_writes_it() {
    require_git!();
    let env = tangled_env();
    let formats = ["%<(20,trunc)%s|", "%<(20,ltrunc)%s|", "%<(8,mtrunc)%s|", "%<(40)%s|", "%>(40)%s|", "%><(41)%s|"];
    let mut lines: Vec<String> = formats.iter().map(|format| format!("log --format={format} main")).collect();
    let formats = ["%an%<|(40)%s|", "%s%<|(40)%an|", "%<(40)%C(red)%s%C(reset)|", "%w(12,1,2)%s", "%s%n%b", "%f"];
    lines.extend(formats.iter().map(|format| format!("log --color=always --format={format} main")));
    let formats = ["oneline", "short", "medium", "full", "fuller", "raw", "email", "mboxrd", "reference"];
    for format in formats {
        lines.extend(["log", "rev-list"].map(|command| format!("{command} --pretty={format} main")));
    }
    prints_the_same_bytes(&env, &lines);
    // A commit with another encoding is searched as it is read, and one that the output's encoding can't express stays as it is.
    let env = formats_env();
    let mut lines: Vec<String> =
        ["--grep=Café", "--invert-grep --grep=Café", "--grep=^body.ü", "-i --grep=CAFÉ", "--author=Zoë"]
            .map(|option| format!("log --format=%h {option}"))
            .into();
    if cfg!(not(target_os = "macos")) {
        for format in ["%s", "%an %s%n%b", "oneline", "reference", "medium", "email", "%an", "raw"] {
            for encoding in ["ISO-8859-1", "latin1", "ISO-8859-15", "US-ASCII", "utf8", "none", "nosuch"] {
                lines.push(format!("-c i18n.logOutputEncoding={encoding} log --pretty={format}"));
            }
        }
    }
    prints_the_same_bytes(&env, &lines);
}

/// The same as `prints_like_git`, also for text that isn't UTF-8.
fn prints_the_same_bytes(env: &Env, lines: &[String]) {
    in_parallel(lines, |line| {
        let [git, veyra] = [false, true].map(|veyra| run_line(env, veyra, line).stdout);
        let wrong = git != veyra;
        let text = || format!("{line}\n  veyra: {}\n  git:   {}", veyra.escape_ascii(), git.escape_ascii());
        wrong.then(text).into_iter().collect()
    });
}

/// With colours, the output shows where something is that was searched for, but not in formats for one line or for mail headers.
#[test]
fn what_was_searched_for_has_a_colour() {
    require_git!();
    let env = tangled_env();
    let mut lines = Vec::new();
    for options in [
        "--grep=c",
        "--grep=t --grep=tab",
        "--grep=^c",
        "--grep=^tab",
        "--grep=b*",
        "--grep=e.",
        "-E --grep=(w|g)+",
        "-F --grep=.",
        "-i --grep=MERGE",
        "--all-match --grep=body --grep=c6",
        "--invert-grep --grep=c",
        "--author=Bob",
        "--author=^Ann --grep=e",
        "--author=example.com>$",
        "--committer=Ann --pretty=full",
        "--committer=Bob --author=B --pretty=fuller",
        "--grep=c --author=Ann --pretty=raw",
        "--grep=c --pretty=short",
        "--grep=c --pretty=email",
        "--grep=body --pretty=email",
        "--grep=c --oneline",
        "--grep=c --pretty=reference",
        "--grep=c --format=%s%n%b",
        "--grep=nosuch",
    ] {
        lines.push(format!("log --color=always {options} main"));
        lines.push(format!("log {options} main"));
    }
    // On other systems, Git uses their library for patterns. Those find little in a line that isn't UTF-8, and not all the same.
    if cfg!(windows) {
        lines.extend(["--grep=f.", "-E --grep=(t|a)+"].map(|options| format!("log --color=always {options} main")));
    }
    lines.extend(
        [
            "rev-list --color=always --pretty --grep=c main",
            "log -g --color=always --grep=c main",
            "-c color.grep.match=blue log --color=always --grep=c main",
            "-c color.grep.matchSelected=green log --color=always --grep=c main",
        ]
        .map(str::to_owned),
    );
    prints_the_same_bytes(&env, &lines);
}

/// `--grep` also finds notes, if they are shown.
#[test]
fn what_notes_say_is_found_if_they_are_shown() {
    require_git!();
    let env = formats_env();
    let options = [
        "",
        "--no-notes",
        "--notes",
        "--notes=x",
        "--oneline",
        "--oneline --notes",
        "--pretty=medium",
        "--pretty=reference --notes",
        "--format=%h",
        "--format=%h --notes",
        "--format=%h%N",
        "--format=%h%+N",
        "--format=%h%%N",
        "-g",
        "--invert-grep",
        "--color=always",
    ];
    let greps = ["--grep=note", "--grep=^other", "--grep=Notes", "--all-match --grep=note --grep=body"];
    let lines: Vec<String> =
        options.iter().flat_map(|option| greps.map(|grep| format!("log {option} {grep}"))).collect();
    prints_the_same_bytes(&env, &lines);
    prints_like_git(&env, &["rev-list --grep=note HEAD", "rev-list --pretty --grep=note HEAD"]);
}

/// Without commits, without a branch, and where the history has been cut off.
#[test]
fn the_history_of_unusual_repositories() {
    require_git!();
    let lines = [
        "log --oneline",
        "log --all",
        "log --branches",
        "log -g",
        "rev-list HEAD",
        "rev-list --all",
        "rev-list --count --all",
        "reflog",
        "show -s",
        "log --graph --format=%s",
    ];
    prints_like_git(&Env::new(), &lines);
    let env = selection_env();
    // A computer that lost its power can leave an empty file.
    env.write(".git/refs/heads/empty", "");
    prints_like_git(&env, &["log --format=%s", "log --format=%h%%d -1", "show -s --format=%s"]);
    std::fs::remove_file(env.repo.join(".git/refs/heads/empty")).unwrap();
    env.steps(&["switch -q --detach both"]);
    prints_like_git(&env, &["log --oneline --decorate -2", "log --format=%d -2", "reflog -1", "reflog @{0}"]);
    let url = format!("file://{}", env.repo.to_string_lossy().replace('\\', "/"));
    env.git(&["clone", "-q", "--bare", "--depth=2", &url, "../shallow.git"]);
    prints_like_git(
        &env,
        &[
            "@../shallow.git log --format=%p|%s",
            "@../shallow.git log --stat --oneline",
            "@../shallow.git rev-list --parents HEAD",
            "@../shallow.git rev-list --count HEAD",
        ],
    );
}

/// `bisect visualize` is the log of the commits that are left. (Without an option, Git opens a window and waits for it.)
#[test]
fn bisect_shows_what_is_left() {
    require_git!();
    let env = selection_env();
    assert!(!env.veyra(&["bisect", "visualize", "--oneline"]).output().unwrap().status.success());
    env.steps(&["bisect start main main~3"]);
    prints_like_git(
        &env,
        &["bisect visualize --oneline", "bisect visualize --stat", "bisect visualize --format=%s", "bisect view -1"],
    );
    let plain = env.ok(&["bisect", "visualize"]);
    assert_eq!(plain, env.git(&["bisect", "visualize", "--pretty=medium"]));
}

/// A program that has read enough ends the output. That isn't an error.
#[test]
fn output_that_nobody_reads_ends_quietly() {
    let env = Env::new();
    env.write("big.txt", &"a line of text\n".repeat(100_000));
    env.steps(&["add .", "commit -qF big.txt"]);
    for line in ["show HEAD", "log --format=%B", "show HEAD:big.txt", "rev-list --pretty HEAD"] {
        let args: Vec<&str> = line.split(' ').collect();
        let mut child =
            env.veyra(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let mut start = [0; 10];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut start).unwrap();
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stderr).as_ref()), (Some(0), ""), "{args:?}");
    }
}
