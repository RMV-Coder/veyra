# Compatibility

Veyra reads and writes ordinary Git repositories. A repository that Veyra has touched is a
repository Git can use, and the other way round. This page lists what that covers, what is tested,
and what is not supported yet.

## How compatibility is tested

* **Git is the oracle.** The end-to-end suite (`crates/veyra-cli/tests/cli.rs`) runs every
  workflow with the `veyra` binary and then checks the result with real Git: `git fsck --strict`,
  `git status --porcelain`, `git log`, `git rerere`, `git sparse-checkout list`, signature
  verification, and Git reading Veyra's pushes, submodules and worktrees.
* **Common command lines.** The suite has a list of 283 command lines of Git (`crates/veyra-cli/tests/options/lines.txt`): 276
  that people and programs often use and that Veyra 1.3 refused, and seven that stay refused (see
  [below](#what-stays-refused)). It runs each with both tools in the same repository and compares the output, for commands that
  only read, or else the exit code, the refs, the index, the files, the config and what is in progress. The list also says
  which ones don't work yet. 1.4 took the first 35, and 1.5 the next 34.
* **History limits.** The suite compares the commits selected by `veyra log --oneline -2`
  and other numeric limits with Git, including zero and counts larger than the history.
* **Ranges and paths in the history.** The suite compares the commits that `veyra log` and `git log` show, and their
  order, for all forms of ranges, several at once, and for files, directories and wildcards: with merges, several
  merge bases, unrelated histories, commits of the same second, in shallow and partial clones, and together with
  `-n`, `--stat`, `--graph`, `--all` and `--json`. Property tests in the core crate check the same against the
  definitions in Git's documentation, also with wrong clocks. Deliberate differences: a name that is both a
  revision and a file is taken as the revision (Git refuses it without `--`); `--graph` draws a merge of more than two parents without Git's `*-.`. In a bare repository,
  `log` takes no paths.
* **Options for the history.** The suite compares the output of `log`, `show`, `rev-list`, `reflog` and `bisect visualize`, byte for
  byte: about 150 ways to choose commits in a history with a merge, the same change on two branches, tags and remote branches; all
  formats and placeholders over commits with subjects of several lines, no message, another encoding, notes, trailers and
  `.mailmap`, with and without colours; graphs of two lanes; signatures; text that isn't UTF-8; the parents, children and names of commits (`--parents`,
  `--children`, `--source`, `%S`) next to ranges, paths and limits; and all formats of dates. Git's answers to `--since=<text>` at several times are in the
  unit tests. Deliberate differences: `--graph` puts a commit on one line and draws edges its own way; dates so far back that Git's
  arithmetic overflows are the start of time; with `--ancestry-path` and paths, `--parents` and `--children` don't add merges that
  change nothing in these paths; paths count with `--no-walk`, whatever else is given; `--disk-usage` and `--bisect` are refused; and `reflog expire` and `delete` are,
  because `undo` needs the reflog. In a shallow clone, `--pretty=raw` doesn't name the parents that are missing, and `--decorate`
  doesn't say `grafted`. `--all` starts from the HEAD of this worktree, not from those of the others. A commit without a valid
  date has that of 1970. `log -g` has no `--grep-reflog`. `log -p`, `--name-only`, `--follow`, `-S`, `-G` and `-L` don't work yet.
* **Diffstats.** The suite compares `veyra log --stat` (full and `--oneline`, with counts and
  revisions) with `git log --stat`: root, merge, empty and binary commits, scaled graphs and
  shortened long paths.
* **Commit messages from stdin.** The suite feeds the same input to `git commit -F -` and
  `veyra commit -F -` (and `--file=-`) and compares the stored messages byte for byte: trailing
  whitespace and blank lines, several paragraphs, and an empty message, which both refuse.
  `-m` together with `-F` (a file or `-F -`, also with `--amend`) is refused by both, and
  neither makes a commit or changes the index.
* **Message files for tag, notes and merge.** The suite runs `tag -F`, `notes add/append -F` and
  `merge -F` (file, `--file`, `-F -`) through Git and Veyra and compares the tag type and stored
  messages byte for byte (for tags, everything after the `tagger` line, so an empty message's
  separator line counts too), including `-m` and `-F` together (paragraphs in command-line order for
  notes and merge, refused for tag). The same goes for `-m`, repeated or not, on all three:
  `#` lines (dropped for tags, kept for notes and merge), trailing whitespace, blank lines and
  empty `-m` values, with an empty note adding no note. Two deliberate differences:
  `veyra merge -F -` reads standard input (Git reads a file named `-`), and an empty merge
  message (`-m` or `-F`) is refused before merging (Git stops with the merge in progress).
* **Comment strings.** The suite sets `core.commentChar` / `core.commentString` (unset, `;`,
  `auto`, `;` then `auto`, `//`, both keys in either order, `"; "`) and compares, byte for byte,
  what Git and Veyra store for `tag -m` / `-F`, a new commit and `commit --amend` written in the
  editor (including `auto`'s choice for messages that already use `#`), a conflicted merge
  finished with `commit` or `commit --no-edit`, a conflicted cherry-pick finished with
  `cherry-pick --continue`, `commit` or `commit -m`, and a `rebase -i` reword; also `MERGE_MSG`,
  the comment prefix of the editor template's help, and the todo list's comments (a `#` line is
  refused by both when the comment character is `;`).
* **Option spellings.** The suite runs Git's short and long spellings of the options Veyra
  supports through both tools and compares the results: `commit -q` / `--quiet` (no summary on
  stdout, same commit), `commit -n` / `--no-verify`, `notes add/append --message`, `stash -k`,
  `grep --name-only`, `worktree add -d` and `ls-remote -t` / `-b` / `--branches` / `--heads`.
* **Dry runs.** The suite builds the same repository twice and runs `git commit --dry-run` in one
  and `veyra commit --dry-run` in the other (with and without `-m`, `-a`, `--amend`,
  `--allow-empty`, a failing `pre-commit` hook, nothing staged, an unborn branch, and a merge with
  and without unresolved conflicts). Neither may change HEAD, refs, the index, the working tree,
  the config or Veyra's journal; the exit codes must agree, and so must the listed sections and
  paths. `push --dry-run` / `-n` (plain, `-u`, `--tags`, `--delete`, `--force`) is checked the
  same way against `git push --dry-run`, including the remote's refs.
* **Pushes that don't say where to.** The suite gives Git and Veyra a branch whose upstream has another name or the same
  one, is on another remote, or is a pull request, several upstreams, a detached HEAD and a branch without commits, with the
  values of `push.default`, `remote.<name>.push`, `remote.pushDefault` and `branch.<name>.pushRemote`. It compares the
  success of `push` (plain, with a remote, `-u`, `--force`, `--delete` without a name), the refs of two remotes, the
  remote-tracking refs and the upstreams. What is refused may change nothing, not even Veyra's journal. Deliberate
  differences: a branch without an upstream goes to the branch of the same name, while Git refuses; and what pushes several
  branches at once (`push.default=matching`, and `*`, `:` or `^…` in `remote.<name>.push`) is refused.
* **Leases and published tags.** The suite moves or deletes a branch on the remote after it was fetched, and moves a tag
  here after it was published, and compares the success, the refs of the remotes and the remote-tracking refs after `push`
  with `--force-with-lease`, `--force`, `+`, `--delete` and `--tags`, and without. It does the same with leases for one ref
  (`--force-with-lease=<ref>[:<expected>]`), one or several, by short and full names, with commits, tags, other expressions and
  nothing as what is expected, and with `--no-force-with-lease`. Deliberate differences: together with `--force` or `+`, the
  lease still counts, while Git forgets about it. And Veyra warns if a lease is for something that isn't pushed.
* **What a push sends.** The suite pushes files that change and change back, are renamed there and back or swap, branches that
  were rebased after a push, a file with 240 versions, and branches of random histories with merges, to repositories
  that check all objects (`receive.fsckObjects`), keep the packs or unpack them, and read deltas with or without offsets. Then
  `git fsck` has to find everything in order, no pack may have an object twice, and no chain of deltas may be longer than 50.
* **Names in a push.** The suite pushes and deletes with short and full names (`x`, `heads/x`, `tags/x`, `refs/heads/x`,
  `HEAD`, a commit id, `x~1` and others) while the remote or the repository has a branch, a tag, both or neither of that
  name. It pushes and deletes several branches and tags at once, with one name among them that doesn't exist, is given twice
  or isn't valid, and with one that is rejected, because it isn't a fast-forward, for example. It compares the success, the
  refs of the remote and the remote-tracking refs, with `-u` the upstreams, and what the `pre-push` hook gets to read. What is
  refused may change nothing, not even Veyra's journal, and doesn't run the hook. Deliberate differences: if the remote
  itself refuses one of several refs, such as with a hook, Veyra changes none of them (like `git push --atomic`), and Git the
  others. `push origin origin/main` is refused, while Git makes a ref `refs/remotes/origin/main` on the remote. And where
  upper and lower case are the same, `push origin refs/heads/MAIN` is refused if the branch is called `main`, while Git makes
  a second one.
* **Paths with wildcard characters.** The suite gives Git and Veyra the same arguments for a
  directory called `[id]` next to `i`, `a` and `b` (the file, the directory, `./`, `..`, real
  wildcards such as `src/[ab]/page.tsx`, from inside the directory, and patterns that match
  nothing) and compares the result of `add`, `restore`, `checkout`, `rm` and `clean`, and of
  `add -u` and `commit -a` with such files changed. One deliberate difference: for an ignored
  file or directory with such a name, `veyra add` stops with the usual message, while Git skips
  it silently.
* **Pathspec magic.** The suite gives Git and Veyra the same exclusions (`:!a`, `:^a`, `:(exclude)a`), `:/a`, `:(top)`,
  `:(icase)`, `:(literal)`, `:(glob)` and combinations, from the top and from a directory, and compares the index, the
  files and the success of `add`, `restore` (with `--staged`, `--worktree` and `--source`), `checkout`, `reset`, `rm` and
  `clean`, and the output of `diff`, `grep` and `log`. Deliberate differences: `clean` keeps a file that is left out in an
  untracked directory (Git deletes the directory), and a whole untracked directory that such a pattern matches; a file
  that is left out is never replaced by a directory or the other way round, but the command refuses; and `:!a/` leaves out
  `a` also if it is a file. With `add src/ ':!*.log'` (not `add src`), Git skips all untracked files in `src`, because the
  exclusion starts with `*`; Veyra adds those that aren't left out. `:(attr:…)` isn't supported, and neither is any magic in `submodule`,
  `rerere forget`, `ai resolve` and `intent suggest`: those refuse it.
* **Committing and stashing some files.** The suite gives Git and Veyra the same `commit <paths>`, `--only`, `--include`,
  `stash push <paths>` and `add -N`, with files that are edited, staged, new, deleted, in conflict and only going to be added,
  during a merge or not, and with hooks that look at the index or change it, and compares the commit, the index and the files,
  again after `undo` and `redo`. Deliberate differences: `commit <file>` where a directory took the file's place commits the
  deletion, while Git refuses; and `stash push -u` with an ignored path refuses and changes nothing, while Git stops halfway.
* **Which files a command touches.** The suite gives Git and Veyra the same paths, from the top and from a directory:
  `a/` for a file, empty ones, `.`, `*/`, untracked and deleted files and directories, and none at all, and compares the
  index, the files and the success of `add` (also `-u` and `-A`), `restore`, `checkout`, `reset` (also with a commit),
  `rm` and `clean`, and the output of `diff`, `log` and `grep`. Deliberate differences: `add a/` for a file `a` is an
  error on every platform (Git for Windows says nothing and stages nothing); `reset x` without `--` also takes a deleted
  file that is still in the index or in HEAD; `add -u -A` is `add -u`; and `clean` deletes less: empty directories stay,
  because `veyra undo` couldn't bring them back, ignored files stay with every pattern (`git clean -f '*/'` deletes them),
  and `:(glob)a/*` only deletes the files in `a` itself (Git sometimes also deletes the directories in there).
* **Restoring files.** The suite compares the index with its marks, `git status`, the files and the success of
  `restore` with Git's, with `--staged`, `--worktree`, both, `--source` and lists of paths: files that are edited, staged,
  staged and then edited, missing, only going to be added, in conflict, marked or outside the sparse checkout, tracked files
  that the source doesn't have next to untracked ones, and paths that match nothing beside others that do; and again after
  `undo` and `redo`. Deliberate differences: with `--staged --worktree`, Veyra doesn't delete or overwrite files that it
  can't save (excluded from checkpoints, or over 512 MiB), and changes files outside the sparse checkout only in the index; it never deletes the
  untracked files in a directory to put a file there; and it doesn't empty a file that is only going to be added
  (`git add -N`), but says that there is nothing to restore it from.
* **Files that checkpoints don't have.** Like Git, commands such as `switch`, `merge` and `restore --source=<commit>`
  overwrite an ignored file if the commit has a file there. Veyra saves it first. The suite does that with every command that
  changes files, for ignored and very large files, and compares everything after `undo` and `redo`. Deliberate
  difference: if the file can't be saved, because it matches `veyra.checkpointExclude` or is over 512 MiB, the command
  refuses, unless it is there to discard changes. Then it names the file.
* **A staged file where a directory has to go.** Git's `switch` replaces such a file. Veyra's `switch`, `merge`,
  `stash pop`, `restore --staged` and `apply --index` refuse, also with `--force`, and change nothing. `add` and
  `reset -- <paths>` replace it, as in Git. No command ever writes an index with both a file and something in a directory
  of that name, except `undo`, if that is how the index was before.
* **Paths in deleted directories.** The suite deletes a directory and gives Git and Veyra the same
  paths below it (plain, `./`, `..`, a wildcard, absolute, and from another directory) for `add`,
  `restore` (with `--source` and `--staged` too), `checkout --`, `rm --cached`, `reset` and `diff`,
  and compares the results. Paths outside the repository stay refused, also when they are missing
  or lead out through a symbolic link or junction.
* **Checking out paths from a commit.** The suite compares the index, `git status` and the files after
  `checkout <commit> -- <paths>` with Git's: files that are new, missing, staged, edited, in conflict, marked
  or outside the sparse checkout, directories, wildcards, links, the executable bit and line endings. One
  deliberate difference: Veyra doesn't overwrite files that its checkpoints don't have (ignored, excluded or very
  large ones) without `--force`, and doesn't delete a directory with such files, or with another
  repository in it, to put a file there.
* **Removing files.** The suite compares the index with its marks, `git status`, the files, the output and the
  success of `rm` with Git's: files that are missing, edited, staged, only going to be added, in conflict,
  assumed unchanged, marked skip-worktree or outside the sparse checkout, directories with some or all files
  missing, and files and directories that something else took the place of; with all options of `rm`, and
  again after `undo` and `redo`. Deliberate differences: `rm` refuses files whose changes `status` doesn't show
  because they are marked assume-unchanged or (with `--sparse`) skip-worktree, unless `-f` is given, while Git
  deletes them; and `rm -n` always exits with 1 if `rm` would, while Git exits with 0 if some of the paths are outside
  the sparse checkout.
* **Files in conflict.** The suite stops a merge, cherry-pick, revert, rebase and `stash pop` with conflicts (modified
  by both, added by both, modified by one side and deleted by the other, renamed differently), runs commands for
  other files, for the files in conflict and for everything, and compares the index with all versions of the files,
  the files, `git status` and the state of the merge with Git's; then the same after `undo` and `redo`. It also
  compares which files `status` lists as staged, unstaged and unmerged, and the output of `diff --staged` and
  `describe --dirty`. Deliberate differences: `restore .`, `checkout -- .` and `discard .` restore the files that aren't
  in conflict, while Git refuses; `switch -c` and `checkout -b` go on with the merge on a new branch at the same commit, while
  Git refuses the first and forgets the merge with the second; `switch --force` works during a merge; and `reset --soft`
  without another commit does nothing, while Git refuses.
* **Merges without a commit, and autostash.** The suite runs `merge` with `--squash`, `--quit`, `--autostash`, `--ff`, `--no-ff`,
  `--ff-only`, `-s ours`, `-s subtree` and several branches, with `merge.ff` and `merge.autoStash`, and compares the parents, the
  messages (for about 110 ways to name what is merged), the hooks, the files, the index and the stash list, also after the
  commit, `--continue`, `--abort`, `reset` or `stash` that follows; and `cherry-pick` and `revert` with `-n`, `--quit` and options
  that have to outlast a stop. Deliberate differences: a merge that is refused leaves messages and changes that wait for the next
  commit alone, while Git deletes some of them; `merge` takes along what else is staged, unless `--squash` is involved, while Git
  refuses; a cherry-pick of a change that is there already goes on, while Git stops; an option in `.git/sequencer/opts` that
  Veyra doesn't know is refused with the `git` command that can go on; and `branch.<name>.mergeOptions` has no effect.
* **Rebase and pull.** The suite rebases with Git and Veyra after a force push, with and without a reflog of the upstream, with
  `--onto`, `-i`, merges in between, and `--fork-point`, `--no-fork-point` and `rebase.forkPoint`, and compares the commits. It
  pulls while this side, the other or both have new commits, with all ways to say what to do, as options and as settings, and
  compares the commits, the refs, `FETCH_HEAD` and the exit code. Deliberate differences: `rebase --autostash` is refused during a
  merge, cherry-pick or revert, while Git puts its changes aside; if there is nothing to rebase, nothing is put aside, while with
  Git what was staged is unstaged afterwards; `pull --rebase=merges` and `=interactive` are refused after the fetch if both sides have new commits;
  a conflict in a `pull` names the branch here that follows theirs (`origin/main`), while Git writes the id of the commit;
  and `pull` on a branch without an upstream takes the branch of the same name, while Git stops.
* **Fetches.** The suite fetches with `<remote> <refspec>…` in many forms, from URLs and paths, with `--prune`, the settings of the
  remote, tags that moved, forced and rejected updates, in shallow and partial clones and linked worktrees, and compares the refs,
  `FETCH_HEAD`, the reflogs and the exit code. Deliberate differences: if some updates are rejected, Veyra makes the others;
  a remote-tracking branch that a worktree or a rebase needs isn't pruned; names that differ from a ref here only in upper and
  lower case are rejected where files can't tell them apart; nothing is fetched into `refs/veyra/`; and without a remote to
  fetch from, `fetch` says so and exits with 1, while Git does nothing.
* **Patterns.** A table of about 190 patterns says which lines Git finds with each as a basic and as an extended one, or that it
  refuses it, and Veyra's have to agree. The suite also compares the output of `grep` with `-G`, `-E`, `-F`, `-P`, `-w` and `-i`, the
  last of several, and the settings. Deliberate differences are listed under [Patterns](COMMANDS.md#patterns). With Windows
  line endings, `$` finds the end of the line, while Git sees a carriage return before it.
* **What is in progress.** The suite lets Git begin a merge (not committed yet, with resolved conflicts, with `--autostash`), a
  squash merge, a cherry-pick of one or several commits, with and without `-n`, a revert, a rebase with both backends, an
  `am` session and a bisection. Then it gives Git and Veyra the same `stash`, `switch`, `checkout`, `reset --soft`, step of a
  bisection or `rebase --continue`, `--skip` or `--abort`, and a commit after it, and compares the commit with its parents, the
  index, the files, the stash list, the branches and what is still in progress; then the same after `undo` and `redo`.
  Deliberate differences: a new branch at the same commit (see above), also when only the rest of a sequence is left;
  `switch` or `checkout` of the branch that is checked out already does nothing, while Git's `switch` refuses and its
  `checkout` ends the merge; a merge can't begin during a revert, while Git only refuses if files are in the way; and
  `rebase --continue` leaves every merge to `commit`, while Git concludes one that `git rebase --rebase-merges` makes again.
* **Stashes.** The suite lets Git stop a merge or rebase with `--autostash`, ends it in every way (`--abort`,
  `--continue`, `--skip`, `commit`, `reset`, `switch --force`), and compares the files, `git status`, the stash list and
  what is said about the changes with Git's: with edits that fit, that conflict, that were staged, and new and deleted
  files. It does the same for `stash apply` and `pop` with other changes staged, untracked files, conflicts and
  `--index`, and checks that the list of entries is the same after `undo` and `redo` of everything that changes it, by
  Veyra or Git, also after `git gc --prune=now`. Deliberate differences: `merge --abort` also takes back edits of files
  that the merge had changed, while Git refuses (`undo` brings them back); changes outside the sparse checkout aren't
  applied, while Git writes the files; and if the stash list can't be written, Veyra keeps the note about the autostash,
  while Git forgets it.
* **Pruning.** The suite names commits in every file of every worktree that can name one, and compares what `maintenance prune`
  deletes with what `git prune` would: Veyra may keep more, never less. It damages a repository in many ways, and checks that
  Veyra stops wherever Git does. Deliberate differences: Veyra also keeps what notes such as `ORIG_HEAD`, `MERGE_HEAD`, the
  list of a rebase and Veyra's journal name, and the parents of the last commits of a shallow clone, if they are there; and
  it also stops if the `HEAD` of a linked worktree is damaged. It doesn't stop for a damaged object that is old enough to
  delete and that nothing needs, but deletes it, like Git 2.52; Git 2.56 stops there.
* **Symbolic links.** The suite gives Git and Veyra links to a file, to a directory, to nothing, and
  to a file and a directory outside the repository, by relative and absolute paths and from another
  directory, for `add`, `restore`, `checkout --`, `rm`, `reset`, `diff`, `mv` and `clean`, and
  compares the results; the same for a link in the place of a directory with tracked files. Two
  deliberate differences: `reset` and `diff` refuse a path through a link (`linkdir/x`) like the
  other commands, while Git ignores it silently, and `rm` never deletes a file through a link.
  Junctions (Windows) are treated as links; Git treats them as directories. A link with an absolute
  target can't be told from a junction there, so if one that leads outside the repository is in the
  place of a directory with tracked files, Veyra refuses to work with it.
  What Veyra adds to Git doesn't read through links or junctions either: the secret scan, intent
  guards and AI requests skip them, and a file in `.veyra/` may be a link only to a file in the
  repository.
* **Current branch.** The suite compares `branch --show-current` with Git before the first commit,
  on a named branch and in detached HEAD state.
* **Mixed use.** Tests interleave Git and Veyra commands in the same repository, including Git and
  Veyra running *at the same time* (`veyra_and_git_running_at_the_same_time_stay_consistent`), and
  `status` / `diff` while another program keeps rewriting a tracked file
  (`status_reads_files_another_program_is_rewriting_without_failing`).
* **Property tests and fuzzing** cover the parsers and encoders that see untrusted input
  (`mod properties` in each crate; `fuzz/`).

## Platforms

| Platform | Status |
|---|---|
| Windows 10/11 (x86_64, MSVC) | Tested: CI on every push, and the author's daily use |
| Linux (x86_64, glibc) | Tested: CI on every push (Ubuntu) |
| macOS (Apple silicon) | Tested: CI on every push |
| Linux (aarch64), macOS (Intel) | Tested when a release is built: the release workflow runs the suite before building |

The CI workflow (`.github/workflows/ci.yml`) runs the whole suite, including the end-to-end tests
that use the runner's Git as the oracle. So far only Windows has seen daily use, so reports from
Linux and macOS users are very welcome.

Minimum supported Rust version for building from source: **1.88**.

## Git versions

| Git | Status |
|---|---|
| 2.56 (Linux, macOS, Windows) | Tested |
| 2.52 (Windows) | Tested |
| Any Git ≥ 2.30 | Expected to work: Veyra writes only long-standing formats (index v2–v4, loose objects, packs v2 with `.idx` v2, packed and loose refs, reflogs) |

Git itself is **not** required to use Veyra. It's only needed to run the test suite, and for Git
hooks that call `git`.

## Repository features

| Feature | Status | Notes |
|---|---|---|
| SHA-1 repositories | ✅ | |
| SHA-256 repositories (`extensions.objectFormat`) | ✅ | `veyra init --object-format sha256` |
| Loose objects, packs, multi-pack directories | ✅ | Read via gitoxide; Veyra writes packs for large `add`s and `maintenance` |
| `commit-graph`, multi-pack-index | Read | Not written; `git maintenance` can still maintain them |
| Packed refs, loose refs, symbolic refs, reflogs | ✅ | |
| Reftable (`extensions.refStorage=reftable`) | ❌ | Not supported by gitoxide yet. Veyra refuses such repositories with the fix: `git refs migrate --ref-format=files` (Git 2.46+) |
| Index v2/v3/v4, split index off | ✅ | Split index and untracked cache are not written |
| Index entries marked assume-unchanged, skip-worktree or intent-to-add (`git add -N`) | ✅ | Kept as in Git: the first two until the entry is replaced (skip-worktree also when `switch`, `merge` or `reset` replaces it), the last until the file is added, unstaged or reset. As in Git, a command that needs another version of a marked file you edited refuses. Set the marks with `git update-index` and `git add -N`. `reset --hard` keeps files that were only going to be added, and `stash` leaves edited marked files where they are |
| `.gitattributes` filters (`text`, `eol`, `ident`, external drivers) | ✅ | Through gitoxide's filter pipeline. A checkout reads them from the state being checked out, then from disk, as Git does |
| Git LFS | ✅ | The filter process stores pointers on `add`, the `pre-push` hook uploads content on `push`, and checkouts smudge it back (tested with git-lfs 3.7) |
| Sparse checkout (cone mode) | ✅ | Same files and skip-worktree bits as Git. A sparse index (`--sparse-index`) is read, and written with an entry for each file. New files outside the sparse checkout can be staged, and files moved there or away, which Git refuses without `--sparse` |
| Non-cone sparse patterns | ✅ | `veyra sparse set --no-cone`; gitignore-style patterns, last match wins, shared with Git |
| Linked worktrees | ✅ | |
| Submodules | ✅ | Cloned in the embedded layout; `git submodule absorbgitdirs` converts. A path that goes through a link is refused, as in Git |
| Shallow clones | ✅ | `clone --depth`, `fetch --depth`, `fetch --unshallow`; `.git/shallow` is Git's |
| Partial clone (`--filter`) | ✅ | `blob:none`, `blob:limit=<n>`, `tree:<depth>`, configured as Git does (promisor remote, `.promisor` packs); missing objects are fetched on demand, and with `--scope` only the scope's files are downloaded. `veyra backfill` fetches the rest |
| Commit/tag signing: OpenPGP, X.509, SSH | ✅ | |
| Comment strings (`core.commentChar`, `core.commentString`, `auto`) | ✅ | Used for message clean-up (editor, tags, `cherry-pick --continue`), the editor template, `MERGE_MSG`'s conflict list and the `rebase -i` todo list, as in Git. Veyra's editor template has Git's help lines but not its status summary |
| Hooks (`core.hooksPath`, husky, lint-staged) | ✅ | `pre-commit`, `prepare-commit-msg`, `commit-msg`, `post-commit`, `post-checkout`, `post-merge`, `pre-rebase`, `post-rewrite` (after `--amend`), `pre-push` |
| `rerere` (`.git/rr-cache`) | ✅ | Shared with Git |
| Notes (`refs/notes/*`) | ✅ | Used for attestations |
| Merge strategies (`-s ours`, `-s subtree`, octopus) and options (`-X ours`, `-X theirs`, `-X subtree=<dir>`) | ✅ | An octopus merge with a conflict is refused before anything changes, as in Git |
| Operations in progress: merge, rebase (`.git/rebase-merge`), cherry-pick/revert sequences (`.git/sequencer`), bisect | ✅ | Started by either tool, continued or aborted by the other, also with changes that `--autostash` put aside |
| Object verification | ✅ | `veyra doctor --full` rehashes every object, checks pack checksums and connectivity (like `git fsck --full`) |
| Transports: HTTPS, SSH, local paths, `file://` | ✅ | Fetch and clone via gitoxide; push via Veyra's receive-pack client |
| Git protocol v2 for fetch | ✅ | Push uses v0/v1, like Git |
| What `push` pushes: `remote.<name>.push`, `push.default`, `remote.pushDefault`, `branch.<name>.pushRemote` | ✅ | As in Git, except that what stands for several branches (`matching`, `*`, `:`, `^…`) is refused. `push.followTags`, `push.autoSetupRemote` and `remote.<name>.mirror` have no effect. With several push URLs, only the first gets the push, and `push` names the others |

## What stays refused

Most of what Git has and Veyra lacks comes with the next releases. Until then, Veyra refuses an option that it doesn't know. These
are not planned:

| Git | Why |
|---|---|
| `rebase --rebase-merges`, `pull --rebase=merges` | It needs its own steps in the list of a rebase. Veyra refuses it, because to leave the merges out isn't what was asked for. `git rebase --rebase-merges` works in the same repository |
| `blame -C` | gitoxide finds out who wrote a line, and it can't follow lines that were copied from other files |
| `clean -i` | `clean -n` shows what would be deleted, and `veyra undo` brings it back |
| `credential` | It prints passwords. Programs that need it call `git credential` themselves |
| `range-diff`, `request-pull` | Rarely used. They only read, so Git's do the job in the same repository |
| `whatchanged` | Git has given it up, too |

## State Veyra adds

Veyra's own state never changes how Git sees the repository:

| Path | Git sees it as |
|---|---|
| `.git/veyra/` | An unknown directory (ignored) |
| `refs/veyra/keep`, `refs/veyra/keep-<id>` | Ordinary refs that keep journal objects alive; not pushed by default |
| `.veyra/` (committed) | Ordinary files |

Deleting `.git/veyra/` and `refs/veyra/*` turns the repository back into one that Veyra has
never seen: only the undo history is lost.
