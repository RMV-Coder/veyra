# Veyra Command Reference

This page maps Git commands to their Veyra equivalents and marks what is implemented today.

**Rule:** Git's spelling is canonical. Moving a script to Veyra should be close to `s/git/veyra/`.
New, clearer names exist only as aliases (see DESIGN.md §2, A5).

Legend: ✅ implemented and tested · 🟡 partial (see note) · 🗓 planned (phase in [ROADMAP.md](ROADMAP.md))

Veyra and Git share the same repository. Anything marked 🗓 can be done with `git` today, and
Veyra records it as an `external` operation, so `veyra undo` still works afterwards.

Before the command, as in Git: `-c <key>=<value>` sets something in the configuration for this command only (several times,
if need be), `-C <dir>` runs it in another directory, and `--no-pager` is accepted (Veyra has no pager). After it, `-q` or
`--quiet` makes most commands that change something print only warnings and errors, where Git has that option.

What a command can't use, such as a name too many or an option that doesn't go with the others, is an error with exit code 2,
and nothing is changed. There are two exceptions: where there is no JSON output, `--json` only gives a warning on stderr, and as in
Git, `branch --show-current` passes over a name.

`-` stands for the branch that was checked out before the current one, in `switch`, `checkout`, `merge`, `rebase`,
`cherry-pick`, `revert` and `worktree add`. `ORIG_HEAD` is where the branch was before the last `merge`, `rebase`, `reset` or
similar command, and `FETCH_HEAD` is what was fetched last.

---

## Repository setup

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git init [dir]` | `veyra init [dir] [-b <branch>] [--object-format sha256]` | ✅ | Respects `init.defaultBranch`. SHA-256 repositories work end to end. |
| `git clone <url> [dir]` | `veyra clone <url> [dir]` | ✅ | HTTPS (rustls), SSH, `file://` and local paths through gitoxide |
| `git clone --depth N` / `git fetch --depth N` / `--unshallow` | `veyra clone --depth N` / `veyra fetch --depth N` / `--unshallow` | ✅ | Shallow history in Git's `.git/shallow` |
| `git clone --filter=…` | `veyra clone --filter=blob:none` (also `blob:limit=<n>[kmg]`, `tree:<depth>`) | ✅ | A partial clone configured exactly like Git's (promisor remote, `.promisor` packs), so both tools fetch missing objects on demand. Veyra fetches them in batches before checkouts and merges. |
| `git backfill` | `veyra backfill` | ✅ | Downloads every object a partial clone left on the remote |
| `git status` | `veyra status [--short] [--porcelain] [--json]` | ✅ | `--short` and `--porcelain` (v1) output match `git status --porcelain`. Paths are shown relative to the repository root. |
| `git config` | `veyra config [--global] <key> [<value>]`, `--unset`, `--list` | ✅ | Same files as Git. With `--global`, only the global one is read, too |
| `git help` / `--version` | `veyra help`, `veyra --version` | ✅ | |
| `git clone --sparse` | `veyra clone <url> --scope <name>` / `--sparse <dir>…` | ✅ | Only the scope's directories are checked out (cone-mode sparse). Scopes are declared in `.veyra/scopes.toml`. Add `--filter=blob:none` to download only the scope's files. |
| `git sparse-checkout set/add/list/disable` | `veyra sparse set [dirs] [--scope s] [--no-cone]` / `add` / `list` / `disable` | ✅ | Same `.git/info/sparse-checkout` and skip-worktree bits as Git (`git sparse-checkout list` agrees). `--no-cone` takes Git's gitignore-style patterns (last match wins). Refuses to hide files with local changes. |

## Paths

Every command that takes paths understands Git's pathspec magic (`git help glossary`, "pathspec"). Quote it: shells have
their own ideas about `!`, `*` and `(`.

| Path | Selects |
|---|---|
| `src`, `*.rs` | A file, a directory with everything in it, or what the pattern matches (`*` also matches `/`) |
| `src/`, `*/` | Only a directory: `a/` never means the file `a` |
| (an empty path) | An error, before anything happens: a script passes that if a variable isn't set. Use `.` for the current directory |
| `:!a`, `:^a`, `:(exclude)a` | Leaves out `a`, whatever the other paths select and in any order. If there are only such paths, everything else is meant: in the whole repository, or for `rm`, `clean` and `grep` in the current directory |
| `:/a`, `:(top)a` | `a` in the top directory of the repository, wherever you are. `:/` is everything |
| `:(icase)a` | `a` or `A` |
| `:(literal)a*` | The file `a*`, without wildcards |
| `:(glob)a/*` | `*` and `?` don't match `/`, but `**/` matches any directories |
| `:(top,exclude,glob)*.o`, `:!/a` | Combinations |
| `./:a` | A file whose name starts with a colon |

A pattern has to match files, not only their directory: leave out `':!*/build/*'`, not `':!*/build'` (as in Git).
Untracked directories are the exception: `clean` keeps those that such a pattern matches, and `':(exclude,glob)a/*'` also
leaves out what is deeper in `a`, as in Git.

What is left out is never touched. **Difference:** Git's `clean` deletes a whole untracked directory with the file in it
that should be left out, and `restore`, `checkout` and `add` replace such a file if a directory of that name has to go
there or the other way round. Veyra keeps the file, or refuses.

Not supported: `:(attr:…)`, and any magic in `submodule`, `rerere forget`, `ai resolve` and `intent suggest`. That is an
error before anything happens. `archive` takes magic in the top directory of the working tree only.

## Staging and committing

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git add <paths>` / `.` | `veyra add <paths>` (alias `stage`) | ✅ | Globs (`*.rs`) work even in PowerShell. As in Git, a path with wildcard characters also names the file or directory called exactly that, such as `"src/[id]/page.tsx"` (this goes for every command that takes paths). Paths can be left out with `':!a'`, see [Paths](#paths). A symbolic link is staged as a link, wherever it leads; paths through one (`linkdir/x`) are refused. Stages deletions, like Git 2.x. Named ignored paths are reported (exit 1) while the rest is still staged, like Git. |
| `git add -A` / `-u` | `veyra add -A [paths]` / `-u [paths]` | ✅ | Without paths, the whole repository, wherever you are. `-u` only stages files that are tracked already, also in the paths it is given |
| `git add -f` | `veyra add --force` | ✅ | Needed for ignored files. (Files marked skip-worktree aren't staged with it either: `add` names them and exits with 1, as in Git) |
| `git add -N` | `veyra add -N` / `--intent-to-add` | ✅ | Notes that a file is going to be added: `diff` and `commit -a` include it, `commit` doesn't |
| `git add -p` | `veyra add -p [paths]` | ✅ | `y`/`n`/`q`/`a`/`d`/`s` (split) per hunk, deletions and binary files as a whole. No hunk editing (`e`) yet. |
| `git rm [--cached] [-r] [-f] [-n] [-q] [--ignore-unmatch] [--sparse] [--pathspec-from-file=<file> [--pathspec-file-nul]]` | `veyra rm` (alias `remove`) | ✅ | Refuses files with changes unless `-f`; files that are already gone are just taken out of the index. `--cached` keeps the file, and refuses if what is staged is in neither the file nor HEAD. Files outside the sparse checkout, or marked skip-worktree, stay without `--sparse`. Removing a file in conflict resolves it. `-n` only shows what would be removed |
| `git mv` | `veyra mv` (alias `move`) | ✅ | Refuses files in conflict, and a destination below a file or inside of what is moved |
| `git restore <paths>` | `veyra restore <paths>` / `veyra discard <paths>` | ✅ | **Difference:** the old contents are checkpointed first, so `veyra undo` recovers them (see [What undo can restore](#what-undo-can-restore)). If one of the paths matches nothing, it is named and nothing is changed, as in Git. `-q` and `--pathspec-from-file=<file>` (with `--pathspec-file-nul`) as in Git. Not yet: `--overlay`, `--ours` / `--theirs`, `--merge`, `-p` |
| `git restore --staged` | `veyra restore --staged` / `veyra unstage` | ✅ | `--source`, `--worktree` supported. With `--worktree`, tracked files that HEAD (or the source) doesn't have are deleted, as in Git; untracked files stay. That is one operation for `veyra undo`, which also brings back what was staged, and it refuses if a file that would go can't be saved (see [What undo can restore](#what-undo-can-restore)). Resolves a file in conflict with HEAD's version, and leaves the other conflicts alone |
| `git commit -m … [-a] [--amend] [--allow-empty] [-q]` | `veyra commit …` | ✅ | `-q` / `--quiet` prints no summary, as in Git. `-F file` (`-F -` / `--file=-` reads standard input), `--no-edit`, or the editor (`GIT_EDITOR` / `core.editor`; its comment lines start with `core.commentChar` / `core.commentString`, `auto` included, and are dropped). `-m` and `-F` can't be combined, as in Git (usage error, exit 2) |
| `git commit [-o \| --only] [-i \| --include] <paths>` | `veyra commit … <paths>` | ✅ | Commits these files as they are now. What else is staged stays staged for the next commit, or with `--include` is committed, too. Refused during a merge or cherry-pick (`--include` works during a merge). During a revert, it commits them, and the revert is over. As in Git, hooks see only what is going to be committed |
| `git commit --dry-run [-a] [--amend]` | `veyra commit --dry-run …` | ✅ | Commits nothing and changes nothing (not the index, even with `-a`; no hooks, no editor, no journal entry). Lists what would be committed in `git status` layout, compared with HEAD (with `--amend`, with HEAD's parent), and exits 0 if there is something to commit, 1 if not, as in Git. Renames show as a deletion plus an addition, and untracked directories are listed file by file. |
| `git commit --trailer` | `veyra commit --trailer "K: v"` | ✅ | |
| — | `veyra commit --assisted-by "<tool>"` | ✅ | Adds `Assisted-by:`. Provenance is declared, never guessed. |
| — | `veyra commit --intent <id>` | ✅ | Adds `Intent:` |
| — | secret scan + intent check on commit | ✅ | `--allow-secrets`, `--no-verify` (or `-n`, as in Git) |
| `git commit -S` / `commit.gpgSign` | `veyra commit -S` / `--no-gpg-sign` | ✅ | OpenPGP, X.509 or SSH per `gpg.format` / `user.signingKey` (via gitoxide). Merges, cherry-picks and rebases are signed too when `commit.gpgSign` is set. |
| Git hooks | `pre-commit`, `prepare-commit-msg`, `commit-msg`, `post-commit`, `pre-push`, `post-checkout`, `post-merge`, `pre-rebase`, `post-rewrite` | ✅ | `core.hooksPath` respected. Hooks run through Git for Windows' `sh` on Windows. Never run in repositories you don't own. `--no-verify` skips them. |
| — | `veyra commit --smart` / `--split` [`--dry-run`] | ✅ | Optional AI (see `veyra ai`). `--smart` proposes a message you accept, edit or reject; `--split` proposes a sequence of commits for the staged change, by file or by hunk (hunks of one file can go to different commits), validated to cover every file and hunk exactly once before you see it. Each commit is a normal, undoable commit with an `Assisted-by:` trailer, and hooks and secret scanning still run. |

## History and inspection

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git log [revs] [-n N] [--oneline] [--all]` | `veyra log …` | ✅ | `-N` (e.g. `-2`), `-n N` and `--max-count=N` are equivalent. Last count wins. Which commits, in which order and how they are written: [below](#log-show-rev-list-and-reflog). `--json`. `--trailer Intent=<id>`. `--all` hides `refs/veyra/*`. |
| `git log A..B` / `A...B` / `^A B` / `A^!` | `veyra log A..B` … | ✅ | Every range of `git log`, several at once and with all options: `A..B` (in B but not in A), `A..`, `..B`, `A...B` (in only one of them), `^A` (not in A), `A^!` (only A), `A^@` (its parents), `A^-<n>` |
| `git log [revs] -- <paths>` | `veyra log [revs] -- <paths>` | ✅ | The commits that change these files or directories, with Git's default history simplification. Wildcards work as in Git. `--` is optional before paths that exist. With `--stat`, only files in the paths are listed. |
| `git log --graph` | `veyra log --graph` | ✅ | Topological order unless another is asked for, lanes drawn Veyra's own way, and one line for each commit unless another format is asked for (`--format`, `--pretty`) |
| `git log --stat` | `veyra log --stat` | ✅ | Diffstat after each commit, laid out like Git's on a non-terminal (80 columns); works with `--oneline`, `-n` and revisions. The root commit is compared with the empty tree; merges get no stat, as in plain `git log --stat`, unless `--first-parent` is there. With `--json`, each commit gains a `stat` object (`files_changed`, `insertions`, `deletions`, `files[]`), `null` for merges. Not combinable with `--graph`. Renames show as a deletion plus an addition, and `--stat=<width>` is not supported. |
| `git show [<object>…] [-s] [--format=<format>] [-- <paths>]` | `veyra show … [--stat]` | ✅ | Commits, ranges (`A..B`), tags (an annotated one with its message, and then what it is for), folders and files of a commit (`HEAD~2:src/main.rs`, printed byte for byte), several at once. With paths, only these files of a commit. `--stat` uses the same layout as `log --stat` |
| `git ls-tree` | see [Plumbing](#plumbing) | | |
| `git diff` / `--staged` / `<rev>` / `<a> <b>` / `a..b` / `a...b` / `a^!` | `veyra diff …` | ✅ | `a...b` is what `b` has changed since the two went apart, `a^!` what the commit `a` changed. `--stat`, `--name-only`, `--name-status`, `-U<n>`, `-- <paths>`. Hunks match `git diff`. `--staged` names files in conflict as unmerged, like Git. |
| `git blame [-L a,b]` | `veyra blame <file> [-L a,b] [--rev R] [--json]` | ✅ | Line attribution matches `git blame` |
| `git reflog [show] [<ref>]` / `list` / `exists`, `git log -g` | `veyra reflog …`, `veyra log -g` | ✅ | Where a branch, or HEAD, has been, with the options of `log`. `veyra op log` tells more: *every* operation, including staging and uncommitted files. `reflog expire` and `delete` are refused, because `undo` and lost commits need the reflog |
| `git shortlog [-s] [-n] [-e] [range]` | `veyra shortlog` | ✅ | Output matches `git shortlog`; `--json`. One range, written as for `log` |
| `git describe [--tags] [--long] [--always] [--dirty]` | `veyra describe` | ✅ | Same names as `git describe` |
| `git grep [-G \| -E \| -F \| -P] [-i] [-w] [-n] [-l] [-c] [--cached] [--full-name] [rev] [-- paths]` | `veyra grep` | ✅ | Searches the current directory unless paths say otherwise (`-- :/` for everything), and prints paths as they are written there, as in Git. `--full-name`, and always `--json`, gives them from the top of the repository. `--name-only` is `-l`, as in Git. Exits 1 when nothing matches, like Git. How patterns are read is [below](#patterns) |
| `git bisect start/good/bad/skip/run/log/visualize/reset` | `veyra bisect …` | ✅ | Picks the commit that splits the candidates most evenly, merges included. `run`: exit 0 good, 125 skip, 1–127 bad. Every step is journaled. The session is Git's (`BISECT_*` files, `refs/bisect/*`), so either tool can continue or reset it. `visualize` (`view`) prints the `log` of the commits that are left, with its options, and opens no window. |
| `git format-patch [-o dir] [--stdout] <range>` | `veyra format-patch` | ✅ | mbox files that `git am` applies |
| `git apply [--cached\|--index] [--check] [-R]` | `veyra apply` | ✅ | Git and plain unified diffs. Hunks apply at their position or where their context matches exactly, never fuzzily; nothing is written unless every file applies. Binary patches are refused. Journaled. |
| `git am <mbox>…` | `veyra am` | ✅ | Reads `git format-patch` output (author, date, subject, body); one journaled commit per patch |
| `git notes add/append/show/list/remove [--ref R]` | `veyra notes …` | ✅ | Git's notes layout (`refs/notes/commits` by default); `git notes show` reads Veyra's notes. `add`/`append` take `-m` / `--message` and `-F file` (`-F -` reads standard input), several of them becoming paragraphs in command-line order, cleaned like Git (trailing whitespace and surplus blank lines go, `#` lines stay); an empty note adds no note |
| — | `veyra diff --semantic` / `--functions` [`--json`] | ✅ | Functions, methods, classes and types that were added, removed, modified, had their signature changed, were only reformatted, or renamed (renames need a token-identical, non-trivial body). Rust, TypeScript/TSX, JavaScript, Python, Go, Java, C, C++, C#, Ruby, PHP, Kotlin, Swift, Scala, Bash, Lua and Elixir (Tree-sitter). Other files are listed as unsupported. |

### `log`, `show`, `rev-list` and `reflog`

These options are Git's. `log` and `rev-list` take all of them, and `reflog` and `log -g` those that have a meaning for a list of
entries. `show` takes revisions and ranges, and the last row:

| What | Options |
|---|---|
| Where to start | Revisions and ranges, `--all`, `--branches[=<pattern>]`, `--tags[=…]`, `--remotes[=…]`, `--glob=…`, `--exclude=…`, `--not`, `--no-walk[=unsorted]` |
| Which commits | `-n`, `--skip`, `--since` (`--after`), `--until` (`--before`), `--author`, `--committer`, `--grep`, `--all-match`, `--invert-grep`, `-i`, `-E`, `-F`, `-P`, `--basic-regexp`, `--merges`, `--no-merges`, `--min-parents`, `--max-parents`, `--first-parent`, `--ancestry-path[=<commit>]`, `--boundary` |
| For `A...B` | `--left-right`, `--left-only`, `--right-only`, `--cherry-pick`, `--cherry-mark`, `--cherry` |
| Order | `--reverse`, `--date-order`, `--author-date-order`, `--topo-order` |
| How they are written | `--format`, `--pretty` (also names from `pretty.<name>`), `--oneline`, `--date`, `--relative-date`, `--abbrev-commit`, `--abbrev=<n>`, `--decorate[=short\|full\|auto\|no]`, `--decorate-refs`, `--decorate-refs-exclude`, `--show-signature`, `--notes`, `--mailmap`, `--source` (`log`), `--color` |

Patterns are read [as for `grep`](#patterns). `--grep` also looks in the notes that are shown. With colours, a commit that is written
in several lines shows what `--author`, `--committer` and `--grep` found, in the colour of `color.grep.matchSelected` or
`color.grep.match`. `--since` and `--until` take what Git takes, such as `2026-12-24`, `yesterday`,
`"2 weeks ago"` or `"last friday"`. The settings `log.date`, `log.decorate`, `log.abbrevCommit`, `log.showSignature`, `log.mailmap`,
`format.pretty`, `core.abbrev`, `core.notesRef`, `notes.displayRef` and `i18n.logOutputEncoding` count, too, and `color.diff` or else
`color.ui` for the colours.

With `--json`, `log` and `show` print one array of commits. `reflog` and `log -g` print the same, and each commit has a `reflog` with
`selector`, `name`, `email`, `time` and `message`. `rev-list` has no `--json`.

As with Git, the names of branches and tags are only next to a commit if the output goes to a terminal, or with `--decorate`.

### Patterns

`grep` reads patterns as Git does:

| Option | Setting (`grep.patternType`) | A pattern is |
|---|---|---|
| `-G`, or none | `basic` | A basic one: `+ ? \| ( ) {` are plain characters, and mean something with a backslash (`one\\|two`) |
| `-E` | `extended` | An extended one, the other way round (`one\|two`) |
| `-F` | `fixed` | Plain text |
| `-P` | `perl` | Written as in Perl, with `\d`, `(?=…)` and the like. What Veyra 1.3 read works here |

The last option counts, then the setting, then `grep.extendedRegexp=true`. Each line of a pattern is one of its own.

`\w`, `\b`, `[[:alpha:]]`, `.` and `-i` know the letters of all languages on every system; with Git, that depends on the locale.
On macOS, Git uses the system's own library, which reads `\d`, and `\w`, `\b`, `\<` and `\1` after `-E`, in another way. Veyra
reads them there as Git does on Linux and Windows.
In a line that isn't UTF-8, Veyra looks at every character, as Git does on Windows. On Linux and macOS, Git finds less in such a line.
A pattern that Git's own library would refuse on some systems, such as `a**`, works. If a pattern has so many ways to match
that it would take forever, `grep` stops with an error. With `-w`, Git only tries the longest match at each place, and
Veyra the others, too.

## Branches

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git branch` / `-a` / `-v` | `veyra branch` / `branch list` | ✅ | `--json` |
| `git branch --show-current` | `veyra branch --show-current` | ✅ | Prints the branch name even before the first commit. Detached HEAD prints nothing. With `--json`, the `branch` field is the name or `null`. |
| `git branch <name> [start]` | `veyra branch <name>` / `branch create <name>` | ✅ | A branch literally named `list`, `create`, … needs the `create` form |
| `git branch -d` / `-D <name>…` | `veyra branch -d/-D <name>…` / `branch delete [--force] <name>…` | ✅ | One `veyra undo` restores all of them. If one can't be deleted, the others are, as in Git, and the exit code is 1. As in Git, a branch that is checked out, being rebased or being bisected in any worktree isn't deleted |
| `git branch -m` | `veyra branch -m` / `branch rename` | ✅ | Keeps the reflog and `branch.<name>.*` upstream config |
| — | `veyra branch stale [--days N]` | ✅ | Age + merged status |
| — | `veyra branch cleanup [--dry-run]` | ✅ | Deletes local branches fully merged into the default branch, except those that a worktree uses. `veyra undo` restores them. |
| — | `veyra branch compare <branch> [base]` | ✅ | Ahead/behind, merge base, changed files and a suggestion. `--json`. |
| — | `veyra branch graph` | ✅ | The branch tree by commit ancestry (not names), with ahead/behind counts |
| — | `veyra branch explain [name]` | ✅ | Base, ahead/behind, areas touched, predicted conflicts (in-memory merge, writes nothing), suggested action |
| `git switch <b>` / `-c` / `--detach` / `-` | `veyra switch …` | ✅ | Refuses to overwrite local changes, and as in Git, also while a merge, cherry-pick, revert, rebase or `am` is in progress (see [What is in progress](#what-is-in-progress)). `--force` checkpoints first, and ends a merge, cherry-pick or revert. As in Git, an ignored file is overwritten if the other commit has a file there. **Difference:** it is saved first. Creates tracking branches from `origin/<b>`. |
| `git checkout <b>` / `-b` / `[<commit>] [--] <paths>` | `veyra checkout …` | ✅ | Prefer `switch` and `restore`. As in Git, `checkout <b>` ends a merge, cherry-pick or revert that is in progress (see [What is in progress](#what-is-in-progress)), and `checkout <commit> -- <paths>` also stages the files and leaves files alone that the commit doesn't have, while `restore --source=<commit> <paths>` changes only the working tree and deletes those. **Difference:** the old contents are checkpointed first, and ignored, excluded and very large files, which checkpoints don't have, are overwritten only with `--force` |

## Merging and rewriting

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git merge [<rev>] [--ff \| --no-ff \| --ff-only] [--no-edit] [-m] [-F file]` | `veyra merge …` | ✅ | `merge.ff` sets the default. The message names what is merged as Git's does. Fast-forward, clean 3-way merge, or conflicts written exactly like Git (markers + index stages + `MERGE_HEAD`). `-m` (repeatable) and `-F` become paragraphs in command-line order, cleaned like Git; `-F -` reads standard input; an empty message is refused before merging |
| `git merge -s ours\|subtree`, `-X ours\|theirs\|subtree=<dir>`, `git merge A B C` | `veyra merge -s …` / `-X …` / `veyra merge A B C` | ✅ | `-s ours` keeps our tree; `-X ours/theirs` decides conflicting hunks; subtree merges find (or are told) the directory; an octopus merge with any conflict is refused before anything changes |
| `git merge --squash <rev>…` | `veyra merge --squash` | ✅ | Changes index and files as the merge would, but doesn't commit. The next `commit` gets a message that lists the commits, and isn't a merge |
| `git merge --quit` | `veyra merge --quit` | ✅ | Forgets the merge. Index and files stay as they are |
| `git merge --abort` / `--continue` | `veyra merge --abort` / `--continue` | ✅ | Abort replays the operation log. If Git began the merge, or if changes were put aside for it, it leaves edits in other files alone, as Git does. What `--autostash` had put aside comes back (see [Autostash](#autostash)). **Difference:** a file that the merge changed and that was edited since goes back to HEAD's version, too, where Git refuses; `undo` brings the edit back |
| `git reset [--soft\|--mixed\|--hard] [rev]` | `veyra reset …` | ✅ | Ends a merge, cherry-pick or revert that is in progress. During a merge, `--soft` can't go to another commit, as in Git (see [What is in progress](#what-is-in-progress)). **Difference:** `--hard` checkpoints first (see [What undo can restore](#what-undo-can-restore)) |
| `git reset [rev] [--] <paths>` | `veyra reset [rev] [--] <paths>` / `unstage` | ✅ | Makes what is staged for the paths match HEAD, or the commit or tree. The files and the branch stay as they are |
| `git cherry-pick [-x] [-n] [-m N]` | `veyra cherry-pick` | ✅ | Keeps the original author. Conflicts leave `CHERRY_PICK_HEAD` like Git. Several commits use Git's `.git/sequencer`, so `--continue` / `--skip` / `--abort` / `--quit` work from either tool, and the options count for the rest, too. `--quit` forgets what is left, and changes nothing else. |
| `git revert [-n] [-m N]` | `veyra revert` | ✅ | The safe way to reverse pushed commits. `--continue` / `--skip` / `--abort` / `--quit`, `--no-edit`, sequences shared with Git. |
| `git rebase [<upstream>] [--onto X] [--fork-point \| --no-fork-point] [--autostash]` | `veyra rebase` | ✅ | Defaults to the branch's upstream. Then, as in Git, commits are left out that the upstream had once and dropped (after a force push, for example), by its reflog. Veyra names them, with `-q`, too, and the todo list of `-i` has them as comments. `--no-fork-point` or `rebase.forkPoint=false` keeps them. `--continue` / `--skip` / `--abort`, and `--quit`, which forgets the rebase and leaves HEAD detached where it is. State lives in Git's `.git/rebase-merge`, so a rebase started by either tool can be continued or aborted by the other. What `--autostash` had put aside comes back at the end (see [Autostash](#autostash)). `veyra undo` restores the pre-rebase branch. |
| `git rebase -i` | `veyra rebase -i <upstream>` | ✅ | `pick`, `reword`, `edit`, `squash`, `fixup`, `drop`, `exec`, `break` (and their one-letter forms), plus reordering. Uses `GIT_SEQUENCE_EDITOR` / `sequence.editor`, then the commit editor. |
| `git rerere` / `rerere forget` / `rerere clear` | `veyra merge resolutions [status\|list\|forget <path>\|clear\|enable [--auto-stage]\|disable]` (alias `veyra rerere …`) | ✅ | Git's own `.git/rr-cache` format and conflict ids: resolutions recorded by Veyra are replayed by Git and vice versa. Enabled by `rerere.enabled` (or an existing rr-cache). Replays apply to merges, cherry-picks, reverts, rebases and stash applications, slightly shifted conflicts included; `rerere.autoUpdate` stages them. Every replay is reported. |
| — | structural merge (automatic in `merge`, `pull`, `cherry-pick`, `revert`, `rebase`, `stash apply/pop`) | ✅ | When Git's line merge conflicts but the two sides changed *different* top-level symbols, Veyra merges the file symbol by symbol. It refuses on syntax errors, same-symbol edits, delete-vs-modify and reorders on both sides, and re-parses the result. Every resolution is printed, and recorded as a `Veyra-Structural-Merge:` trailer. `veyra.structuralMerge` = `true` · `stage` (resolve, then stop for review) · `false`. |
| — | `veyra merge <branch> --assist` / `veyra ai resolve [paths]` | ✅ | AI-proposed resolutions for the conflicts that remain after structural merge and rerere. Proposals that still contain markers or don't parse are discarded; the rest are shown as a diff with a confidence level. Accepting stages the file (journaled, so `veyra undo` restores the conflict). `--yes` accepts only *high*-confidence proposals; uncertain ones always need a person. |

### Autostash

With `--autostash` (or `merge.autoStash`, `rebase.autoStash`), `merge`, `rebase` and `pull` put uncommitted changes aside while
they work. (Without it, `rebase` refuses if there are any, and `merge` only if they are in the way.) When everything is done,
the changes come back. They also do after a stop on a conflict, no matter if Git or Veyra began it:

| What ends the merge or rebase | Where the changes go |
|---|---|
| `merge --abort`, `merge --continue`, `commit`, `rebase --abort`, and `rebase --continue` or `--skip` at the end | Into the files, unstaged (new files staged). If they conflict, or can't be applied, into the stash list |
| `reset` with or without `--hard`, `stash`, `checkout <branch>`, `switch --force` (merges only: none of them ends a rebase), `merge --quit`, `rebase --quit` | Into the stash list, as `autostash` |

If the stash list can't be written either, Veyra names the commit that has them, and tries again with the next `commit`,
`reset`, `switch` or `merge`.

**Differences:** `rebase --autostash` is refused during a merge, cherry-pick or revert, while Git puts its changes aside and ends
it. If there is nothing to rebase, what is staged stays staged.

### What is in progress

After `git merge --no-commit`, or when a merge stopped on a conflict, the next commit concludes the merge: it gets both
parents. The same goes for a cherry-pick or revert, whose message and author the commit gets. So a command that puts the
changes elsewhere, or goes to another branch, either ends it or refuses, as in Git:

| Command | With a merge, cherry-pick or revert in progress |
|---|---|
| `stash` | Ends it. Its changes are in the stash entry. If there is nothing to stash, it goes on |
| `switch <branch>`, `switch --detach <commit>` | Refuses, also during a rebase or `am` |
| `checkout <branch>`, `checkout <commit>`, `bisect` when it checks out a commit | Ends it. What is staged stays staged, and a rebase goes on |
| `switch -c <new>`, `checkout -b <new>` | **Difference:** goes on with it on the new branch, if that starts at the same commit. Otherwise like `switch` and `checkout` without the option |
| `switch --force`, `checkout --force` | Ends it |
| `reset`, `reset --hard` | Ends it. Nothing stays staged |
| `reset --soft <commit>` | Ends a cherry-pick or revert. What is staged stays staged. During a merge, it refuses |
| `merge`, `pull` | Refuse |
| `rebase --continue`, if it was begun where a rebase stopped | Refuses. (It also refuses if there are changes that aren't staged) |
| `rebase --skip`, `rebase --abort` | End it, and discard its changes |

Before `stash`, `switch`, `checkout`, `bisect` and `reset --soft <commit>`, files in conflict have to be resolved, except for a
new branch at the same commit, and with `--force`. Except with `--force`, these commands say so when they end something. `undo`
goes back to it.

`checkpoint restore` changes files only, so what is in progress goes on, and the next commit is part of it, with the files of the
checkpoint. It says so. `veyra merge --abort` goes back to before the merge, and `veyra merge --quit` ends it but leaves the files as
they are. The same goes for a cherry-pick, revert or rebase.

## Undo, recovery and checkpoints (Veyra-only)

| Command | Status | What it does |
|---|---|---|
| `veyra undo [--dry-run] [--force] [--op <id>]` | ✅ | Undoes the latest operation: any Veyra command, or a change made with plain git. Touches only what that operation changed, and refuses if those things changed again (unless `--force`, which is itself undoable). |
| `veyra undo commit` | ✅ | The same, but checks that the last operation really is a commit (≈ `git reset --soft HEAD~1`) |
| `veyra redo [--force]` | ✅ | Re-applies the last undone operation |
| `veyra op log [-n N] [--all] [--json]` | ✅ | The operation journal, newest first, with `← undo` / `← redo` markers |
| `veyra op show <id>` | ✅ | Refs, HEAD, stash entry, index and file changes of one operation. `U` marks a file that it left in conflict. |
| `veyra op restore <id> [--before]` | ✅ | Makes the whole repository match that moment |
| `veyra op prune --older-than 30d` | ✅ | Retention (the newest 20 are always kept) |
| `veyra checkpoint [-m msg]` | ✅ | Snapshots tracked and untracked, non-ignored files. No commit, index untouched, never pushed. |
| `veyra checkpoint list / diff <id> / restore <id> [paths]` | ✅ | `restore` takes a fresh checkpoint first. It restores files only, and [what is in progress](#what-is-in-progress) goes on. `restore --json` prints what it did |
| `veyra checkpoint enable / disable` | ✅ | Toggles `veyra.autoCheckpoint` (snapshot on *every* command) |
| `veyra checkpoint watch --interval 10m` | ✅ | Foreground timer, no daemon |
| `veyra checkpoint prune --older-than 14d` | ✅ | |
| `veyra stash [push] [-m] [-u] [-k \| --keep-index] [--] [<paths>]` / `list` / `show [-p]` / `apply [--index]` / `pop` / `drop` / `clear` (aliases `shelve`, `unshelve`) | ✅ | Same `refs/stash` structure and reflog as Git: `git stash` and `veyra stash` see each other's entries. As in Git, `stash` ends a merge, cherry-pick or revert that is in progress (see [What is in progress](#what-is-in-progress)). With paths, only these files are put away, and a merge goes on. A conflicted pop keeps the entry. `veyra undo` brings back entries that were dropped. **Difference:** with changes outside the sparse checkout, `apply` and `pop` refuse |
| `veyra clean -f [-d] [-n] [paths]` | ✅ | Without paths, removes the untracked files in the current directory, and with `-d` also the untracked directories there. With paths, removes everything untracked that they select, with or without `-d`. Like `git clean`, but the files are checkpointed first, so `veyra undo` brings them back, except those that `veyra.checkpointExclude` leaves out, which are named. Ignored files are never removed (no `-x` yet). |

### What undo can restore

Before a command changes files, Veyra takes a checkpoint of the tracked and untracked files. Some files aren't in it:

| File | When a command is about to overwrite or delete it |
|---|---|
| Ignored | It is saved first, and `undo` restores it. `checkout <commit> -- <paths>` still needs `--force` |
| Over `veyra.checkpointMaxFileSize` (20 MiB) | The same |
| Matches `veyra.checkpointExclude`, or is over 512 MiB | It is never saved. If the command is there to discard changes (`restore`, `discard`, `checkout -- <paths>`, `reset --hard`, `merge --abort`, `clean -f`, `rm -f`, `apply` of a change to the file, or anything with `--force`), it goes ahead and names the files that `undo` can't restore. Otherwise (`switch`, `merge`, `pull`, `rebase`, `cherry-pick`, `revert`, `stash pop`, `apply` of a new file, `restore --source` over an ignored file, `restore --staged --worktree`, …) it refuses before it changes anything |

`undo` and `redo` check files that aren't in checkpoints, too, and refuse if you changed them since; `--force` saves them
first if possible. What `undo` can't restore, it leaves as it is and names.

`undo`, `redo`, `op restore` and `checkpoint restore` delete a file only if the operation log proves that it wasn't there at
that time. Others stay, also if they were ignored then and aren't now, or were staged since, and are named.

Contents are saved the way Git stores files, and written the way Git checks them out. So with `core.autocrlf=true`, an
untracked or ignored file that had LF line endings comes back with CRLF, as with `git stash -u`.

They also restore what was in progress: a merge, rebase, cherry-pick, revert, `am` or bisection that had stopped can be
continued or aborted again, with Veyra or Git, and what a command started is no longer in progress after `undo`. If something
else is in progress by then, they refuse. With `--force`, they replace it, which can be undone, too.

And they restore the list of stash entries, also after `git stash drop` or `git stash clear`. Entries that were added since
stay. `undo` of `git stash` puts the changes back into the files, or keeps the entry if they don't fit there. The list is
the same in all worktrees, and `undo` doesn't take back an entry that Git made in another one. In records from before 1.3.38,
there is only the newest entry.

`worktree remove` deletes a whole directory, as Git does. `undo` brings it back, with the ignored files in it, but not:

* files that match `veyra.checkpointExclude` or are over 512 MiB;
* directories with only ignored files (`node_modules`, `target`), if there are more than 5000 files in them, or more than
  10 times `veyra.checkpointMaxFileSize` (200 MiB). The small ones are saved first;
* repositories in it, such as submodules and clones, empty directories, and with `core.symlinks` off, links and
  junctions. (What they point to is never touched. With it on, a junction comes back as a symbolic link.)

It names these before it deletes them. `undo` refuses if there is something at that place now, or if the branch is gone,
has moved or is checked out elsewhere. `undo` of `worktree add` removes the worktree, unless something changed in it.

`undo` can't take back what isn't in the operation log: configuration (`config`, `remote`, `submodule init`, upstream
branches; but the settings of a deleted branch come back with it), recorded resolutions, a fetch that only wrote `FETCH_HEAD`, and what `push` did to a remote. It says so when it passes over such a command.

`mv` of a directory also moves the ignored files in it, and doesn't save them. `undo` moves the tracked files back and leaves
the ignored ones where they are.

An overwritten ignored file can hold secrets, such as a `.env`. The copy is a Git object that only `refs/veyra/keep` and
the journal in `.git/veyra` refer to. No Veyra command sends either, and neither do Git's `push`, `push --all` and `push --tags`.
But Git's `push --mirror`, `clone --mirror` and `bundle create --all` send all refs, with checkpoints and these copies, and
whoever can read `.git` can read them. To keep a file from ever being saved, add it to `veyra.checkpointExclude`:

```sh
git config --add veyra.checkpointExclude .env
```

To delete the copies that there are, forget the whole journal with its checkpoints (nothing can be undone afterwards), and
let Git delete what it no longer needs:

```sh
rm .git/veyra/oplog.jsonl
git update-ref -d refs/veyra/keep
git gc --prune=now
```

`veyra op prune --older-than 14d` followed by `git gc` does that for older operations only.

## Worktrees and submodules

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git worktree add/list/remove/prune` | `veyra worktree add <path> [branch] [-b new] [-d \| --detach]` / `list` / `remove [--force]` / `prune` | ✅ | Via gitoxide. Each linked worktree has its **own** operation log and keep ref, so `veyra undo` there only touches that worktree. `add`, `remove` and `prune` are recorded where they run, and can be undone there (see [What undo can restore](#what-undo-can-restore)). |
| `git submodule status/init/update/add/foreach` | `veyra submodule [status]` / `init` / `update [--init] [--recursive]` / `add <url> [path]` / `foreach <cmd>` | ✅ | Submodules are cloned into their path (Git's embedded layout). Relative URLs resolve against `origin`. |

## Remotes

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git remote [-v]`, `add`, `remove` | `veyra remote …` | ✅ | |
| `git fetch [<remote> [<refspec>…]]` | `veyra fetch [-p \| --prune] [--depth N] [--unshallow]` | ✅ | The remote can be a URL or a path, and a refspec a branch, `tag <name>`, `<from>:<to>`, `+…` or `^…`. Lists what it updated, and writes `FETCH_HEAD`. `--prune` (or `fetch.prune`, `remote.<name>.prune`) deletes the refs of branches that are gone there. If a ref can't be updated, the others are, and `fetch` exits with 1. Refuses to touch the branch that is checked out. In a partial clone, fetches keep the filter |
| `git pull [<remote> [<refspec>…]]` | `veyra pull [-r \| --rebase \| --no-rebase] [--ff \| --no-ff \| --ff-only] [--autostash] [--prune]` | ✅ | Fetches, and then moves on to what is there, merges or rebases. If both sides have new commits, it needs to know which: from the options, `branch.<name>.rebase`, `pull.rebase` or `pull.ff`. Otherwise it stops after the fetch, as in Git. `--rebase=merges` and `--rebase=interactive`, also from the settings, are refused if there is something to rebase |
| `git push [remote] [refspec…]` | `veyra push` | ✅ | Implemented on gix's transport (HTTPS, SSH, local). Supports `-u` (for every branch that is pushed), `--tags`, `--delete`, `+refspec`, `--force`, `--force-with-lease[=<ref>[:<commit>]]`, `--no-force-with-lease`, `--dry-run` / `-n` (sends nothing, sets no upstream, leaves no journal entry), `--no-verify`. Credential helpers are used. Changed blobs are sent as deltas against their previous version (a thin pack, like `git push --thin`). `[rejected]` means that Veyra didn't try, and `[remote rejected]` that the remote refused. Then `push` also shows what the remote wrote (`remote: …`). With `--json`, `result` and `reason` say the same for each ref, and `remote_says` has these lines. Without a refspec, `remote.<name>.push` says what is pushed (`*`, `:` and `^…` in it are refused), or else `push.default` says where the current branch goes, as in Git (`matching` is refused). By default (`simple`), that is the branch of the same name. If the upstream has another name, `push` refuses and names the commands to choose from. A branch without an upstream is pushed, too, while Git refuses. If one of the names is wrong, nothing is pushed at all, as in Git: a source or a name to delete that doesn't exist, the same destination twice, or an invalid refspec. A short name such as `x` stands for the branch or tag that the remote has under it, as in Git; if it has both, `push` refuses, and `refs/heads/x` or `refs/tags/x` says which one is meant. A tag that the remote has only moves with `--force`. `--force-with-lease` also protects a branch that is deleted, and still counts together with `--force` (in Git it doesn't). With `=<ref>` it is only for that branch or tag, and `=<ref>:<commit>` says what the remote must have there (`=<ref>:` that it must not be there yet). |
| `git ls-remote [-b \| --branches \| --heads] [-t \| --tags] [remote\|url]` | `veyra remote refs` (alias `veyra ls-remote`) | ✅ | Same output as `git ls-remote`; `--json` |
| — | `veyra sync [--push]` | ✅ | Fetch, then fast-forward, or rebase onto the upstream if both sides moved (also if that is a branch here, and then nothing is fetched; without what the upstream dropped, like `rebase`, unless `rebase.forkPoint` is `false`). Refuses with uncommitted changes. Pushes only with `--push`, to where `veyra push` does. If that refuses, `sync --push` refuses before it fetches. |

## Tags and releases

| Git | Veyra | Status | Notes |
|---|---|---|---|
| `git tag` / `<name> [rev]` / `-a -m` / `-F file` / `-s` / `-d` / `-f` | `veyra tag …` / `tag create\|delete\|list` | ✅ | `-s` (or `tag.gpgSign`) signs. Annotated tags have a tagger. `-m` (repeatable, one paragraph each) or `-F` (`-F -` reads standard input) makes an annotated tag; both drop comment lines (`#`, or `core.commentChar` / `core.commentString`) and surplus whitespace like Git, and they can't be combined. `-d` takes several names, like `branch -d` |
| `git verify-commit` / `git verify-tag` | `veyra verify commit [rev]` / `veyra verify tag <name>` | ✅ | Uses Git's verification config (`gpg.ssh.allowedSignersFile`, `gpg.program`, …) |
| — | `veyra release notes [range]` | ✅ | Markdown notes since the last version tag, grouped by Conventional Commits type, breaking changes first; `--json` |
| — | `veyra release prepare <version> [--dry-run] [-s] [--force]` | ✅ | Preflight (tag is new, clean tree, changes since the last release; warnings for non-semver versions, not on the default branch, unpushed, unsigned, no test attestation), then an annotated tag with the release notes. Journaled. |
| — | `veyra release verify <tag>` | ✅ | Tag signature, signature status of every commit in the release, attestations; exits non-zero on a bad signature |

## Diagnostics, security and intent (Veyra-only)

| Command | Status | What it does |
|---|---|---|
| `veyra doctor [--full] [--json]` | ✅ | PASS/WARN/FAIL with evidence for identity, integrity, in-progress ops, storage, large files, secrets, branches, journal and compatibility. `--full` also rehashes and parses every object, verifies pack checksums and checks connectivity. Exits non-zero on FAIL. |
| `veyra security scan [--staged \| --rev R] [--json]` | ✅ | Built-in and custom rules, redacted output, fingerprints. Exits non-zero on high-confidence findings. Reads UTF-8 and UTF-16. Text files over 1 MiB aren't scanned, and named on stderr. |
| `veyra security allow <fingerprint>` | ✅ | Allowlists a reviewed false positive in `.veyra/secrets.toml` |
| `veyra intent create --title … [--guard-path G --guard-contains T]` | ✅ | Writes `.veyra/intents/<id>.toml`. `G` is a glob, or exactly the path of a file (`src/[id]/page.tsx`). Warns if it matches no file. |
| `veyra intent list / show / verify [--staged\|--rev] / close / log` | ✅ | `verify` exits non-zero on violations |
| `veyra explain <git command…>` | ✅ | What it does, risk, recovery, Veyra equivalent |
| `git fsck [--full]` | `veyra doctor [--full]` | ✅ | `--full` reads back every object (blobs too), verifies packs and connectivity; objects a partial clone left on the remote and history cut off by a shallow clone are expected, not errors |
| `git count-objects -v` | `veyra storage stats [--json]` | ✅ | |
| `git gc` / `git maintenance run` | `veyra maintenance run [--prune-expire 2w]` | ✅ | Packs loose objects (Veyra's own pack writer, indexed by gitoxide), then does what `maintenance prune` does. Objects that nothing needs are packed first, too, and packs are never rewritten, so those stay until `git gc` deletes them. To delete them without Git, run `veyra maintenance prune` before they are packed. |
| `git prune` | `veyra maintenance prune [--expire 2w] [-n]` | ✅ | Deletes loose objects that are older than the grace period and that nothing needs. See [What prune keeps](#what-prune-keeps). |
| — | `veyra serve [--port 7420] [--no-open]` | ✅ | A local, read-only web viewer: history with signature status, AI-assistance, intents, attestations, notes and per-file semantic changes; the undo journal with your current position; checkpoints with restore commands; intents and whether their guards hold; impact analysis; the branch tree. Binds to 127.0.0.1 only, needs the one-time key in the printed link (kept in the URL fragment), rejects foreign `Host` headers, and serves GET only. |
| — | `veyra impact [--staged \| --commit R \| --branch [BASE]] [--tests] [--history N] [--json]` | ✅ | Changed symbols; files that import a changed file or mention a changed symbol (high / medium / low confidence, with the evidence for each); tests to run (tests among the dependents, tests named after changed files, in-file Rust tests); files usually changed together; a risk score with its reasons; and the analysis' limitations. Deterministic: no AI involved. |
| — | `veyra verify --history [--rev R] [-n N]` | ✅ | Signature status of every commit (good / bad / unsigned) |
| — | `veyra attest run [--sign] -- <cmd>` / `attest review [--reject] [--sign]` / `attest list` | ✅ | in-toto v1 Statements in Git notes (`refs/notes/veyra/attestations`), shareable with `veyra push origin refs/notes/veyra/attestations` |
| — | `veyra verify --provenance [--rev R]` | ✅ | Lists a commit's attestations and checks their signatures |
| — | `veyra ai [status]` / `ai configure [--provider anthropic\|command] [--model M] [--effort E] [--command CMD] [--global]` / `ai disable` | ✅ | Off by default. `anthropic` uses the Claude API (default model `claude-opus-5-5`; the key comes from `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` and is never stored). `command` runs any local model: the request arrives as JSON on stdin, the answer is read from stdout. |
| — | `veyra ai explain [REV\|--staged]` / `ai review [scope]` / `ai summarize [RANGE]` / `ai risks [scope]` | ✅ | Explanations, reviews (findings with severity and location, `--json`), PR/release summaries, and risk assessments built on the deterministic `impact` report. Every request is scanned for secrets first (nothing is sent if one is found), and `--dry-run` prints exactly what would be sent. |
| — | `veyra intent suggest <paths> [--dry-run]` | ✅ | An AI-proposed intent with guards. Guards the current code doesn't satisfy are dropped before you see the proposal; you approve it before it's written. Verification stays deterministic. |
| — | `veyra analyze [--migration] [--infra] [scope] [--fail-on high\|medium\|low] [--json]` | ✅ | Deterministic risk rules for what a change *adds*: SQL (DROP/TRUNCATE, DELETE/UPDATE without WHERE, NOT NULL without default, blocking index builds, renames, type changes…), ORM migrations (Rails, Django, Alembic, Knex), Terraform (destroyed resources, open ingress, public buckets, wildcard IAM, disabled protection/encryption), Kubernetes (privileged, host namespaces, root, `:latest`, zero replicas), Dockerfiles and CI workflows. Repository rules, [plugins](PLUGINS.md) (`--trust-plugin <id>`, `--revoke-plugin`, `--no-plugins`) and `disable = [...]` in `.veyra/analyzers.toml`. `--fail-on` makes it a CI gate. |

To see `impact`, `analyze`, `diff --semantic` and commit signatures on every pull request, use the
Veyra review GitHub Action: [CI.md](CI.md).

### What prune keeps

`veyra maintenance prune` keeps all that `git prune` keeps, and more. In every worktree, also in locked ones and in those whose
folder is gone, it keeps what these name, with everything behind it:

* `HEAD`, all refs and all reflogs, and the index: what is staged, and the sides of conflicts that were resolved.
* The files about what is in progress (a merge, rebase, cherry-pick, revert, `am` or bisection), such as an autostash or the list
  of a rebase, and notes such as `ORIG_HEAD` and `FETCH_HEAD`. Git deletes most of what only these name.
* Veyra's journal, so `undo`, `redo` and `checkpoint restore` work as before.
* Objects that are younger than the grace period, and what those need, even if that is older.
* The commits at the end of a shallow clone.

If an object is missing or damaged, or a file can't be read, it isn't certain what else is in use. Then `prune` says what is
wrong, deletes nothing, and exits with 1. `--dry-run` lists what would be deleted.

As in Git, `prune` doesn't know about other repositories that borrow objects from this one (`git clone --shared` or
`--reference`). Don't prune a repository that others borrow from.

## Plumbing

Plumbing commands keep their Git names at the top level (hidden from the main help).

| Git | Veyra | Status |
|---|---|---|
| `git rev-parse <spec>` | `veyra rev-parse [--short]` | ✅ |
| `git cat-file -t/-s/-p` | `veyra cat-file` | ✅ |
| `git hash-object [-w]` | `veyra hash-object` | ✅ (applies the clean filter inside a worktree, like Git) |
| `git rev-list …` | `veyra rev-list` | ✅ (the options [above](#log-show-rev-list-and-reflog), and `--count`, `--objects`, `--no-object-names`, `--parents`, `--children`, `--timestamp`, `--header`, `--no-commit-header`, `--graph`, `--quiet`, `--stdin`). It is for scripts, so `--decorate`, `--source`, `--notes` and `--mailmap` are refused, as in Git, and no settings count |
| `git ls-files [-s]` | `veyra ls-files` | ✅ |
| `git ls-tree [-r] [-t] [-d] [-l] [-z] [--name-only] [--full-name] [--full-tree] <tree> [paths]` | `veyra ls-tree` | ✅ |
| `git show-ref` | `veyra show-ref` | ✅ |
| `git write-tree` | `veyra write-tree` | ✅ |
| `git commit-tree <tree> [-p P]… -m M` | `veyra commit-tree` | ✅ (signs when `commit.gpgSign` is set) |
| `git update-ref [-d] <ref> <new> [<old>]` | `veyra update-ref` | ✅ (journaled, so undoable) |
| `git for-each-ref [--format] [patterns]` | `veyra for-each-ref` | ✅ (`%(refname[:short])`, `%(objectname[:short])`, `%(objecttype)`, `%(subject)`, `%(upstream[:short\|:track\|:trackshort])`, `%%` and `%0a`; any other field is an error) |
| `git merge-base [--is-ancestor] A B` | `veyra merge-base` | ✅ |
| `git pack-objects --stdout` | `veyra pack-objects --stdout` | ✅ (ids on stdin) |
| `git archive [--format tar\|tgz\|zip] [--prefix] [-o] [rev] [paths]` | `veyra archive` | ✅ (tar with the commit id in the pax header, so `git get-tar-commit-id` works) |
| `git bundle create/verify/list-heads/unbundle` | `veyra bundle …` | ✅ (v2 bundles that `git clone` and `git bundle verify` accept; ranges become prerequisites) |

Full Git compatibility will be claimed only when a published conformance matrix, backed by
automated tests, supports it.

---

## Configuration reference (`veyra.*` keys in Git config)

| Key | Default | Meaning |
|---|---|---|
| `veyra.autoCheckpoint` | `false` | Also checkpoint on read-only commands (`status`, `diff`, `log`) |
| `veyra.checkpointMaxFileSize` | `20m` | Larger files are skipped by snapshots (and reported), and saved only when a command is about to overwrite or delete them |
| `veyra.checkpointExclude` | — | Multi-valued globs never snapshotted (beyond `.gitignore`), nor saved in any other way. `undo` can't restore what is in such files |
| `veyra.secretsPolicy` | `block` | `block` · `warn` · `off` for high-confidence findings on commit. Anything else stops the commit |
| `veyra.intentPolicy` | `warn` | `warn` · `block` · `off` for guard violations on commit. Anything else stops the commit |
| `veyra.ai.provider` | `off` | `anthropic` · `command` · `off` |
| `veyra.ai.model` | `claude-opus-5-5` | Claude API model |
| `veyra.ai.effort` | `medium` | `low` · `medium` · `high` · `xhigh` · `max` |
| `veyra.ai.command` | — | Local model command for `provider = command` |
| `veyra.ai.fallbacks` | `true` | Claude API server-side refusal fallbacks (`fallbacks: "default"`) |
| `veyra.ai.maxTokens` | `16000` | Output limit per request |
| `veyra.structuralMerge` | `true` | `true` · `stage` · `false`: resolve conflicts in different symbols automatically, resolve and stop for review, or never |

Committed, shared policy:

| File | Purpose |
|---|---|
| `.veyra/intents/*.toml` | Intent records (see DESIGN.md §5.2) |
| `.veyra/secrets.toml` | `allow = [fingerprints]`, `exclude_paths = [globs]`, `[[rule]]` custom patterns |
| `.veyra/analyzers.toml` | Rules of this repository for `veyra analyze` (see PLUGINS.md) |
| `.veyra/scopes.toml` | Named sets of directories for `clone --scope` and `sparse set --scope` |

They are text in UTF-8 (UTF-16 with a byte order mark is read, too). One that can't be read, or has a mistake in it, stops the
commands that need it, `veyra commit` among them: a check never passes because its rules couldn't be read. If one isn't checked
out, because of a sparse checkout, what is staged counts.

## Environment

| Variable | Effect |
|---|---|
| `VEYRA_AGENT=1` | Agent mode: destructive commands (`reset --hard`, `branch -D`, `switch --force`, `discard`/`restore`, `checkout` of files, `clean`, `stash clear`, `worktree remove --force`, `undo --force`, `op restore`, `checkpoint restore`, a `push` that deletes something on the remote, or uses `--force` or `+`, and a `fetch` that deletes or overwrites refs outside `refs/remotes/`) require `--yes` |
| `NO_COLOR` | Disables colour |
| `GIT_EDITOR`, `VISUAL`, `EDITOR` | Commit message editor (after `core.editor`), run like Git: `sh -c '<editor> "$@"'` |
| `GIT_SEQUENCE_EDITOR` | Todo-list editor for `rebase -i` (before `sequence.editor`) |

## Exit codes

`0` success · `1` error, failed check (`doctor` FAIL, `security scan` high-confidence finding,
`intent verify` violation) or merge conflicts · `2` usage error
