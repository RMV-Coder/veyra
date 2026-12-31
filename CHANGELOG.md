# Changelog

All notable changes are listed here. Veyra follows [semantic versioning](https://semver.org/);
see [docs/STABILITY.md](docs/STABILITY.md) for what 1.x keeps stable.

## 1.5.1

Checks that passed because they had not looked, and submodules behind links.

- **Fixed: a sparse checkout switched the project's safety rules off.** If `.veyra/` isn't checked out, because it is outside the
  sparse checkout or marked skip-worktree, Veyra found no rules there: a secret that `.veyra/secrets.toml` describes got into a
  commit, `intent list` was empty and no guard was checked, and `analyze`, `sparse set --scope`, `serve` and the `ai` commands
  left out the project's settings, too. Now what is staged counts for such a file. Files that you deleted still count as deleted.
  If the staged version can't be read, because it is in conflict or missing from a partial clone, the command stops and names the
  file. `security allow` and `intent close` refuse to write a file that isn't checked out, and say how to get it. A name that
  Windows can't have, such as `a|b`, is no error there: such a file counts as one that isn't checked out.
- **Fixed: the `submodule` commands followed links out of the repository.** If a directory on the way to a submodule, or the
  submodule's own directory, was replaced by a symbolic link, `submodule update` cloned to where the link leads, or switched the
  repository there to another commit, `foreach` ran its command there, and `submodule add` wrote there, too. As in Git, they refuse
  now, before anything is changed, and name the path. `submodule status` shows such a submodule as not checked out.
- **Fixed:** `submodule update` said that the submodules are up to date when it had just cloned one whose branch was at the right
  commit, and left it on that branch, without the submodules in it that `--recursive` asks for. As in Git, it is detached now.
- **Fixed: with a sparse index, `commit` deleted the files outside the sparse checkout.** After `git sparse-checkout set
  --sparse-index`, whole directories are one entry of the index, which Veyra left out: `status` showed their files as deleted, and
  the next commit really deleted them. Now they count as the files that they are. (When Veyra writes the index, it has an entry for
  each file again.)
- **Fixed: on Linux, new files outside the sparse checkout weren't seen.** `status`, `clean` and `add` passed over them, and they were
  missing from checkpoints, if no file of their directory is checked out.
- **Fixed: `checkpoint restore` said that it restored a file outside the sparse checkout, but didn't write it.** Such files are only
  there if you made or edited them, so they come back now, as with `undo`.
- **Fixed: a secret in a UTF-16 file wasn't seen.** Windows PowerShell writes UTF-16 with `>`, and for Git such a file is binary,
  so the check at commit, `security scan`, the check before something is sent to an AI, guards and the rules of `analyze` passed
  over it. Now they read its text, also without a byte order mark if it is recognisable. `diff`, `merge` and the like still treat
  it as binary, as Git does.
- **Fixed: nothing said that a file was too large to be scanned for secrets.** That is the case for text over 1 MiB. Now `commit`
  and `security scan` name such files in one line on stderr. Binary files are left out silently, as before.
- **Fixed: `commit --split -a` staged all changes before anything was approved**, also with `--dry-run`, and left them staged after
  "nothing was changed". Now nothing is staged until you approve the commits.
- **Fixed:** in `veyra serve`, the page of a commit said that an intent wasn't found if a file in `.veyra/intents/` had a mistake
  in it. Now it shows the error, and the list of intents shows it if a guard can't be checked.
- **Fixed: a guard for a path with brackets didn't protect it.** In `src/[id]/page.tsx`, `[id]` only counted as a pattern, for `i` or
  `d`. A pattern that is exactly the path of a file selects that file now, too, and still everything that it selected before. The
  same goes for the `paths` of rules and plugins for `analyze`. `intent create` warns if a guard matches no file.
- **Fixed:** `submodule init` and `submodule update` with a name that doesn't exist did nothing, with exit code 0. As in Git, it is
  an error now, and nothing is done for the other names either. Directories with submodules in them can be named, too, and paths
  count from the current directory.
- **Fixed:** `add` of a file with the skip-worktree mark staged nothing, with exit code 0. As in Git, it names the file now and exits
  with 1, and stages the others.
- **Fixed:** `mv` to a path below a file failed with a message of the operating system, and in some cases only after the file was
  moved. Now it says what is in the way before it changes anything. The same goes for a directory that is moved into itself.
- **Fixed: a deleted branch left its settings behind.** A new branch with the same name got the old upstream. As in Git,
  `branch -d` removes them now, and so does `branch cleanup`. `undo` brings them back, and `redo` removes them again.
- **Fixed:** for a branch whose upstream is a branch in the same repository (`git switch -c local --track main`), `push` and `sync`
  proposed `veyra remote add . <url>`. Now `push` names a remote that it can push to, or says how to add one, and `sync` brings
  the branch up to date with its upstream, without a fetch.

## 1.5.0

The history: 34 more command lines of Git that Veyra refused. The suite compares what they print with Git's output, byte for byte.

- **Changed: `log` shows the names of branches and tags only on a terminal,** as Git does, so that scripts get what Git gives them.
  `--decorate` shows them everywhere, and `log.decorate` sets the default. Short ids are as long as Git makes them
  (`core.abbrev`), and not always 7 characters.

**New options and commands**

- `log` finds commits by `--author`, `--committer` and `--grep` (with `-i`, `-E`, `-F`, `-P`, `--all-match`, `--invert-grep`), and shows
  in colour what it found. `--since` and `--until` take all dates that Git understands, such as `"2 weeks ago"`.
- `--merges`, `--no-merges`, `--min-parents`, `--max-parents`, `--first-parent` (with `--stat`, merges are compared with it),
  `--ancestry-path` and `--skip` choose commits, too.
- It starts from `--branches`, `--tags`, `--remotes` and `--glob`, all with patterns, without what comes after `--exclude` or
  `--not`, and `--no-walk` shows only the commits that are named.
- `--reverse`, `--date-order`, `--author-date-order` and `--topo-order` say in which order.
- For `A...B`: `--left-right`, `--left-only`, `--right-only`, `--cherry-pick`, `--cherry-mark`, `--cherry`, and `--boundary`.
- `--format` and `--pretty` take all formats of Git, with placeholders, colours, columns, trailers and names from
  `pretty.<name>`. `--date` takes all formats of dates. `--abbrev-commit`, `--abbrev`, `--decorate`, `--decorate-refs`, `--notes`,
  `--mailmap`, `--source` and `--show-signature` are there, too, and the settings `format.pretty`, `log.date`, `log.decorate`,
  `log.abbrevCommit`, `log.showSignature` and `log.mailmap`.
- `show` takes the same formats, and `-s` leaves out the changes.
- New: `rev-list` for scripts, `reflog` (`show`, `list`, `exists`) and `log -g` for where a branch has been, and
  `bisect visualize`, which prints what is left to test.
- `show`, `reflog` and `log -g` print JSON with `--json`. Before, `show --json` printed plain text.
- `color.diff` and `color.ui` decide about the colours of `log`, `show` and `reflog`, as in Git. `NO_COLOR` still turns them off.

**Fixed**

- Messages and names in another encoding than UTF-8 are read as what the commit says they are, everywhere in Veyra. Characters like
  `é` in old commits became `�`.
- A graph with `-n` still shows the lanes of a merge whose other side is left out.

## 1.4.4

- **Fixed:** the tests pass with Git 2.55, too, where `git show <tag> -- <path>` also shows a commit that doesn't change the path (Git
  2.56 took that back). For this reason 1.4.3 was tagged but has no binaries: this is the first release with what it lists below.

## 1.4.3

- **Fixed: some commands left out a part of what was typed, and said nothing.** `veyra tag -d a b` deleted only `a`, and
  `branch -d a b` too, with exit code 0. Now they delete all, as in Git: one that can't be deleted is named, the others are
  deleted, and the exit code is 1. One `veyra undo` brings all of them back. The same goes for `tag delete` and
  `branch delete`. Every other command was checked, too. What a command can't use is an error now, with exit code 2, and
  nothing is changed. That was the case with, for example:
  - a name too many (`tag new HEAD extra`, `branch new HEAD extra`, `update-ref -d <ref> <old> extra`);
  - options of `tag` without a name, where `tag -m text` only listed the tags, or together with `-d`;
  - commits and options next to `--abort`, `--continue`, `--skip` or `--quit` of `merge`, `cherry-pick`, `revert` and `rebase`;
  - options that exclude each other: `switch -c new --detach` and `worktree add -b new --detach` (they made no branch, or didn't
    detach), `checkout -b new -- <paths>`, `add -A -u`, `diff --semantic --stat`, `describe --dirty <commit>`,
    `grep --cached <commit>`, `format-patch --stdout -o <dir>`, `clone --scope --sparse`, `config --unset <key> <value>`, and
    `revert -x`.
- **Fixed:** `commit -S` didn't sign the commit that concludes a cherry-pick or a revert, and `--no-gpg-sign` didn't count there.
- **Fixed:** `commit --split --assisted-by <tool>` left out that trailer.
- **Fixed:** `config --global <key>` printed the value that counts in this repository. Now it's the one in the global file.
- **Fixed:** `init` in a repository that exists left out `--initial-branch` and `--object-format` without a word. As in Git, it
  warns about the first, and refuses the second if the repository has another format.
- **Fixed:** `veyra show <annotated tag>` showed only the commit. Now the tag comes first, with its name, who made it, when, and
  the message, as in Git, also for a tag of a tag, of a folder or of a file. (The last two failed.)
- **Fixed:** `for-each-ref --format` printed a field that it didn't know as it was typed, with exit code 0. Now that is an error.
  `%(upstream)`, with `:short`, `:track` and `:trackshort`, is new, and so are `%%` and characters such as `%09`.
- **Fixed: a policy file that Veyra couldn't read counted as none.** If `.veyra/secrets.toml` was saved in another encoding than
  UTF-8 (such as UTF-16, which Windows PowerShell writes), or couldn't be opened, `veyra commit` left out the project's own rules
  without a word, and a secret that they are there for got into the commit. The same went for the rules of `analyze`
  (`.veyra/analyzers.toml`), for `sparse set --scope` and `clone --scope` (`.veyra/scopes.toml`), and for staged or committed
  intents (`.veyra/intents/`), whose guards then "held". Now such a file stops the command, and the message says which file it is
  and what to do. Only a file that isn't there means that there are no rules. UTF-8 with a byte order mark and UTF-16 with one
  are read now.
- **Fixed: a typing mistake in `veyra.secretsPolicy` or `veyra.intentPolicy` weakened the check.** Every value that isn't known, such
  as `blok`, or `Block` with a capital letter, counted as `warn`, so a commit with a secret in it passed. Now capital letters don't
  matter, and with an unknown value `veyra commit` stops and names the setting.
- **Fixed: `checkpoint restore` during a merge didn't say that the merge goes on.** It restores files and nothing else, so the
  next commit concludes the merge, with the files of the checkpoint, as if they were its result. Now it says so if a merge,
  cherry-pick, revert, rebase or `am` is in progress, with the commands that end it. With `--json`, which is new here, it is the
  field `in_progress`.
- `--json` with a command that has no JSON output still changes nothing, but now there is a warning on stderr.

## 1.4.2

- **Fixed: `maintenance prune` deleted objects that were still in use.** This is in every version up to 1.4.1. It only happened
  if somebody ran `veyra maintenance prune`. `maintenance run` packs everything first, so it didn't delete anything, and no
  other command prunes. The command only looked at the worktree where it ran, and passed over what it couldn't read. By default
  it only deletes what is older than two weeks, but these could be among it:
  - commits and staged files of the other worktrees, if they were on no branch;
  - the changes that `rebase --autostash` or `merge --autostash` had put aside, and commits that only a rebase, cherry-pick or
    revert in progress still named;
  - commits in a reflog that has a name or message with bytes that aren't UTF-8, such as `Jörg` in Latin-1;
  - everything behind an object that was missing or damaged;
  - the sides of conflicts that were resolved, and folders in a sparse index;
  - what `undo` needs to bring back conflicts;
  - old objects that a young one needs, which is kept itself.

  Now it keeps what any worktree, reflog, index or operation in progress names, what Veyra's journal needs for `undo` and
  checkpoints, and, as in Git, what an object needs that is too young to be deleted itself. If something is missing or can't be
  read, it says what, and deletes nothing. [What prune keeps](docs/COMMANDS.md#what-prune-keeps) has the list.

  **If you ran `maintenance prune`:** run `git fsck` in each worktree (`git worktree list` names them). If it reports nothing as
  missing or broken, nothing that these worktrees use was lost. If it does, don't delete anything. A commit that was pushed is
  still on the remote (`git fetch --refetch` gets everything again), or in another clone. If only a staged file is missing,
  `git add` it again. If the `HEAD` of a linked worktree is gone (`fatal: bad object HEAD`), its files are still there: copy
  them to a safe place before you repair or remove the worktree. An autostash or a stash that is missing can't be restored,
  unless there is a backup of `.git`.
- **Fixed: `maintenance pack-loose` and `maintenance run` could delete the only copy of an object** if the index of a pack was
  there, but the pack itself wasn't. They only count packs that are there now.
- **Fixed: `branch -d`, `-D` and `branch cleanup` deleted a branch that another worktree has checked out,** or is rebasing or
  bisecting. That worktree then had no commits any more, until `veyra undo`. `-d` and `-D` refuse it now, as in Git, and
  `branch cleanup` keeps it and says so.
- `maintenance prune --dry-run` lists all objects that it would delete, not only the first 20.
- **Fixed: some pushes were refused every time, with "the remote failed to unpack the objects" or, from GitHub, just "failed".**
  Two kinds of branches were affected, since 1.1.0. In the first, a file had changed and changed back (also by a revert, a
  rename there and back, or two files that swapped). `push` sends each version of a file as a change of the one before, and
  with these files the changes went in a circle, so no remote could read them. The second is a branch that was rebased or
  amended after a push. The remote still had the versions from the old commits, added them to the pack a second time, and
  refused that if it checks what it gets, as GitHub seems to do. Now a version is only sent as a change of something that comes
  before it in the pack, or that the remote has. **Nothing was damaged,** neither here nor on the remote, and `git push` of the
  same branch was the way around it.
- **Fixed:** a file with many versions was sent as one long chain of changes, which made it slow to read on the remote. A chain
  has 50 of them at most now, as in Git.
- **Fixed:** if the remote refuses a push, `push` says `[remote rejected]`, as Git does, and shows what the remote wrote about
  it (`remote: …`), such as the output of a hook, which was lost. With `--json`, each ref has a `result` (`created`, `updated`,
  `up-to-date`, `deleted`, `rejected` or `remote-rejected`) and a `reason`, and `remote_says` has the lines of the remote.
  `status` is still there as it was. If the remote says nothing about a ref, it doesn't count as pushed any more.
- **Fixed:** if the remote stopped a push before it had everything, because it was too large, for example, `push` only said that
  the pipe was closed. Now it shows the remote's reason here, too.

## 1.4.1

- **Fixed:** the tests pass with Git 2.55, too, where `git show <commit> -- <path>` also shows commits that don't change the path (Git
  2.56 took that back). For this reason 1.4.0 was tagged but has no binaries: this is the first release with what it lists below.

## 1.4.0

The options of Git that daily work needs most, 35 command lines that Veyra refused until now. The suite runs each of them with
Git and with Veyra and compares what is left behind. Two commands do something else than before, so that they do what Git does:

- **Changed: `grep` reads patterns as Git does.** They are basic ones now, in which `+ ? | ( ) {` are plain characters:
  `veyra grep 'one|two'` looks for that text, `|` included. `-E` gives these characters a meaning, `-P` takes Perl's patterns,
  with `\d` and `(?=…)`, `-G` and `-F` are as in Git, and the last of them counts. `grep.patternType` and
  `grep.extendedRegexp` set the default. For the patterns of Veyra 1.3, use `-P`. If nothing is found and the pattern has
  such a character, a hint says so.
- **Changed: `pull` stops if both sides have new commits and nothing says how to join them.** It made a merge commit, which is
  hard to get rid of once it is pushed. Now, as in Git, it fetches, exits with 1 and names the choices: `--rebase` (`-r`),
  `--no-rebase`, or `pull.rebase` or `pull.ff` in the settings, which it follows now, as well as `branch.<name>.rebase`. If
  only the other side has new commits, `pull` still just moves on to them. `pull.rebase=merges` and `pull.rebase=interactive`
  are ways to rebase that Veyra doesn't have yet: if both sides have new commits, `pull` says so and stops.

**New options and commands**

- `commit <paths>`, `commit --only` and `commit --include`: commit these files as they are, and leave what else is staged for
  the next commit, as in Git. `add -N` (`--intent-to-add`), and `diff` shows such files.
- `stash push <paths>` puts only these files away.
- `merge --squash`, `--quit`, `--no-edit`, `--autostash` and `--no-autostash`, with `merge.ff` and `merge.autoStash`. The
  message of a merge names what is merged as Git's does (`Merge branch 'a' of …`, `Merge tag 'v1'`, `… into b`, the text of an
  annotated tag). Several branches fast-forward if one of them has everything.
- `rebase --autostash`, `--quit` and `--fork-point`, with `rebase.autoStash` and `rebase.forkPoint`. **As in Git, a rebase onto
  the upstream leaves out commits that the upstream had once and dropped,** after a force push, for example. Before, they
  came back. Veyra names them, and `--no-fork-point` keeps them. `sync` does the same, unless `rebase.forkPoint` is `false`.
- `pull` takes branches (`veyra pull origin main side`), a URL or a path, and `--rebase`, `--no-rebase`, `--ff`, `--no-ff`,
  `--autostash`, `--prune` and `--no-edit`.
- `fetch <remote> <refspec>…`: single branches, tags and commits, into any ref, from a URL or a path, too. `--prune` (`-p`) and
  `fetch.prune` delete the refs of branches that are gone on the remote. `fetch` writes `FETCH_HEAD`, which `merge` and all
  other commands understand, and lists what it updated. If a ref can't be updated, it says so and exits with 1.
- `cherry-pick --quit` and `revert --quit`. `cherry-pick -n` and `revert -n` take several commits. What a series was begun with
  (`-x`, `-n`, `-m`) counts for the rest of it, too, after `--continue`, also if Git began it.
- `show` takes several commits, ranges, files and folders of a commit (`show HEAD~2:src/main.rs`), and paths after `--`.
  `diff A...B` shows what B has changed since both had the same history, and `diff A^!` what one commit changed. New: `ls-tree`.
- `-q` (`--quiet`) for `branch`, `checkout`, `clean`, `clone`, `fetch`, `init`, `merge`, `pull`, `push`, `rebase`, `reset`,
  `stash`, `switch` and `worktree add`: only warnings and errors are printed.
- `-c <key>=<value>` before the command sets something for this command only. It can be a secret, so Veyra's journal
  (`veyra op log`) has only the name. `--no-pager` is accepted.
- `-` stands for the previous branch in `checkout`, `merge`, `rebase`, `cherry-pick`, `revert` and `worktree add`, too.
- `ORIG_HEAD` is where the branch was before the last `merge`, `rebase`, `reset` and the like, as in Git.

**Fixed**

- **`merge -s ours` and `merge -s subtree` of a branch that is ahead took its files,** because they just moved on to it. They
  make a merge commit now, as in Git.
- **After `clone`, `refs/remotes/origin/HEAD` stood still,** because it was written as a commit and not as a reference to
  `origin/main`. The next `fetch` corrects it in repositories that Veyra has cloned.
- **The login in a URL on the command line went into Veyra's journal** (`.git/veyra`, only on this computer), with `remote add`
  and `submodule add`, for example. The journal has such URLs without it now. What is already there stays there.
- `reset` in a repository without commits said "unknown revision 'HEAD'". It works as in Git.
- `merge @{u}` failed if the upstream is a branch of the same repository.
- `merge --continue`, and `rebase --continue` if Git began the rebase, left the list of files that had been in conflict in the
  message.
- `merge --abort` after `git merge --autostash` overwrote files that were edited since, and now leaves them alone, as Git does.
- A revert that was resolved to no change at all made an empty commit. Now it is refused without `--allow-empty`, as in Git.
- `undo` took back the operation before `merge --quit` or `cherry-pick --quit` instead of them.
- The conflict markers of a revert name the commit that is reverted, as in Git.
- The `post-merge` hook runs after `pull`, too, gets `1` after `merge --squash`, and doesn't run any more if there was nothing
  to merge.
- A merge of several branches of which one has all commits of the current branch doesn't name the latter as a parent of its
  own any more, as in Git.
- If a commit that is on both sides had the same second as what came after it, which is common after a rebase, or a later one,
  it could count as missing on the other side: `rebase` replayed it again, and the numbers of commits ahead and behind,
  `describe`, `bisect` and the notes of a release were wrong.
- `bisect` took long to choose the next commit in a range of many hundred commits.
- A rebase keeps the commits that don't have to change instead of writing them again, and replays both sides of a merge one
  after the other, as in Git, and not mixed by date.

## 1.3.39

- **Fixed: `push` with one wrong name among several still did the rest.** `push --delete origin main nosuch` deleted `main`,
  although the remote has no `nosuch`, and `push origin feature :nosuch` pushed `feature`. This is in every version up to
  1.3.38, and what a push does to a remote can't be undone. Now, as in Git, nothing is sent if one of the names to delete
  isn't there, or if the same branch or tag is given twice. An invalid refspec is named, and `--delete` refuses anything with
  a colon: `push --delete origin :main` deleted `main`. What is only rejected, such as a branch that has other commits on the
  remote, still doesn't keep the others from being pushed.
- **Fixed: in agent mode, a push that deletes or overwrites something on the remote ran without `--yes`.** Only `push --force`
  asked for it, and said that `veyra undo` could still recover what is lost, which isn't true for a push. Now a push asks if it
  deletes a branch or tag (`--delete`, or a refspec such as `:main`), or changes or creates one with `--force` or `+`, also if
  that refspec comes from `remote.<name>.push`, and with `sync --push`. The message names what is lost, with its commit, and
  says that it can't be undone. If nothing changes, as with `--dry-run`, `push --force` isn't asked about any more.
  `veyra explain` called `git push --delete` safe, too.
- **Fixed: `push` could change or delete the wrong one if a branch and a tag have the same name.** With both on the remote,
  `push --delete origin x` deleted the branch `x`, and `push origin HEAD:x` moved it. With only a tag `x` there, the first one
  didn't find it, and the second made a branch `x`. `push origin feature:heads/main` made a branch called `heads/main` instead
  of moving `main`. And with both here, `push origin x` pushed the branch. Now a short name means what the remote has under
  it, as in Git. If that is more than one ref, nothing is pushed, and the message has the full names to choose from. A name
  that the remote doesn't have yet becomes a branch or a tag, like its source. If the source is neither, but a commit id, for
  example, Veyra always made a branch. Now, like Git, it wants to know: `push origin 1a2b3c:refs/heads/new`.
- **Fixed: on Windows, `push origin MAIN` made a second branch `MAIN` on the remote** if the branch is called `main`. The same
  goes for macOS. It is refused now, as in Git.
- The source in a refspec can have a colon, too, as in Git: `veyra push origin ':/fix login:refs/heads/x'`.
- **Fixed: `push -u` only set the upstream of the current branch.** `push -u origin topic` left `topic` without one if
  another branch was checked out. Now every branch that is pushed gets one, as in Git. And a tag with the name of the current
  branch doesn't set it any more. With `--json`, the note about the upstream was printed after the JSON document, which most
  programs can't read then. It goes to stderr now.
- **Fixed: the `pre-push` hook got short names,** such as `main` instead of `refs/heads/main`, for what is pushed. A hook that
  looks for `refs/heads/main` there let everything pass. It gets the same as from Git now: the full name of the branch or tag,
  or what the refspec says if that is something else, such as `HEAD`.
- `push --force-with-lease=<ref>` and `--force-with-lease=<ref>:<commit>`, as in Git. With a value, the lease is only for that
  branch or tag, and everything else is pushed as without it. The second form says which commit the remote must have there,
  so it doesn't depend on when something was fetched last. With nothing after the colon, the ref must not exist there yet.
  The option can be given several times, and `--no-force-with-lease` takes back those before it. If a lease is for something
  that isn't pushed at all, Veyra warns. As before, a lease also counts together with `--force`.
- **Fixed: `push` left the remote-tracking branch as it was if the remote had the commit already,** because somebody else had
  pushed it, for example. `origin/topic` is updated now, as in Git.
- **Fixed: "no such remote 'origin'" if a refspec in the config isn't valid.** `fetch`, `pull`, `push` and `ls-remote` now name
  the setting, such as `remote.origin.push`, and its value.
- **Fixed: `branch -m` lost settings of the branch.** Of several upstreams it only kept the last one, and the description and
  what other programs had stored for the branch were gone. It keeps all of them now, as Git does.
- **Fixed: `push` and `clone` showed the password if the URL of the remote contains one,** in what they print, in error
  messages and with `--json`. So did `ls-remote`, `remote add`, and errors about submodules and partial clones. An access token
  given as the user name was shown, too. None of it is any more, as in Git. `veyra remote -v` still shows the URLs as they
  are, also as in Git, and the `pre-push` hook gets them so.
- `remote remove` removes all settings of the remote now if the config has them in several places.
- **Fixed: if a remote has several push URLs, `push` only went to the first one, and didn't say so.** Git pushes to all of them.
  Veyra still doesn't, but now it names the ones that it leaves out (with `--json`, in `not_pushed_to`).
- **Fixed: `stash` during a merge silently lost the merged changes.** This is in every version up to 1.3.38. After
  `git merge --no-commit s`, or a merge whose conflicts were resolved but not committed yet, `stash` put the changes away and
  left the merge in progress. So the next commit was recorded as the merge of `s`, without any of its changes. From then on,
  `merge s` said "Already up to date", and they never arrived. After a cherry-pick or revert, the next commit got the message
  and author of the other one. Now `stash` ends what is in progress, as in Git, and says so. `stash pop` gives the changes
  back, and `undo` goes back to the merge.
  If this happened to you: the commit has two parents, but nothing of the merged branch. If the stash entry still exists
  (`veyra stash list`), `veyra stash pop` brings the changes back, and you can commit them. Otherwise
  `git cherry-pick "<commit>^1..<commit>^2"` does.
- **Fixed: `switch` and `checkout` took a merge in progress along,** so the next commit on the other branch became the merge.
  As in Git, `switch` now refuses during a merge, cherry-pick, revert, rebase or `am`, and names the ways out. `checkout` ends
  the merge, cherry-pick or revert, keeps its changes staged, and says so, and so do the steps of `bisect`. A new branch at the
  same commit (`switch -c new`, `checkout -b new`) still goes on with it.
- **Fixed: more ways to a commit that says something else than what happened,** when one thing was begun while another was in
  progress. As in Git:
  - `reset --soft` ends a cherry-pick or revert, whose message and author the next commit would have got. During a merge, it
    refuses to go to another commit.
  - `merge` and `pull` refuse during a cherry-pick or revert. If Git began a merge during a revert, or a merge of several
    branches, `commit` and `merge --continue` record all its parents.
  - `rebase --continue` refuses if there are changes that aren't staged, which it left out silently, and during a merge or
    cherry-pick that was begun where the rebase stopped. It put their changes into the rebased commit. `rebase --abort` and
    `--skip` end them. Where `git rebase --rebase-merges` stopped at a merge, it made an ordinary commit of it. Now `commit`
    concludes the merge first.
  - `rebase --skip` where the rebase stopped to edit a commit drops what is staged. It amended the commit with it.
- **Fixed: `cherry-pick --skip` and `revert --skip` discarded all changes when there was nothing to skip.** They refuse now.

## 1.3.38

- **Fixed: `push` without a branch name could move or delete the wrong branch on the remote, `main` included.** This is in
  every version up to 1.3.37, and what a push does to a remote can't be undone. A branch made with
  `switch -c feature origin/main` has `main` as its upstream. On such a branch, `push`, `push origin`, `push -u` and
  `sync --push` pushed to `main`, and `push --force` overwrote it. `push --delete` with the name forgotten deleted the
  upstream of the current branch: on `main`, that was `main`. And the settings `push.default` and `remote.<name>.push` (as
  used with Gerrit) were ignored, also `push.default=nothing`. Now, as in Git:
  - If the upstream has another name than the branch, `push` and `sync --push` refuse, before anything is sent, fetched or
    changed. They name the commands to choose from: `veyra push origin HEAD` for the branch of the same name, and
    `veyra push origin HEAD:main`.
  - `push --delete` needs a name, and isn't allowed with `--tags`. `push origin feature:`, with nothing after the colon, is
    refused before anything is sent.
  - `remote.<name>.push` and `push.default` decide what is pushed. Veyra refuses what it can't do, which is to push several
    branches at once (`*`, `:` and `matching`).

  Nothing changes for a push that names its branch, such as `push origin feature` or `push origin HEAD:main`. Without these
  settings, nothing changes either for a branch that has no upstream, or one with the same name.
  If this happened to you: the push printed `<old>..<new>  feature -> main`, and `veyra push --force-with-lease origin <old>:main`
  brings `main` back. After a deletion, `veyra push origin main` pushes your own `main` again.
- **Fixed: `push --force-with-lease` deleted a branch that had changed on the remote since the last fetch,** and made one
  again that was deleted there. The lease now counts for every change, as in Git.
- **Fixed: `push` moved a tag that the remote already had, without `--force`,** if the new commit comes after the old one,
  `push --tags` included. Like Git, it now refuses that, because others keep the tag that they have. `push --force --tags`
  moves tags, which it only did for some.
- **Fixed: changes that `--autostash` had put aside could be lost (data loss).** This is in 1.3.37 and earlier. If a rebase
  or merge that Git had begun with `--autostash` (or `rebase.autoStash`, `merge.autoStash`) stopped on a conflict, and
  Veyra ended it, the uncommitted changes from before it were gone from the files and in no stash entry, and nothing said
  so. That was the case for `rebase --abort`, `--continue` and `--skip`, `merge --abort` and `--continue`, `commit`, `reset`
  and `switch --force`, and for `undo` of the rebase or merge itself. Now the changes come back as in Git: into the
  files, or into the stash list, if they conflict or the merge was given up with `reset` or `switch --force`. `undo`
  restores the state in which it had stopped, `redo` the one after it, and neither they nor `op restore` drop such changes
  any more.
  If this happened to you with 1.3.37: `veyra undo` gets you back to where it had stopped, and this version can end it again.
  Or look for the lost commit: `git log --all --grep='autostash$'` lists it. With earlier versions, only
  `git fsck --unreachable` does, unless `git gc` has deleted it. `git stash apply <commit>` applies the changes.
- **Fixed: `undo` of `stash drop`, `pop` and `clear` didn't bring the entries back.** `refs/stash` was restored, but not its
  reflog, which is the list that `stash list` shows, and each `undo` could add a wrong entry to it. `undo` after
  `stash drop stash@{1}` undid what was before it instead. The operation log now has the list of stash entries, so all of
  them come back, at their places, also after `git stash drop` or `clear`, and `git gc` doesn't delete them as long as the
  operation is in the log. Records from earlier versions only have the newest entry, so with those, `undo` brings back that
  one.
- **Fixed: `undo` of `git stash` removed the entry, and the changes with it.** They are put back into the files now. If they
  don't fit there any more, or were stashed in another worktree, the entry stays, and `undo` says so.
- **Fixed: `stash pop` could drop an entry although not all of it was applied (data loss):** if the same change was staged,
  but not in the file, or if files were outside the sparse checkout. After a conflict, the untracked files in the entry were
  left out without a word. `stash apply` and `pop` now merge with what is staged, as Git does, so other staged changes stay
  staged, too; they bring untracked files back also after a conflict, and refuse to apply changes outside the sparse checkout.
  `--index` works after other commits. If what was staged conflicts, it refuses before anything is changed, and if a file
  conflicts, it says that the index isn't as it was in the entry.
- **Fixed: with `core.logAllRefUpdates` off, `stash` reset the files, but its entry wasn't in the list (data loss).** And a
  message with several lines broke the list. The last entry that an earlier version made with this setting is in the list
  now.
- **Fixed: `merge --abort` of a merge that Git had begun** also discarded edits in files that the merge hadn't touched. And if
  the operation log had noticed the merge, it left the conflict markers in the files, and took back a commit that was made
  with Git just before the merge. If the same branch had been merged and given up before, files went back to what they were
  then, instead of the last commit. Now it does what Git does.
- `undo --json` has a list of the stash entries that are back or gone (`stashes`), and `op show` names them, too.

## 1.3.37

- **Fixed: `undo` could delete ignored and untracked files (data loss).** This is in 1.3.36 and earlier. If ignored or
  untracked files were staged with plain Git (after a change to `.gitignore`, for example) and a branch was then switched
  or created with plain Git, `undo` of that deleted these files from the disk. `checkpoint restore` and `op restore` deleted
  files that were ignored when the checkpoint was taken, and aren't any more. The same happened with rules in
  `.git/info/exclude` and `core.excludesFile`. And `undo` of what 1.3.34 or earlier had recorded, such as a `switch` to a
  branch that has the ignored file, too, deleted that file. Now `undo`, `redo` and both `restore` commands only delete a
  file if the operation log proves that it wasn't there, and otherwise keep it and name it. For that, checkpoints now also
  list the ignored files and directories. Records from earlier versions don't, so with those, more files are kept. Files
  that you made yourself and then staged with Git stay, too, and `undo` and `redo` don't change files that Git had left
  alone, as `git reset` does.
  If this happened to you: `veyra redo`, or `veyra undo` after a `restore`, brings the files back, as the state before was
  checkpointed.
- **Fixed: `undo` and `redo` didn't restore what was in progress.** After `undo` of a rebase that had stopped, the branch
  and files were as before, but the rebase was still in progress for Git and Veyra. After `undo` of `rebase --continue`,
  `--skip` or `--abort`, the rebase could not be continued properly. And `redo` of a stopped `merge --no-ff` forgot the
  `--no-ff`. Now both restore all of Git's files about it, exactly: for merges, rebases (also those started by Git,
  `rebase -i` and `rebase --apply`), `cherry-pick` and `revert` of one or several commits, `am`, bisections, and changes
  put aside with `--autostash`. Either tool can go on with what is restored. If something else is in progress by then,
  `undo` refuses, as for files that changed since.
- **Fixed: `undo` after `worktree remove` undid an older operation instead,** such as the `worktree add`, and deleted its
  branch. It now brings the worktree back: at the same place, with its branch or detached commit, index, reflog, operation
  log, what was in progress there, and also ignored files and (after `--force`) what wasn't committed. Files that match
  `veyra.checkpointExclude` or are over 512 MiB, other repositories, and ignored directories with many or large files
  (`node_modules`, `target`) can't be restored. They are named before they are deleted. See
  [COMMANDS.md](docs/COMMANDS.md#what-undo-can-restore).
- **Fixed: `undo` of `worktree add` deleted the branch, but left the worktree without it.** It now removes both, and refuses
  if anything changed there. `worktree prune` can be undone, too.
- **Fixed: `undo` silently passed over commands that it can't undo,** such as `config`, `remote add`, `submodule init` and
  `merge resolutions forget`, and undid what was before them. It still does, but says so.
- **Fixed: a `commit` during a rebase left the message that was prepared for it** in `MERGE_MSG`, where the next command
  could find it, and `SQUASH_MSG` stayed after a commit following `git merge --squash`.
- `bisect start` is an operation of its own that can be undone. `cherry-pick --continue` and `--skip` record the end of a
  sequence with the commit, not as a change made outside Veyra.

## 1.3.36

- **Fixed: `clean` in a directory deleted files in the whole repository.** `veyra clean -f` and `clean -f -d` without paths
  now remove only what is untracked **in the current directory and below**, as in Git. Use `clean -f :/` for the whole
  repository. (`clean -n` shows the same.)
- **Changed to match Git: `clean` with paths doesn't need `-d`.** `clean -f build` or `clean -f .` now removes everything
  untracked that the paths select, also whole directories. Before, it left untracked directories alone without a word.
  Files left out with `':!path'`, ignored files and other repositories still stay, and `veyra undo` brings the rest back.
- **Fixed: an empty path meant everything in the current directory.** With an unset variable, `restore "$file"`,
  `clean -f "$file"` or `add "$file"` in a script restored, deleted or staged all of it. Now every command that takes paths
  refuses an empty one before it changes anything, also in a list for `--pathspec-from-file`.
- **Fixed: `add -u <paths>` also staged untracked files,** which could be secrets. It now only stages changes and deletions
  of tracked files, and names paths that match none. `add -u` and `commit -a` also added what is in a new directory that
  took the place of a tracked file.
- **Fixed: `reset <commit> -- <paths>` ignored the commit** and reset the paths to HEAD. It now makes what is staged for
  them match the commit (or tree), including files that only one side has, and replaces a staged file where a directory has
  to go. `reset <commit> <paths>` works without `--`. A mistyped commit or path is an error, and so are `--hard` and `--soft`
  with paths, which were ignored.
- **Fixed: `a/` was taken as the file `a`** by `add`, `restore`, `checkout`, `reset`, `rm`, `clean`, `diff`, `log` and `grep`,
  and `*/` as `*`. As in Git, such a path only selects what is in a directory.
- **Fixed: `grep` in a directory searched the whole repository.** It now searches the current directory, and prints paths as
  they are written there, as in Git. `-- :/` searches everything, and the new `--full-name` prints paths from the top.
  `--json` always has those.
- **Fixed: `add pit/in` left an index with both `pit` and `pit/in`** if `pit` was staged as a file before, from which no
  commit could be made. The file is now replaced, as in Git. And no other command writes such an index any more.

## 1.3.35

- **Fixed: ignored, excluded and very large files could be lost for good.** The checkpoint before a command doesn't have
  ignored files, those that match `veyra.checkpointExclude` and those over `veyra.checkpointMaxFileSize`. Commands
  overwrote and deleted them all the same and said that `veyra undo` brings them back. Then `undo` said that there is
  nothing to undo, or, for example after `switch` or `restore --source=<commit>` had overwritten an ignored file, deleted
  the file, so that neither version was left.
- An ignored or very large file that a command is about to overwrite or delete is now saved first, and `undo` and `redo`
  restore it. This goes for every command that changes files: `restore`, `discard`, `checkout`, `switch`, `reset --hard`,
  `merge`, `pull`, `rebase`, `cherry-pick`, `revert`, `stash`, `clean`, `rm`, `mv`, `apply`, `am`,
  `checkpoint restore`, `op restore`, `undo` and `redo`. Only that file is saved, so commands don't read other ignored
  files. The copy is only in the local repository, where checkpoints are, and no Veyra command sends it. See
  [COMMANDS.md](docs/COMMANDS.md#what-undo-can-restore) for how to get rid of it.
- Files that match `veyra.checkpointExclude` still are never saved, and neither are those over 512 MiB. A command that is
  there to discard changes (`restore`, `discard`, `checkout -- <paths>`, `reset --hard`, `merge --abort`, `clean -f`, or
  with `--force`) goes ahead, names the files that `undo` can't restore, and doesn't promise more. Any other command
  refuses before it changes anything. `undo` and `redo` leave such files alone or refuse, and name them.
- **Fixed: changes of tracked files over `veyra.checkpointMaxFileSize` (20 MiB) were ignored.** `restore` said that there
  is nothing to restore, `stash` that there is nothing to save, and `reset --hard`, `checkout -- <paths>` and
  `switch --force` reported success and left the changes in the file. `diff` didn't show such a change.
- **Fixed:** `undo` deleted a file, or refused, because a command had made it visible to checkpoints or hid it from them,
  for example by changing `.gitignore`.
- **Fixed:** a command that stopped with an error after it had changed files left no trace in the journal, so `undo`
  couldn't undo that. Commands also check whether they can write all files before they write the first: `switch` stopped
  halfway if a directory with ignored files was where a file had to go, and `switch`, `merge`, `restore --staged` and
  `apply --index` left an index that no command could read if a file was staged where a directory had to go. `mv --force`
  no longer replaces a file by a directory, as in Git.

## 1.3.34

- **Paths can be left out, and Git's other pathspec magic works.** `veyra add . ':!secret.txt'` adds everything but that
  file. Exclusions (`:!a`, `:^a`, `:(exclude)a`) apply to what the other paths select, in any order; alone, they mean
  everything else. Also new: paths from the top of the repository (`:/a`, `:(top)a`), `:(icase)`, `:(literal)`, `:(glob)`
  and combinations such as `:(top,exclude)a` or `:!/a`. This goes for `add` (also `-p`), `restore`, `discard`, `unstage`,
  `checkout`, `reset`, `rm`, `clean`, `diff`, `log`, `grep`, `archive`, `checkpoint diff` and `checkpoint restore`, and for
  lists from `--pathspec-from-file`. `diff ':!Cargo.lock'` and `grep text ':!dist'` work without `--`, as in Git.
- What is left out is never touched. `clean -f -d . ':!build/keep'` keeps `build/keep` and deletes the rest of `build`,
  where Git deletes the whole directory. `clean` also keeps whole untracked directories that such a pattern matches. A
  command that would have to put a file where one is that is left out refuses before it changes anything.
- Magic that is unknown, contradictory or not supported (`:(attr:…)`) is an error before anything happens. `submodule`,
  `rerere forget`, `ai resolve` and `intent suggest` still refuse all magic.
- `checkout ':/text' <paths>` and `reset ':/text'` refuse if `:/text` is both a commit with that text in its message and a
  path, as in Git. Before, it was always the commit.

## 1.3.33

- **Fixed: paths to leave out were ignored, and those files overwritten or deleted.** Git's pathspec magic, such as `:!a`
  for "all but `a`", isn't supported, but `restore . ':!a'`, `checkout -- . ':!a'` and `restore --staged . ':!a'` restored `a`
  as well, and `clean -f . ':!a'` deleted it. `diff`, `grep` and others gave a wrong answer without a word. Now every command
  that takes paths refuses an argument that starts with `:` before it does anything, and says that this isn't supported.
  That includes `:(…)`, `:!`, `:^` and `:/`, and paths from `--pathspec-from-file`. A file whose name starts with a colon is
  `./:name`, as in Git.
- **Fixed: mistyped paths were ignored if another one matched.** `restore a nope`, also with `--staged`, `--worktree` and
  `--source`, `checkout -- a nope`, `discard` and `unstage` restored `a` and exited with 0; `restore --staged nope` alone did as
  well. Like Git, they now name all paths that match nothing, exit with 1 and change nothing. The same goes for files that
  are in conflict or marked skip-worktree. `checkpoint restore` and `archive` ignored such paths too.
- **Fixed: `restore --staged --worktree` left files behind that the source doesn't have.** They were only unstaged, and if
  they were named, it then failed ("did not match any tracked file") after it had changed the index. Now they are deleted,
  as in Git, with directories that are empty then. Files that were untracked before are never touched. It is one
  operation, which checks everything first and lists each file once, and `undo` brings back the file and what was staged.
  It refuses if a file that would go isn't in the checkpoint because it is ignored, excluded or very large.
- **Fixed:** `restore` of a commit's file where a directory with untracked files is now failed only after it had deleted the
  tracked files there. It now refuses before it changes anything.
- `restore` takes Git's `-q`/`--quiet`, and `--pathspec-from-file=<file>` with `--pathspec-file-nul`.

## 1.3.32

- **Fixed: `rm --cached` could throw away the only copy of what is staged.** If a file was staged and then edited again,
  `veyra rm --cached <file>` dropped the staged version, which was in no file and no commit (only `veyra undo` could bring
  it back). Like Git, it now refuses, unless `--force` is given.
- **Fixed: `rm` refused files that are already deleted.** After `rm a`, `veyra rm a` failed with "'a' has local changes",
  and one missing file made `rm -r <directory>`, `rm a b` and `rm 'd/*'` fail as well. A file that is gone has nothing left
  to lose, so it is now taken out of the index, as in Git, also if it has staged changes.
- **Fixed: `rm` removed files outside the sparse checkout.** Files with the skip-worktree mark, and those that the sparse
  checkout leaves out, now stay, with and without `--cached` and `--force`. If that is all that a path selects, `rm` says
  so and exits with 1. The new `--sparse` removes them.
- **Fixed:** `rm -f` of a file that a directory with other files took the place of now fails, as in Git, instead of only
  removing it from the index. Nothing in that directory was or is deleted.
- `rm` takes Git's `-n`/`--dry-run`, `-q`/`--quiet`, `--ignore-unmatch`, `--sparse`, and `--pathspec-from-file=<file>` with
  `--pathspec-file-nul`. An `rm` that removes nothing is not recorded as an operation.

## 1.3.31

- **Fixed: `undo` did nothing, and `redo` said "nothing to redo", if `git status` ran while files were in conflict.**
  `git status` (which many editors run in the background), `git diff` and others write the index again to remember
  the time and size of files. During a merge, cherry-pick, revert, rebase or stash with conflicts, Veyra took that
  for a change made outside of it and recorded an `external` operation. `veyra undo` then undid that one, which changed
  nothing, instead of your last command, and `redo` was over. Now only what really changed counts: the files, their
  versions in conflict, and their assume-unchanged, skip-worktree and intent-to-add marks. Such entries that
  earlier versions recorded stay in `op log`, but `undo` and `redo` pass over them.
- **Fixed:** during conflicts, `undo` of `git update-index --assume-unchanged` or `--skip-worktree` did nothing. It takes
  the mark back now. And undoing something else no longer brings back a mark that you took off since.
- **Fixed:** with a split index (`core.splitIndex`), which Veyra reads but doesn't write, `undo` during conflicts could
  forget which files were in conflict, so that they looked deleted. The journal now has all of them.
- **Fixed:** `undo` said "nothing needed to change" when it brought back that a merge, cherry-pick or revert was in
  progress. It says so now, and `redo` says when nothing needed to change.

## 1.3.30

- **Fixed: files in conflict were also listed as deleted.** While a merge, cherry-pick, revert, rebase or `stash pop` is
  stopped with conflicts, `status` listed each file in conflict that HEAD has twice: under "Unmerged paths", which is
  right, and as deleted under "Changes to be committed", which is not, because nothing is staged for it. `status --short`
  was right. The other commands that look at the staged changes had the same mistake:
  - `status --json` had these files with status `D` in `staged`, and the viewer counted them as staged.
  - `diff --staged` showed them as deleted. It now names them as unmerged, exactly like Git, also with `--stat`,
    `--name-only` and `--name-status`. With `--semantic`, it leaves them out.
  - `impact`, `analyze`, `ai explain`, `ai review` and `ai risks` with `--staged`, and `commit --smart --dry-run` took them
    for deleted. `analyze` could report that database resources are removed, for example.
  - When there was nothing to restore, `restore` counted them in its hint about staged changes, and advised a command that
    would have thrown away the version of the other side. `undo` of a commit could say that its changes are still
    staged when only conflicts were left.
  - `intent verify`, with and without `--staged`, said for a guard on a file in conflict that there is no such file.
  - `op show` listed files that an operation left in conflict as deleted (`D`). It now marks them with `U`.
- **Fixed:** `security scan`, with and without `--staged`, skipped files in conflict, so it could miss a secret in one.
- **Fixed:** `describe --dirty` didn't add `-dirty` when all that is left to commit are conflicts in files that HEAD
  doesn't have.

## 1.3.29

- **Fixed: `log` refused ranges.** `veyra log A..B` failed with "unknown revision". It now takes what `git log` takes, also
  several at once and together with all other options: `A..B`, `A..`, `..B`, `A...B`, `^A B`, `A^!` (only A), `A^@` (its
  parents) and `A^-<n>`. It shows the same commits as Git, in the same order. `shortlog`, `format-patch` and
  `release notes` take the same ranges. Before, they only knew `A..B` and `A..`.
- **Fixed:** `log -- <paths>` took the paths for revisions. It now shows the commits that change these files or directories
  (wildcards work too). Like Git, it leaves out side branches of which nothing is left: if a merge has the same
  content as one of its parents, it goes on with that one. Paths that exist don't need the `--`. With `--stat`, only the
  files in the paths are listed.
- **Fixed:** `log` and `shortlog` sort commits of the same second like Git.
- **Fixed:** `log --graph` is closer to Git's: the commits of a branch stay together, `-n` keeps the first commits of the
  graph instead of the newest ones, and `--trailer` is no longer ignored. Where a branch ends in the middle, the lanes
  to the right of it move over.
- **Fixed:** `log --stat` failed at the oldest commit of a shallow clone.
- **Fixed:** commands that take a single revision, like `show`, say so when they get a range, instead of "unknown revision".

## 1.3.28

- **Fixed: a merge commit could delete files that were in conflict, without a warning.** During a merge with
  conflicts, a command that changed the index for *another* file (`restore --staged`, `unstage`, `reset <paths>`,
  `rm`, `mv`, `add -p`, `apply --cached` and `--index`, `switch -c`, `checkout -b`) forgot which files were in conflict.
  They then looked like staged deletions, and `veyra commit` recorded the merge with these files deleted instead of
  refusing. The same happened with the conflicts of a cherry-pick, revert, rebase or stash. The file itself stayed
  in the working tree, as an untracked file.

  **Affected: every version up to 1.3.27**, from the first one. To look for merge commits that deleted files both sides
  had, run this in Git Bash or another POSIX shell:

  ```sh
  git log --all --merges --diff-filter=D -c --name-only --format='%n%h %ad %s' --date=short
  ```

  It lists every merge commit, and below it the files that it deleted although all its parents had them. Usually
  there are none, so check each one. For the other operations, and for files that one side had deleted or renamed,
  look at the deletions in the commits that you finished after a conflict (`git log --diff-filter=D --name-only`). `git checkout <commit>^ -- <file>` brings a file back.
- **Fixed:** on case-sensitive file systems (Linux), `add` and `commit -a` put a file in conflict that only the
  other side has into the index twice: one that you deleted and they changed, or that they renamed. `status` also listed
  it as untracked. `veyra commit` was not affected, but a `git commit` after `veyra add` stored a broken tree, which
  `git fsck` reports as `duplicateEntries`. This also was so in every version.
- **Fixed:** what the commands do with a file in conflict itself is now like Git:
  - `rm <file>` and `rm --cached <file>` remove it, which resolves the conflict. Before, they said that it isn't tracked.
  - `restore --staged <file>` and `reset <file>` resolve it with HEAD's version and leave other conflicts alone. If HEAD
    doesn't have the file, `restore --staged` refuses.
  - `mv` refuses to move it, also as part of a directory.
  - `apply --cached` and `--index` refuse a patch for it.
- **Fixed:** `switch`, `checkout <branch>`, `merge`, `cherry-pick`, `revert`, `rebase`, `am` and `commit --split` refuse
  while files are in conflict, also after a `stash pop`. Before, some of them went on and lost the conflicts. A new
  branch at the same commit (`switch -c`, `checkout -b`) keeps them.
- **Fixed:** `reset`, `reset --hard`, `switch --force` and `checkout --force` end a merge, cherry-pick or revert
  that stopped, as `git reset` and `git checkout -f` do. Before, the next commit still became a merge commit, without the
  changes of the other side.
- **Fixed:** `undo` and `redo` bring back exactly which files were in conflict, with all their versions, and that a
  cherry-pick or revert was in progress, with its prepared message. A `commit -a` that fails (because of a hook, for
  example) also leaves the conflicts as they were.

## 1.3.27

- **Fixed:** `checkout <commit> -- <paths>` did what `restore --source=<commit>` does: it changed only the
  working tree. It now also stages the files, as in Git, and is otherwise like Git too:
  - Files that the commit doesn't have stay. Before, `checkout <commit> -- <directory>` deleted them.
  - If one of the paths isn't in the commit, it fails and changes nothing. Before, such a file was deleted.
  - A change of only the executable bit is taken over, a conflict in a file is resolved with the commit's
    version, and a file can take the place of a directory.

  `veyra undo` puts back the files and what was staged. `restore --source=<commit>` still changes only the
  working tree. **If a script relied on the old behaviour, use that.**
- **Changed:** where Git silently loses files, `checkout <commit> -- <paths>` refuses: it overwrites ignored
  files, and files too large for a checkpoint, only with `--force`, and never deletes a directory that has
  such files or another repository in it.
- **Added:** `checkout <commit> <paths>` and `checkout <paths>` work without `--` for more than one argument,
  as in Git.
- **Fixed:** `checkout -- <file>`, `restore <file>` and `discard <file>` during a merge dropped the conflicts
  of all other files from the index, which then looked like staged deletions.
- **Fixed:** in a sparse checkout, `undo` brings back an edited file that is outside of the selected directories,
  and removes one that wasn't there before.

## 1.3.26

- 1.3.25 as described below, which was tagged but not published: one of its new tests failed on macOS.
  The fault was in the test. Veyra itself is the same.

## 1.3.25

- **Fixed:** commands that rewrite the index dropped the marks that `git update-index
  --assume-unchanged` and `--skip-worktree` set, and forgot files added with `git add -N`. That was
  every command except `add` and `commit`: `restore`, `unstage`, `rm`, `mv`, `reset`, `switch`,
  `merge`, `rebase`, `cherry-pick`, `stash`, `undo` and others. A local configuration file kept out of commits
  that way was committed again by the next `commit -a`. The marks now last as long as in Git: until the
  entry is replaced by another version, and skip-worktree also beyond that when `switch`, `merge` or
  `reset` replaces it. **If you rely on these marks, check them with
  `git ls-files -v`** (`h` and `S`) and set those again that are gone.
- **Fixed:** `switch`, `merge`, `rebase`, `cherry-pick` and `reset --hard` overwrote a file that was marked
  so and edited if the commit had another version of it, and the checkpoint didn't have your
  version. They refuse now, as Git does. `switch --force` still overwrites it. `rm` refuses too without
  `--force`, and so does `sparse set` for a file that would leave the sparse checkout.
- **Fixed:** checkpoints contain what is really in files marked so, instead of what is staged, so `undo`
  and `checkpoint restore` bring it back. `undo` and `redo` also restore the marks. (Operations recorded by
  earlier versions don't have them; undoing those leaves the marks and those files as they are.)
- **Fixed:** `restore --staged`, `unstage`, `reset -- <path>`, `rm --cached` and `mv` work for files added
  with `git add -N`, as in Git.

## 1.3.24

- **Fixed (privacy):** some commands read the file a symbolic link leads to, also outside the
  repository. A cloned repository with a link to a private file could get that file into a request
  to the AI provider you configured: `veyra intent suggest` sent it when the link was among the named
  paths, and `veyra ai resolve` (`merge --assist`) when the link was in conflict, where accepting the
  proposal also overwrote the file. The scan for secrets before sending still applied, but other text
  went through. Both now skip links and say so. `ai explain`, `ai review` and `ai risks` leave out
  tracked files that are now below a junction (Windows), with a warning.
- **Fixed:** `veyra security scan`, `veyra intent verify` and the intents in `veyra serve` followed
  links in the working tree, so they reported findings from, or accepted a guard because of, files
  outside the repository. Links are left out now, as they always were with `--staged` and `--rev`, and
  so are tracked files whose directory was replaced by a link or a junction. A guard whose only path
  is a link is therefore reported as violated.
- **Fixed:** the files in `.veyra/` were read, and by `security allow` and `intent create` also
  written, through links out of the repository. Veyra refuses that now and says which file it is. Links
  to files in the repository still work.
- **Fixed:** `veyra apply` patched the text of the file a link leads to and stored the result as the
  link's target. The content of a link is its target, as in Git, and a file below a link is refused.
- **Fixed:** `rerere` could record the file a link leads to as a resolution, and `submodule add` staged
  the content of a linked `.gitmodules`. The first is skipped now, the second refused, as in Git.

## 1.3.23

- **Fixed:** an edit could be hidden from `status`, and left out of `commit -a`, in both Veyra and
  Git. It happened to a file that was edited without changing its size, in the same second as it was
  checked out or staged, when Veyra then wrote the index for something else (`veyra add other`).
  Every command that writes the index now does what Git's documentation (`racy-git`) asks for: it
  reads the files that the size and time say too little about, and marks those that were edited.
  Other files aren't read. To find edits that are hidden already, make the index look old
  (`touch -t 200001010000 .git/index`) and run `git status`, which then reads every file.
- **Fixed:** `veyra undo` (or `redo`) that brought back an unstaged edit could record the file as
  unchanged, which hid the edit in the same way. The same went for an undo that restores a conflicted
  index.
- **Fixed:** `veyra status` missed that a file was emptied, if Git had marked its entry for that
  reason before.

## 1.3.22

- **Fixed:** naming a symbolic link on the command line acted on what the link leads to. `veyra add
  link` staged nothing for the link and said nothing, so it was left out of the commit;
  `veyra rm link` and `veyra mv link new` removed or moved the *target*; and a link that leads
  outside the repository was refused. As in Git, the link itself is meant now, also if it leads
  nowhere or outside the repository. This covers every command that takes paths: `add` (also with
  `-f`, and for ignored links), `restore`, `unstage`, `checkout --`, `rm`, `reset`, `diff`, `mv`,
  `clean`, `grep`, `blame` and `checkpoint restore` / `diff`.
- **Fixed:** a path through a link in the repository, such as `linkdir/x`, silently stood for the
  file in the directory the link leads to. It is refused now (`beyond a symbolic link`), as in
  Git. Working from inside a linked directory still works, and `..` there means the parent of the
  real directory, as in Git.
- **Fixed:** `veyra mv f link` moved `f` into the directory the link leads to, or replaced a broken
  link without asking. A link in the way now needs `--force`, which replaces the link.
- **Fixed:** on Windows, links were stored with `\` in their targets, so Git showed them as modified
  right after the commit and they didn't work on other systems. They were also written back in a
  form that Windows can't follow when they lead to a directory or through one. To correct
  a link that was committed with `\`, stage it again with `veyra rm --cached link` and
  `veyra add link`.
- **Fixed:** when a directory with tracked files was replaced by a symbolic link, Veyra took the files
  the link leads to for the tracked ones, and `rm`, `reset --hard` or `switch` could delete those,
  even outside the repository. The tracked files now count as deleted, as in Git, and Veyra never
  deletes anything through a link. Replacing a link by a file no longer changes the permissions of
  the file it leads to, and `grep` doesn't search what links lead to.

## 1.3.21

- **Fixed:** on Windows, a path whose directories no longer exist was refused with
  `… is outside the repository`. After `d` was deleted, `veyra add d/e/f` couldn't stage the
  deletion and `veyra restore d/e/f` (also with `--source`) couldn't bring the file back, because
  Veyra looked only one directory up for a part of the path that exists. It now goes up as far as
  needed, as Git does. This covers every command that takes paths: `add`, `restore`, `unstage`,
  `checkout --`, `rm`, `reset`, `diff`, `grep`, `clean`, `blame`, `mv`, `checkpoint diff` and
  `checkpoint restore`. On Linux and macOS it only happened when the path (or `-C`) went to the
  repository through a symbolic link.
- **Fixed:** a missing path below a link (a symbolic link, or a junction on Windows) that leads out
  of the repository, such as `link/missing/x`, was taken for a path inside it on Linux and macOS.
  It is refused now, and so is a path below a link that leads nowhere.
- **Fixed:** with a relative `-C` directory, such as `veyra -C . add ../k`, a path outside the
  repository was taken for the one of the same name inside, and a deleted file at the top was
  refused.
- **Fixed:** the `outside the repository` message no longer shows the repository's path with a
  `\\?\` in front on Windows.

## 1.3.20

- **Fixed:** files were written with the wrong line endings when a checkout brought in, changed or
  removed the `.gitattributes` that governs them. Veyra read the attributes on disk, which still
  belonged to the state being left, so with `core.autocrlf=true` and a branch that adds
  `gen/** text eol=lf` together with `gen/a.txt`, `veyra switch` wrote CRLF where Git writes LF
  (and in some cases left files that `git status` shows as modified). `ident`, `-text` and
  external filters were affected in the same way, in every directory's `.gitattributes`. Veyra now
  reads them from the state being checked out, and from disk only where that state has none, as Git
  does. This covers `switch`, `checkout`, `merge` (also fast-forward and conflicted), `pull`,
  `reset --hard`, `cherry-pick`, `revert`, `rebase`, `stash`, `sparse` and `clone --scope` /
  `--filter`. `restore` follows the attributes on disk as they are once it is done, and `apply` /
  `am` those from before the patch, both as in Git. Files already written with the wrong line
  endings stay as they are until they are checked out again (`git add --renormalize` isn't
  needed: what was committed is correct).
- **Fixed:** `undo`, `redo` and `checkpoint restore` had the same problem and could bring files
  back with other line endings than they had. They now use the attributes that were in effect when
  the snapshot was taken, also when only some of its files are restored.

## 1.3.19

- **Fixed:** files and directories with `[`, `]`, `*` or `?` in their names, such as every Next.js
  dynamic route (`src/[id]/page.tsx`), couldn't be named on the command line. Veyra read the
  argument only as a wildcard, where `[id]` stands for one of the letters `i` and `d`. So
  `veyra add "src/[id]/page.tsx"` stopped with `the following paths are ignored by .gitignore`
  although nothing was ignored, `restore`, `checkout --`, `rm` and `restore --staged` / `reset`
  found nothing, and `diff`, `grep`, `clean` and `checkpoint diff` silently showed nothing. As in
  Git, such an argument now selects the file or directory of that name as well as what the
  wildcard matches. Also as in Git, wildcards work after `./` and `../` and in absolute paths,
  and wildcard characters in the current directory's own path are just part of its name.
- **Fixed:** `commit -a` left changes to such files out of the commit without saying so, and
  `add -u` refused them. Both could also stage an untracked file whose name happened to match,
  and both failed with `… is outside the repository` after a directory was deleted. The files
  Veyra finds by itself are now always taken by name; so are those staged by `add -p` and
  `ai resolve`.
- **Fixed:** `veyra checkout "src/[id]/page.tsx"` (without `--`) said the path is not a valid ref
  name instead of restoring the file, and `veyra rm "src/[ab]/page.tsx"` asked for `-r` although
  it removes no directory.
- **Fixed:** `veyra add -f` with the same ignored file named twice wrote two index entries for it,
  which Git refuses to read (`multiple stage entries for merged file`). It is added once now.

## 1.3.18

- **Fixed:** `status` (and every command that scans the working tree first: `diff`, `add`,
  `commit -a`, `checkpoint`, the automatic checkpoints, `stash`, …) could fail with
  `status failed: failed to fill whole buffer` when another program saved a tracked file while
  Veyra was reading it. The scan looks at a file's size and then hashes that many bytes; an
  editor, build tool or test that truncates and rewrites the file in between made the read come
  up short (and one that deleted it, `not found`). Git's index and refs were never the problem:
  Veyra reads those through the handle it opened, which Git's rename-into-place doesn't touch.
  A scan that races a writer now looks again, up to ten times with a short pause, and only if
  the files never hold still does it stop, with
  `files in the working tree kept changing while Veyra read them` and a hint to run the command
  again. Other errors are reported at once, as before.

## 1.3.17

- **Fixed:** a signed annotated tag (`veyra tag -s`, `-a` / `-m` / `-F` with `tag.gpgSign`, and
  `veyra release prepare --sign`) had a blank line between its message and its signature that
  Git doesn't write, so the tag object differed from the one `git tag -s` makes from the same
  message. Git and Veyra verified the tags all the same; they now are the same object, with the
  signature straight after the message, whatever `gpg.format` is. Signed commits were already
  identical to Git's.

## 1.3.16

- **Fixed:** message clean-up ignored `core.commentChar` and `core.commentString`: Veyra always
  treated lines starting with `#` as comments and wrote `#` in front of the text it adds for
  you. With another comment string configured, Git and Veyra stored different messages from
  the same input: `tag -m` / `-F`, a commit message written in the editor (also `--amend`, a
  merge or cherry-pick finished with `commit`, and `rebase -i` reword and squash), and
  `cherry-pick --continue` / `revert --continue` dropped the `#` lines Git keeps and kept the
  lines Git drops. Veyra now reads the setting as Git does (either key, the last one set
  winning; any string, such as `;` or `//`) and uses it for clean-up and for the comment lines
  it writes: the editor template's help, the conflict list in `MERGE_MSG`, the squash header
  and the `rebase -i` todo list (where, as in Git, only lines starting with the comment string
  are comments, so a `#` line is refused when it is `;`). `core.commentChar=auto` works as in
  Git: a commit message being written gets the first of `# ; @ ! $ % ^ & | :` that no line
  begins with (a trailing block of `#` and blank lines, such as the conflict list, doesn't
  count), and everything else uses `#`. With no setting, nothing changes. An empty setting is
  an error, as in Git.
- **Fixed:** `veyra commit --no-edit` while finishing a conflicted merge dropped the
  `# Conflicts:` list from the message. Without an editor Git cleans up whitespace only and keeps
  it, and Veyra now does too. Likewise `veyra commit -m` / `-F` while finishing a cherry-pick or
  revert kept its comment-looking lines only in Git; Veyra now keeps them as well.
- **Fixed:** the editor template for a new commit started with two blank lines instead of
  Git's one.

## 1.3.15

- **Fixed:** `veyra commit --dry-run` made a real commit. In 1.3.14 and earlier, `--dry-run` was
  only honoured together with `--smart` or `--split`; a plain `commit --dry-run` (with or without
  `-m`, also with `-a`, `--amend` or `--allow-empty`) ran the hooks and created or amended the
  commit as if the flag were absent, and with `-a` also staged the changes. It now commits
  nothing and changes nothing, as in Git: it lists what would be committed in the layout of
  `git status` (with `--amend`, compared with the parent of the commit it would replace), runs no
  hooks and no editor, leaves the index alone even with `-a`, records nothing in the journal, and
  exits 0 when there is something to commit and 1 when there is not. If you used
  `commit --dry-run` before, check `veyra op log`: each such run is there as a normal commit and
  can be undone with `veyra undo`.
- **Fixed:** `veyra push --dry-run` sent nothing but still wrote a journal entry claiming refs
  were updated (for example "push to origin: 1 ref(s) updated"). A dry-run push now leaves no
  journal entry.

## 1.3.14

- **Fixed:** several spellings of options Veyra already supports were rejected as unexpected
  arguments (exit 2) although Git accepts them. Veyra now accepts them with the same meaning:
  `commit -q` / `--quiet` (no summary after a successful commit, as in Git; the commit is the
  same), `commit -n` (short for `--no-verify`), `notes add` / `notes append --message`
  (`--message=<text>` too), `stash -k` / `stash push -k` (`--keep-index`), `grep --name-only`
  (`-l`), `worktree add -d` (`--detach`), and `ls-remote` / `remote refs` `-t` (`--tags`) and
  `-b` / `--branches` (`--heads`).

## 1.3.13

- **Fixed:** an annotated tag with an empty message (`tag -m ''`, `tag -m '# only a comment'`,
  `tag -F <empty file>`) was written without the blank line that ends the header, so its bytes
  (and object id) differed from the tag Git makes from the same arguments. Veyra now writes
  that blank line, as Git does; tags with a non-empty message, and signed tags, are unchanged.

## 1.3.12

- **Fixed:** `-m` on `veyra tag`, `notes add`, `notes append` and `merge` now gives the message
  Git stores for the same arguments, byte for byte, with the same clean-up as `-F`. Stored
  messages change in these cases: a tag's `-m` text loses its `#` lines (as `tag -F` already
  did), and `tag -m ''` makes a tag with an empty message instead of one holding the tag's name;
  a note's `-m` text loses trailing whitespace, leading and trailing blank lines and runs of
  blank lines (`#` lines stay, as in Git); a note whose `-m` text is empty after that adds no
  note (`notes add -f` removes the old one, `notes append` leaves it alone) instead of storing a
  blank note. `merge -m` and `tag -m` (also `tag create -m`) can now be repeated, as in Git, each
  `-m` becoming a paragraph; they used to be a usage error. An empty `merge -m` message is
  refused before anything changes, like an empty `merge -F`, instead of making a merge commit
  with an empty message. `commit -m` already matched Git and is unchanged.

## 1.3.11

- **Fixed:** `veyra commit -m <text> -F <file>` (also `-F -`, `--file`, and with `--amend`)
  used to be accepted: it committed the `-m` text and silently ignored the file, so a commit
  could carry the wrong message with no sign of it. Git refuses the combination, and Veyra now
  does too: it is a usage error (exit 2) naming both options, and nothing is committed or
  staged. Give the message with either `-m` or `-F`, not both.

## 1.3.10

- **Fixed:** `veyra tag`, `notes add`, `notes append` and `merge` rejected `-F <file>` /
  `--file`, which Git accepts. They now read the message from the file (`-F -` reads standard
  input) and store what Git stores: `tag -F` makes an annotated tag, drops `#` lines and can't be
  combined with `-m`; for notes and merge, several `-m` / `-F` become paragraphs in command-line
  order, and an empty note file adds no note. An empty `merge -F` message is refused before
  anything changes. `commit -F` shares the same file reading.

## 1.3.9

- **Fixed:** `veyra commit -F -` (and `--file=-`) treated `-` as a file name and failed with
  "could not read -". As in Git, `-` now reads the message from standard input, with the same
  cleanup as a message file; an empty message is refused, and `-a`, `--assisted-by`, hooks and
  the secret scan apply as usual.

## 1.3.8

- **Fixed:** the `--stat` graph (`log`, `show`, `diff`) could draw one `+` or `-` too many for
  a file with both insertions and deletions when the graph was scaled down, so it disagreed with
  Git. When the two scaled runs add up to more than the scaled total, the side with more changed
  lines now gives one sign up, as Git does.

## 1.3.7

- **Fixed:** `veyra log --stat` was rejected as an unexpected argument. It now prints each
  commit's diffstat as `git log --stat` does (also with `--oneline`, `-n` and revisions): the
  root commit is compared with the empty tree and merges get no stat. With `--json`, each commit
  gains a `stat` object (`null` for merges); `--graph --stat` is a usage error. `show --stat` and
  `diff --stat` share the new layout, which now matches Git's (count column width, `Bin a -> b
  bytes`, graph scaling, shortened long paths, singular/omitted summary parts). Renames are
  still shown as a deletion plus an addition.

## 1.3.6

- **Fixed:** `veyra add <ok-path> <ignored-path>` refused the whole command and staged nothing,
  so a following `commit` said "nothing to commit". It now matches Git: every non-ignored path
  is staged, the ignored ones are listed with the `--force` hint, and the exit status is 1.
  Naming only ignored paths (or an ignored directory) also exits 1; ignored files inside a
  directory you name are still skipped silently.

## 1.3.5

- **Fixed:** `veyra fetch` counted every ref it merely checked as "updated", so a fetch that
  changed nothing was journaled as `fetch origin: N ref(s) updated` and printed one
  `up-to-date` line per ref. Only refs that really changed (new, moved, forced) are counted
  and listed now; an unchanged fetch is journaled as `0 ref(s) updated` and prints
  `<remote>: already up to date`. `pull` shares the fix. Undo snapshots are unchanged.

## 1.3.4

- **Fixed:** `veyra branch --show-current` now prints the current branch name, including
  before the first commit. Detached HEAD produces no output, matching Git.

## 1.3.3

- **Fixed:** `veyra log --oneline -2` now accepts Git's numeric shorthand for `-n 2`. The
  last count wins when you combine `-<count>`, `-n` and `--max-count`. Arguments after
  `--` are left untouched.

## 1.3.2

- **Fixed:** `veyra attest run -- <words>` joined its words with spaces and handed them to `sh -c`,
  so a word containing a space or a backslash (any path under `C:\Program Files`) was split and
  unescaped, and the run was recorded as a failed test. Several words are now quoted, one word is
  still a shell line (`"npm test && npm run lint"`), the original argv is recorded as `argv`, and
  a command that can't be started (exit 126/127) is reported instead of attested as a failure.
- `veyra discard` points at `veyra restore --staged --worktree` when the paths have staged changes,
  and `veyra undo` of a commit says that its changes were left staged.
- A leading UTF-8 byte-order mark is dropped from commit messages (`commit -F` with a file written
  by Windows PowerShell 5.1).

## 1.3.1

The first release with downloadable binaries, and the first whose test suite has passed on Linux
and macOS as well as Windows (CI runs on all three on every push). Veyra itself is unchanged
from 1.3.0; the first CI runs only found problems in the tests and the release workflow.

- **Fixed (tests):** the interactive-rebase tests used GNU `sed -i` as their todo editor, which
  macOS's BSD `sed` doesn't accept; they use small awk scripts now.
- **Fixed (tests):** the `format-patch` / `am` test applied patches in directory-listing order,
  which is arbitrary on Linux.
- **Fixed (release):** the Intel macOS build used GitHub's retired `macos-13` runner, so the release
  could never finish; it runs on `macos-15-intel`.
- COMPATIBILITY.md lists Linux and macOS as tested by CI; the beta note stays until Veyra has seen
  daily use there.

## 1.3.0

Veyra is labelled **beta**: it is tested against real Git on Windows, but Linux and macOS have no
CI results yet (README, COMPATIBILITY.md and STABILITY.md now say so).

**Interoperability with Git**

- Rebases (`.git/rebase-merge`), bisect sessions (`BISECT_*`, `refs/bisect/*`) and multi-commit
  cherry-picks and reverts (`.git/sequencer`) use Git's own state, so either tool can continue,
  skip or abort what the other started. State left by older Veyra versions is migrated.
- Partial clones: `clone --filter=blob:none | blob:limit=<n> | tree:<depth>`, configured exactly as
  Git configures them. Missing objects are fetched on demand, in batches before checkouts and
  merges; `--filter` with `--scope` downloads only the scope's files; `veyra backfill` fetches the rest.
- Shallow clones: `clone --depth`, `fetch --depth`, `fetch --unshallow`.
- Merge strategies: `-s ours`, `-s subtree`, `-X ours`, `-X theirs`, `-X subtree=<dir>`, and octopus
  merges of several branches (refused before anything changes if any of them conflicts).
- Non-cone sparse checkout (`sparse set --no-cone`), with Git's pattern rules.
- Git LFS is covered by the tests: clean filter on `add`, upload by the `pre-push` hook, smudge on
  checkout.
- The `pre-rebase` and `post-rewrite` (after `commit --amend`) hooks run.
- `status --porcelain`.
- Reftable repositories are refused with the conversion command (`git refs migrate
  --ref-format=files`) instead of an obscure error.

**Veyra features**

- `veyra doctor --full`: every object read back, rehashed and parsed, pack checksums verified, and
  everything reachable from references, `HEAD` and the index checked to exist (allowing for
  partial and shallow clones).
- Code intelligence for C, C++, C#, Ruby, PHP, Kotlin, Swift, Scala, Bash, Lua and Elixir:
  semantic diff, structural merge and impact analysis, including import resolution (`#include`,
  `using`, `require`, PSR-4, packages, Swift targets, `source`, Lua modules, Elixir aliases).
- `commit --split` can split one file's change by hunk across several commits.
- Analyzer plugins: `[[plugin]]` programs in `.veyra/analyzers.toml` that read the change as JSON
  and report findings. They run only after you trust their exact definition locally
  (`veyra analyze --trust-plugin <id>`). See docs/PLUGINS.md.
- The documentation is an mdBook site (`book.toml`), published to GitHub Pages by
  `.github/workflows/docs.yml`.

**Fixed**

- Commits in a partial clone failed because the tree writer required every blob to be present.
- `clone --filter=tree:<depth>` failed at checkout; trees are now fetched when first needed (with
  `blob:none`, as Git does), and `doctor` no longer reports them as missing.

## 1.2.0

- `veyra serve`: a local, read-only web viewer for the data a Git host can't show — signature status,
  AI-assistance and intent trailers, attestations, notes and semantic changes per commit; the undo
  journal with the current position; checkpoints; intents and their guards; impact; the branch
  tree. Loopback only, one-time key, Host checking, GET only.
- A reusable GitHub Action (`.github/actions/veyra-review`) that posts Veyra's impact, analyzer,
  semantic-diff and signature results on pull requests.

## 1.1.0

Git parity for the remaining commands, each checked against Git in the end-to-end tests:
`shortlog`, `describe`, `grep`, `bisect` (with `run`), `format-patch`, `apply`, `am`, `notes`,
`archive` (tar, tar.gz, zip), `bundle`, `remote refs` / `ls-remote`, and the plumbing commands
`write-tree`, `commit-tree`, `update-ref`, `for-each-ref`, `merge-base`, `pack-objects`.
New: `veyra release notes / prepare / verify`.

## 1.0.0

Hardening and the 1.0 promise.

- Property tests and cargo-fuzz targets for the delta codec, the journal, conflict normalization,
  Tree-sitter analysis, policy files and secret scanning.
- **Fixed:** decoding a malformed Git delta could panic (found by the property tests).
- **Fixed:** a status run could overwrite the index with a stale copy if Git staged something at
  the same moment; every index write is now compare-and-swap under `index.lock`.
- **Fixed:** commits Git made while a checkpoint was running were attributed to the checkpoint,
  so `undo` could refuse to undo them; checkpoints now record no state change of their own.
- **Fixed:** on Windows, commands racing for the journal lock could fail with "Access is
  denied"; they now wait their turn (up to 30 s).
- Non-cone sparse-checkout patterns are refused instead of being misread.
- Release workflow, install scripts with checksum and provenance verification, Homebrew and
  winget manifests; compatibility matrix and stability promise.

## 0.5.0

Optional AI (Claude API or a local command; off by default): `ai explain / review / summarize /
risks / resolve`, `commit --smart / --split`, `merge --assist`, `intent suggest`. Deterministic
`veyra analyze --migration / --infra`. A torn journal line no longer corrupts the log.

## 0.4.0

Code intelligence: `diff --semantic`, structural merge of conflicts in different symbols,
`veyra impact`, rerere in Git's rr-cache format. `merge --abort` after an `undo` now restores the
right state.

## 0.3.0

Signing and verification, attestations, worktrees, submodules, sparse checkout and
`clone --scope`, maintenance, SHA-256 repositories, performance budgets.

## 0.2.0

Push (with deltas), stash, cherry-pick, revert, rebase and `rebase -i`, `add -p`, hooks, blame,
`log --graph`, `clean`, `sync`, `branch graph / explain`.

## 0.1.0

The first release: a Git-compatible core with undo for every operation, checkpoints, secret
scanning, intents, `explain` and `doctor`.
