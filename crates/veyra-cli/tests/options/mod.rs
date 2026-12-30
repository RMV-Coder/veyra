//! Git's options, one file for each group of them, compared with what Git does. `lines.txt` has the command lines that people
//! use, and which of them Veyra can do.

mod daily;
mod fetch;
mod merges;
mod objects;
mod paths;
mod rebases;

use super::*;

const LINES: &str = include_str!("lines.txt");

/// What `lines.txt` says about a line.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mark {
    /// Leaves behind what Git does.
    Same,
    /// Prints what Git does, too.
    Prints,
    /// Succeeds or fails as with Git, but differs on purpose.
    Differs,
    /// Refused on purpose.
    Refused,
}

/// The lines, without those that aren't built yet.
fn lines() -> Vec<(Mark, &'static str)> {
    let built = LINES.lines().filter(|line| !line.is_empty() && !line.starts_with(['#', '[', '~']));
    built
        .map(|line| match (line.split_once("  #"), line.split_at(line.find(' ').map_or(0, |i| i + 1))) {
            (Some((line, _)), _) => (Mark::Differs, line.trim_end()),
            (None, ("= ", line)) => (Mark::Prints, line),
            (None, ("! ", line)) => (Mark::Refused, line),
            _ => (Mark::Same, line),
        })
        .collect()
}

/// The arguments in a command line, in which "double quotes" keep spaces together.
fn arguments(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    for (i, part) in line.split('"').enumerate() {
        match i % 2 {
            0 => args.extend(part.split_whitespace().map(str::to_owned)),
            _ => args.push(part.to_owned()),
        }
    }
    args
}

/// A new repository that gets copied, with everything next to it. Git's maintenance goes on in the background after a commit or
/// a push, with files that come and go, so there is none.
fn new_env() -> Env {
    let env = Env::new();
    for setting in ["gc.auto 0", "maintenance.auto false", "receive.autogc false"] {
        env.steps(&[&format!("config --global {setting}")]);
    }
    env
}

/// The repository in which the lines run, with `../remote.git`, `../x.patch`, a changed, a new and an ignored file.
fn lines_env() -> Env {
    let env = new_env();
    env.write("a.txt", "one\ntwo\nthree\n");
    env.write(".gitignore", "ignored.txt\nout/\n");
    env.steps(&["b.txt=b", "dir/c.txt=c", "add .", "commit -qm one"]);
    env.write("a.txt", "one\n2\nthree\n");
    env.steps(&["commit -qam two", "tag -a v1 -m v1", "tag light", "branch remote-only"]);
    env.steps(&["switch -qc side", "side.txt=side", "add .", "commit -qm side", "switch -q main"]);
    env.write("b.txt", "b\nb2\n");
    env.steps(&["commit -qam three", "init -q --bare ../remote.git", "remote add origin ../remote.git"]);
    env.steps(&["push -q -u origin main side remote-only v1 light", "branch -qD remote-only"]);
    let patch = env.git(&["format-patch", "-1", "--stdout", "side"]);
    std::fs::write(env.repo.join("../x.patch"), patch).unwrap();
    env.write("a.txt", "one\n2\nthree\nfour\n");
    env.steps(&["new.txt=new", "ignored.txt=ignored"]);
    without_examples(env)
}

/// Run `line` with Veyra or Git. `@<folder>` in front of it says where. Commits get the same time from both, so if they are
/// the same otherwise, they have the same id.
fn run_line(env: &Env, veyra: bool, line: &str) -> std::process::Output {
    let (dir, line) = match line.strip_prefix('@') {
        Some(line) => line.split_once(' ').unwrap(),
        None => (".", line),
    };
    let args = arguments(line);
    let mut cmd = tool(env, veyra, &args.iter().map(String::as_str).collect::<Vec<_>>());
    cmd.current_dir(env.repo.join(dir)).stdin(std::process::Stdio::null());
    for (name, value) in [
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ("GIT_EDITOR", "true"),
        ("GIT_SEQUENCE_EDITOR", "true"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ] {
        cmd.env(name, value);
    }
    cmd.output().unwrap()
}

/// Both outputs, for messages about a failed test.
fn said(out: &std::process::Output) -> String {
    let text = [&out.stdout, &out.stderr].map(|text| String::from_utf8_lossy(text).trim_end().to_owned());
    text.join("\n").trim().replace('\n', "\n    ")
}

impl Env {
    /// Another repository like this one, with everything that is next to it.
    fn copy_all(&self) -> Env {
        let tmp = tempfile::tempdir().unwrap();
        copy_dir(self._tmp.path(), tmp.path());
        let env = Env { home: tmp.path().join("home"), repo: tmp.path().join("repo"), _tmp: tmp };
        env.git(&["update-index", "-q", "--unmerged", "--refresh"]);
        env
    }

    /// Everything that a command can leave behind: HEAD, branches, index, files, settings, stash entries, what is in progress
    /// and what was noted about it, and the repositories next to this one. Not what Git or Veyra only note for themselves.
    fn left_behind(&self) -> String {
        let mut out = self.repository(&self.repo);
        let read = |name: &str| std::fs::read(self.repo.join(".git").join(name)).ok();
        for note in NOTES.iter().copied().chain(["FETCH_HEAD"]) {
            let is_dir = self.repo.join(".git").join(note).is_dir();
            match read(note).filter(|content| !content.is_empty()) {
                _ if matches!(note, "AUTO_MERGE" | "REBASE_HEAD") => {}
                _ if is_dir => out.push_str(&format!("{note}/\n")),
                Some(_) if note == "MERGE_RR" => {}
                Some(content) => {
                    let content = String::from_utf8_lossy(&content).into_owned();
                    content.lines().for_each(|line| out.push_str(&format!("{note}: {line}\n")));
                }
                None => {}
            }
        }
        let stashes = read("logs/refs/stash").unwrap_or_default();
        for line in String::from_utf8_lossy(&stashes).lines() {
            out.push_str(&format!("stash {}\n", line.split_once(' ').unwrap().1));
        }
        let mut names: Vec<_> = std::fs::read_dir(self._tmp.path()).unwrap().map(|e| e.unwrap().path()).collect();
        names.sort();
        for path in names.iter().filter(|path| **path != self.home && **path != self.repo && path.is_dir()) {
            out.push_str(&format!(
                "next to it: {}\n{}",
                path.file_name().unwrap().to_string_lossy(),
                self.repository(path)
            ));
        }
        // Where this is differs from copy to copy, and a clone next to it knows where the original of the copy was. In
        // settings, a backslash is written twice.
        for tmp in [self._tmp.path().canonicalize().unwrap(), self._tmp.path().to_owned()] {
            // (On Windows, the first one is the long form of a name like `RUNNER~1`, with something in front of it.)
            let parent = tmp.parent().unwrap().to_string_lossy().trim_start_matches(r"\\?\").to_owned();
            for separator in ["\\\\", "/", "\\"] {
                let start = format!("{}{separator}.tmp", parent.replace('\\', separator));
                while let Some(at) = out.find(&start) {
                    let length = out[at + start.len()..].chars().take_while(char::is_ascii_alphanumeric).count();
                    out.replace_range(at..at + start.len() + length, "<tmp>");
                }
            }
        }
        out
    }

    /// One repository, with or without files. As much as possible is read here, not with Git: there are thousands of these.
    fn repository(&self, dir: &std::path::Path) -> String {
        let git_dir = match std::fs::read_to_string(dir.join(".git")) {
            Ok(link) => PathBuf::from(link.trim().strip_prefix("gitdir: ").unwrap()),
            Err(_) if dir.join(".git").is_dir() => dir.join(".git"),
            Err(_) => dir.to_owned(),
        };
        let read = |name: &str| std::fs::read_to_string(git_dir.join(name)).unwrap_or_default();
        let mut out = format!("HEAD {}", read("HEAD"));
        refs(&git_dir).iter().for_each(|(name, value)| out.push_str(&format!("{value} {name}\n")));
        let mut section = String::new();
        let mut settings = Vec::new();
        for line in read("config").lines().map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")) {
            // For a new repository, Git notes that links aren't possible, and Veyra how names are written and that upper and
            // lower case differ, which is the default.
            let only_noted = ["symlinks =", "precomposeunicode =", "ignorecase = false"];
            if line.is_empty() || only_noted.iter().any(|setting| line.starts_with(setting)) {
                continue;
            }
            match line.starts_with('[') {
                true => section = line,
                // (Veyra writes the path of a clone's origin without `..`.)
                false if line.starts_with("url =") => {
                    let line = line.replace("\\\\", "/").replace("/repo/../", "/");
                    settings.push(format!("setting {section} {line}\n"));
                }
                false => settings.push(format!("setting {section} {line}\n")),
            }
        }
        settings.sort();
        out.extend(settings);
        if git_dir != dir {
            let git = |args: &[&str]| {
                let mut cmd = Command::new("git");
                self.apply(&mut cmd);
                // (Several cases can look at the same repository at once.)
                let out = cmd.current_dir(dir).env("GIT_OPTIONAL_LOCKS", "0").args(args).output().unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            git(&["ls-files", "-s", "-v"]).lines().for_each(|line| out.push_str(&format!("index {line}\n")));
            git(&["status", "--porcelain"]).lines().for_each(|line| out.push_str(&format!("status {line}\n")));
            for (path, content) in exact_files(dir) {
                // In a conflict, Veyra names the branch that is checked out, and Git says `HEAD`. And if one comes with a
                // `pull`, Veyra names the ref that follows the other side, and Git only the commit.
                let name = |line: &str| match line.strip_prefix(">>>>>>> ").map(str::trim_end) {
                    _ if line.starts_with("<<<<<<< ") => "<<<<<<< ours\n".to_owned(),
                    Some(theirs) => {
                        let full = format!("refs/remotes/{theirs}");
                        let id = refs(&git_dir).into_iter().find(|(name, _)| *name == full).map(|(_, id)| id);
                        id.map_or_else(|| line.to_owned(), |id| format!(">>>>>>> {id}\n"))
                    }
                    None => line.to_owned(),
                };
                let content: String = content.split_inclusive('\n').map(name).collect();
                out.push_str(&format!("file {path}: {content:?}\n"));
            }
        }
        out
    }
}

/// All refs in `git_dir` but Veyra's own, with what they hold.
fn refs(git_dir: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    let packed = std::fs::read_to_string(git_dir.join("packed-refs")).unwrap_or_default();
    let packed = packed.lines().filter(|line| !line.starts_with(['#', '^'])).filter_map(|line| line.split_once(' '));
    let mut found: std::collections::BTreeMap<_, _> =
        packed.map(|(value, name)| (name.to_owned(), value.to_owned())).collect();
    let mut folders = vec!["refs".to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(git_dir.join(&folder)).into_iter().flatten().flatten() {
            let name = format!("{folder}/{}", entry.file_name().to_string_lossy());
            match entry.path().is_dir() {
                true => folders.push(name),
                false => drop(found.insert(name, std::fs::read_to_string(entry.path()).unwrap().trim().to_owned())),
            }
        }
    }
    found.retain(|name, _| !name.starts_with("refs/veyra/") && !name.ends_with(".lock"));
    found
}

/// Delete Git's examples for hooks from the repositories in `env`: fewer files to copy.
fn without_examples(env: Env) -> Env {
    for repository in std::fs::read_dir(env._tmp.path()).unwrap().map(|entry| entry.unwrap().path()) {
        for hooks in [repository.join("hooks"), repository.join(".git/hooks")] {
            let files = std::fs::read_dir(hooks).into_iter().flatten().flatten().map(|entry| entry.path());
            files
                .filter(|path| path.extension().is_some_and(|e| e == "sample"))
                .for_each(|path| std::fs::remove_file(path).unwrap());
        }
    }
    env
}

/// What is wrong with `line` after the steps `before`: it succeeds where Git fails or the other way round, it leaves something
/// else behind, or `undo` and `redo` don't lead back and forth.
fn wrong(template: &Env, before: &[&str], line: &str) -> Vec<String> {
    if before.is_empty() {
        return wrong_from(template, "[], ", line);
    }
    let start = template.copy_all();
    start.go(before);
    wrong_from(&start, &format!("{before:?}, "), line)
}

/// Whether `undo` takes back what `line` does: it happens in this repository.
fn can_be_undone(line: &str) -> bool {
    let args = arguments(line);
    !args.iter().any(|arg| matches!(arg.as_str(), "push" | "clone" | "init")) || line.starts_with("stash")
}

/// `state` without the notes of where HEAD was and what was fetched. If that is all that a command changes, there is nothing to
/// undo.
fn without_notes(state: &str) -> String {
    let is_note = |line: &&str| line.starts_with("ORIG_HEAD") || line.starts_with("FETCH_HEAD");
    state.lines().filter(|line| !is_note(line)).map(|line| format!("{line}\n")).collect()
}

/// How many operations of its own Veyra has in the journal.
fn journaled(env: &Env) -> usize {
    let journal = std::fs::read_to_string(env.repo.join(".git/veyra/oplog.jsonl")).unwrap_or_default();
    journal.lines().filter(|line| !line.contains(r#""kind":"external""#)).count()
}

fn wrong_from(start: &Env, before: &str, line: &str) -> Vec<String> {
    let (env, mut found) = differs_from_git(start, before, line);
    found.extend(wrong_after_undo(start, &env, before, line));
    found
}

/// The first half of [`wrong`]. Also gives what Veyra left behind.
fn differs_from_git(start: &Env, before: &str, line: &str) -> (Env, Vec<String>) {
    let [(git, _, git_out), (veyra, env, veyra_out)] = [false, true].map(|veyra| {
        let env = start.copy_all();
        let out = run_line(&env, veyra, line);
        (format!("succeeds: {}\n{}", out.status.success(), env.left_behind()), env, out)
    });
    let mut found = Vec::new();
    if let Some(difference) = different(format!("{before}{line}"), &veyra, &git) {
        found.push(format!(
            "{difference}\n  veyra says:\n    {}\n  git says:\n    {}",
            said(&veyra_out),
            said(&git_out)
        ));
    }
    (env, found)
}

/// The second half: `line` ran in `env`, which was like `start` before.
fn wrong_after_undo(start: &Env, env: &Env, before: &str, line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let (was, after) = (start.left_behind(), env.left_behind());
    // A `pull` that only noted something, such as what it fetched from a path or where HEAD was, leaves nothing to undo.
    let compared = |state: &str| if line.contains("pull") { without_notes(state) } else { state.to_owned() };
    if without_notes(&was) == without_notes(&after) || !can_be_undone(line) {
        return found;
    }
    // (Some commands do several things, one after the other: `pull` fetches first, and `cherry-pick a b` makes two commits.)
    let mut times = journaled(env).saturating_sub(journaled(start)).max(1);
    for (command, what, state) in [("undo", "undo (git: before)", &was), ("redo", "undo and redo (git: after)", &after)]
    {
        let mut now = String::new();
        for time in 1..=times {
            let out = run_line(env, true, command);
            if !out.status.success() {
                found.push(format!("{before}{line}, then {command}: {}", said(&out)));
                return found;
            }
            now = compared(&env.left_behind());
            if now == compared(state) {
                times = time;
                break;
            }
        }
        found.extend(different(format!("{before}{line}, then {what}"), &now, &compared(state)));
    }
    found
}

/// Whether `line`, which only reads, succeeds and prints something else than with Git. The names after the id of a commit, as in
/// `commit 1234 (HEAD -> main)`, don't count: Git only shows them in a terminal.
fn prints_something_else(env: &Env, line: &str) -> Vec<String> {
    let [veyra, git] = [true, false].map(|veyra| run_line(env, veyra, line));
    let without_names = |line: &[u8]| -> Vec<u8> {
        match line.windows(2).position(|two| two == b" (") {
            Some(i) if line.starts_with(b"commit ") && line.ends_with(b")\n") => [&line[..i], b"\n"].concat(),
            _ => line.to_vec(),
        }
    };
    let printed = |out: &std::process::Output| -> Vec<u8> {
        out.stdout.split_inclusive(|c| *c == b'\n').flat_map(without_names).collect()
    };
    let is_same = veyra.status.success() == git.status.success() && printed(&veyra) == printed(&git);
    (!is_same)
        .then(|| format!("{line}\n  veyra:\n    {}\n  git:\n    {}", said(&veyra), said(&git)))
        .into_iter()
        .collect()
}

/// What programs read is the same byte for byte. For anything else, the exit code and what is left behind count, not the words.
#[test]
fn every_line_does_what_git_does() {
    require_git!();
    let template = lines_env();
    in_parallel(&lines(), |(mark, line)| {
        let git = template.copy_all();
        let out = run_line(&git, false, line);
        if out.status.code() == Some(129) && *mark != Mark::Refused {
            return Vec::new(); // This Git doesn't know the line.
        }
        match mark {
            Mark::Refused | Mark::Differs => {
                let veyra = run_line(&template.copy_all(), true, line);
                let expected = *mark == Mark::Differs && out.status.success();
                let is_wrong = veyra.status.success() != expected;
                is_wrong.then(|| format!("{line}: {}", said(&veyra))).into_iter().collect()
            }
            Mark::Prints => prints_something_else(&git, line),
            Mark::Same => wrong_from(&template, "", line),
        }
    });
}
