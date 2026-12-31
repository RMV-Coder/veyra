//! Command-line definitions. Git spellings are canonical; Veyra names are aliases.

use clap::{Args, Parser, Subcommand};

use crate::cmd::revs::{Choice, Look};

const AFTER_HELP: &str = "\
Veyra keeps Git's command names: `veyra <git-command>` works for everything listed here.
Every mutating command is journaled: `veyra undo` reverses it, `veyra op log` shows history.

Plumbing commands keep their git names but are hidden here: rev-parse, rev-list, cat-file, hash-object, ls-files, ls-tree, show-ref.
Docs: docs/COMMANDS.md (git → veyra mapping), docs/DESIGN.md.";

/// The parsed command line, kept for what the derived structs lose: the order of options.
static MATCHES: std::sync::OnceLock<clap::ArgMatches> = std::sync::OnceLock::new();

/// Parse the command line (like `Cli::parse_from`), keeping the raw matches for [`message_parts`].
pub fn parse(argv: Vec<std::ffi::OsString>) -> Cli {
    use clap::{CommandFactory, FromArgMatches};
    let matches = Cli::command().get_matches_from(argv);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.format(&mut Cli::command()).exit());
    let _ = MATCHES.set(matches);
    cli
}

/// One `-m <text>` or `-F <file>` of a command line.
#[derive(Debug, PartialEq)]
pub enum MessagePart {
    Text(String),
    File(std::path::PathBuf),
}

/// The `message` (`-m`) and `file` (`-F`) values of the subcommand at `path` (e.g.
/// `["notes", "add"]`), in command-line order, as git combines them into paragraphs.
pub fn message_parts(path: &[&str], messages: Vec<String>, files: Vec<std::path::PathBuf>) -> Vec<MessagePart> {
    let mut sub = MATCHES.get();
    for name in path {
        sub = sub.and_then(|m| m.subcommand_matches(name));
    }
    // Only ids the command line matched: a subcommand may have no `-F` at all (`tag create`).
    let indices = |id: &str| -> Vec<usize> {
        sub.filter(|m| m.ids().any(|i| i.as_str() == id))
            .and_then(|m| m.indices_of(id))
            .map(|i| i.collect())
            .unwrap_or_default()
    };
    let (mi, fi) = (indices("message"), indices("file"));
    let mut parts: Vec<(usize, MessagePart)> = Vec::new();
    // Without matches (or if they disagree), keep -m before -F.
    let ordered = mi.len() == messages.len() && fi.len() == files.len();
    for (i, m) in messages.into_iter().enumerate() {
        parts.push((if ordered { mi[i] } else { i }, MessagePart::Text(m)));
    }
    let offset = parts.len();
    for (i, f) in files.into_iter().enumerate() {
        parts.push((if ordered { fi[i] } else { offset + i }, MessagePart::File(f)));
    }
    parts.sort_by_key(|(i, _)| *i);
    parts.into_iter().map(|(_, p)| p).collect()
}

/// The commands that take a number as an option, as in `log -2`.
const COUNTED: [&str; 3] = ["log", "rev-list", "reflog"];

/// Clap treats each digit of Git's `log -<count>` as a short flag. Expand the
/// shorthand only for commands that have it, and leave arguments after `--` untouched.
pub fn expand_log_counts(argv: &mut [std::ffi::OsString]) {
    let mut args = argv.iter_mut().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some(name) if COUNTED.contains(&name) => break,
            Some("bisect") => match args.next().and_then(|arg| arg.to_str()) {
                Some("visualize" | "view") => break,
                _ => return,
            },
            Some("--yes" | "--json" | "--no-pager") => {}
            // `-y`, `-C <path>` and `-c <key>=<value>`, also in one argument.
            Some(arg) if arg.len() > 1 && arg.starts_with('-') && !arg.starts_with("--") => {
                match arg[1..].trim_start_matches('y') {
                    "C" | "c" => {
                        args.next(); // This can itself be "log".
                    }
                    rest if rest.is_empty() || rest.starts_with(['C', 'c']) => {}
                    _ => return,
                }
            }
            _ => return,
        }
    }
    let mut is_value = false;
    for arg in args {
        if arg == "--" {
            break;
        }
        // (`-n -1` is a number below zero.)
        let was_value = std::mem::replace(&mut is_value, arg == "-n" || arg == "--max-count");
        if let Some(count) = arg.to_str().and_then(|s| s.strip_prefix('-'))
            && !was_value
            && !count.is_empty()
            && count.bytes().all(|c| c.is_ascii_digit())
        {
            *arg = format!("--max-count={count}").into();
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "veyra", version, about = "Version control that understands your code. Git-compatible, written in Rust.", after_help = AFTER_HELP)]
pub struct Cli {
    /// Run as if started in <path>.
    #[arg(short = 'C', global = true, value_name = "path")]
    pub dir: Option<std::path::PathBuf>,
    /// Let this setting count for this command and the hooks it runs: `veyra -c user.name=Me commit`. Without a value, it
    /// is on. Can be given several times.
    #[arg(short = 'c', value_name = "key=value")]
    pub config: Vec<String>,
    /// For scripts that know it from Git. Veyra never starts a pager.
    #[arg(long)]
    pub no_pager: bool,
    /// Machine-readable JSON output (supported by status, log, branch, op log, checkpoint list, doctor, security, intent).
    #[arg(long, global = true)]
    pub json: bool,
    /// Confirm destructive actions (required in agent mode, VEYRA_AGENT=1).
    #[arg(long, short = 'y', global = true)]
    pub yes: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    // ----- repository -----
    /// Create an empty repository.
    Init {
        directory: Option<std::path::PathBuf>,
        /// Name of the initial branch (default: init.defaultBranch, else `main`).
        #[arg(short = 'b', long = "initial-branch")]
        initial_branch: Option<String>,
        /// Object id format: sha1 (default, maximally compatible) or sha256.
        #[arg(long, value_name = "sha1|sha256")]
        object_format: Option<String>,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Clone a repository into a new directory.
    Clone {
        url: String,
        directory: Option<std::path::PathBuf>,
        /// Check out only this scope from the repository's .veyra/scopes.toml.
        #[arg(long, conflicts_with = "sparse")]
        scope: Option<String>,
        /// Check out only these directories (cone-mode sparse checkout).
        #[arg(long, value_name = "dir")]
        sparse: Vec<String>,
        /// Only the last N commits of history (a shallow clone).
        #[arg(long, value_name = "N")]
        depth: Option<u32>,
        /// Partial clone: leave objects out and fetch them when needed, e.g. `blob:none`,
        /// `blob:limit=1m`, `tree:0`.
        #[arg(long, value_name = "SPEC")]
        filter: Option<String>,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Show the working tree status.
    Status {
        /// Short format (`XY path`).
        #[arg(short, long)]
        short: bool,
        /// Git's stable script format (`--porcelain` / `--porcelain=v1`): the short format,
        /// paths relative to the repository root, never colored.
        #[arg(long, value_name = "VERSION", num_args = 0..=1, default_missing_value = "v1", require_equals = true)]
        porcelain: Option<String>,
    },

    // ----- staging & committing -----
    /// Stage file contents (also stages deletions).
    #[command(visible_alias = "stage")]
    Add {
        paths: Vec<String>,
        /// Stage all changes, including untracked files.
        #[arg(short = 'A', long, conflicts_with = "update")]
        all: bool,
        /// Stage modifications and deletions of tracked files only.
        #[arg(short = 'u', long)]
        update: bool,
        /// Allow adding ignored files.
        #[arg(short, long)]
        force: bool,
        /// Only note that new files are going to be added: `diff` and `commit -a` see them then.
        #[arg(short = 'N', long)]
        intent_to_add: bool,
        /// Choose hunks to stage interactively.
        #[arg(short, long)]
        patch: bool,
    },
    /// Remove files from the index and the working tree.
    #[command(visible_alias = "remove")]
    Rm(RmArgs),
    /// Move or rename a tracked file.
    #[command(visible_alias = "move")]
    Mv {
        source: String,
        destination: String,
        #[arg(short, long)]
        force: bool,
    },
    /// Restore working tree files (or, with --staged, index entries).
    Restore(RestoreArgs),
    /// Discard local changes to files (alias for `restore <paths>`).
    Discard {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Unstage files (alias for `restore --staged <paths>`).
    Unstage {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Record changes to the repository.
    Commit(CommitArgs),

    // ----- history -----
    /// Show commit history.
    Log(LogArgs),
    /// List commits by their ids, for scripts.
    RevList(RevListArgs),
    /// Show where a branch, or HEAD, has been.
    Reflog(ReflogArgs),
    /// Show commits and their changes, or a file as it was: `veyra show v1:src/main.rs`.
    Show(ShowArgs),
    /// Show changes between the worktree, index and commits.
    Diff(DiffArgs),
    /// Show who last changed each line of a file.
    Blame {
        file: String,
        /// Blame as of this revision (default: HEAD).
        #[arg(long)]
        rev: Option<String>,
        /// Only lines in this range, e.g. -L 10,20.
        #[arg(short = 'L', value_name = "start,end")]
        lines: Option<String>,
    },

    // ----- branches -----
    /// List, create, delete or rename branches.
    Branch(BranchArgs),
    /// Switch branches.
    Switch {
        branch: Option<String>,
        /// Create a new branch and switch to it.
        #[arg(short = 'c', long = "create", value_name = "new-branch")]
        create: Option<String>,
        /// Detach HEAD at the given commit.
        #[arg(short, long, conflicts_with = "create")]
        detach: bool,
        /// Overwrite local changes (they are checkpointed first).
        #[arg(short, long, alias = "discard-changes")]
        force: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Switch branches, or restore files with `checkout -- <paths>` (from the index) or
    /// `checkout <commit> -- <paths>` (also stages them).
    Checkout {
        target: Option<String>,
        /// Paths can also be given without `--` if that isn't ambiguous.
        #[arg(value_name = "PATHS")]
        more: Vec<String>,
        /// Create a new branch.
        #[arg(short = 'b', conflicts_with = "paths")]
        new_branch: Option<String>,
        /// Overwrite local changes. With paths: also files that checkpoints don't have, such as ignored ones.
        #[arg(short, long)]
        force: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Join histories together.
    #[command(args_conflicts_with_subcommands = true)]
    Merge {
        #[command(subcommand)]
        command: Option<MergeCommand>,
        /// Branches or commits to merge (more than one makes an octopus merge).
        revisions: Vec<String>,
        /// Merge strategy: `ort` (default; `recursive` is the same), `ours`, or `subtree`.
        #[arg(short = 's', long, conflicts_with = "end")]
        strategy: Option<String>,
        /// Strategy option: `ours` / `theirs` (who wins conflicting hunks), `subtree=<dir>`.
        #[arg(short = 'X', long = "strategy-option", value_name = "OPTION", conflicts_with = "end")]
        strategy_option: Vec<String>,
        /// Just move on to the other branch if it has all commits of this one, and make a merge commit otherwise. (The
        /// default, unless `merge.ff` says something else. The last of `--ff`, `--no-ff` and `--ff-only` counts.)
        #[arg(long, overrides_with_all = ["ff", "no_ff", "ff_only"], conflicts_with = "end")]
        ff: bool,
        /// Always make a merge commit.
        #[arg(long, overrides_with_all = ["ff", "no_ff", "ff_only"], conflicts_with = "end")]
        no_ff: bool,
        /// Refuse if that would take a merge commit.
        #[arg(long, overrides_with_all = ["ff", "no_ff", "ff_only"], conflicts_with = "end")]
        ff_only: bool,
        /// Only change files and index, and prepare the message for an ordinary commit of all that.
        #[arg(long, overrides_with_all = ["squash", "no_squash"], conflicts_with = "end")]
        squash: bool,
        /// Commit the merge (the default).
        #[arg(long, overrides_with_all = ["squash", "no_squash"], conflicts_with = "end")]
        no_squash: bool,
        /// Put uncommitted changes aside, and bring them back when the merge is done.
        #[arg(long, overrides_with_all = ["autostash", "no_autostash"], conflicts_with = "end")]
        autostash: bool,
        /// Don't, even if `merge.autoStash` says so.
        #[arg(long, overrides_with_all = ["autostash", "no_autostash"], conflicts_with = "end")]
        no_autostash: bool,
        /// Take the prepared message as it is. (Veyra always does.)
        #[arg(long)]
        no_edit: bool,
        /// The merge commit's message; several `-m` / `-F` become paragraphs in command-line order.
        #[arg(short, long, conflicts_with_all = ["abort", "quit"])]
        message: Vec<String>,
        /// Read the merge commit's message from a file (`-` reads standard input); several
        /// `-m` / `-F` become paragraphs in command-line order.
        #[arg(short = 'F', long, value_name = "FILE", conflicts_with_all = ["abort", "quit"])]
        file: Vec<std::path::PathBuf>,
        /// Abort the in-progress merge.
        #[arg(long, group = "end", conflicts_with = "revisions")]
        abort: bool,
        /// Conclude the merge after resolving conflicts (same as `commit`).
        #[arg(long = "continue", group = "end", conflicts_with = "revisions")]
        continue_: bool,
        /// Forget the merge, but leave files and index as they are.
        #[arg(long, group = "end", conflicts_with = "revisions")]
        quit: bool,
        /// If conflicts remain, let the configured AI propose resolutions (each needs approval).
        #[arg(long, conflicts_with = "end")]
        assist: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Move HEAD (and optionally the index and worktree) to a commit, or unstage paths.
    Reset {
        #[arg(long, group = "mode")]
        soft: bool,
        #[arg(long, group = "mode")]
        mixed: bool,
        #[arg(long, group = "mode")]
        hard: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
        /// A commit. If paths follow, only what is staged for them is made to match it (default: HEAD).
        target: Option<String>,
        /// Paths can also be given without `--` if that isn't ambiguous.
        #[arg(value_name = "PATHS")]
        more: Vec<String>,
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Create, list or delete tags.
    Tag(TagArgs),
    /// Apply the changes of existing commits onto the current branch.
    #[command(name = "cherry-pick")]
    CherryPick(SequenceArgs),
    /// Create commits that reverse existing commits (safe on shared branches).
    Revert(SequenceArgs),
    /// Replay the current branch's commits on top of another base.
    Rebase(RebaseArgs),

    // ----- remotes -----
    /// Manage remotes.
    Remote(RemoteArgs),
    /// Download objects and refs from a remote.
    Fetch(FetchArgs),
    /// Download the objects a partial clone is missing for the current commit (`git backfill`).
    Backfill,
    /// Fetch, and bring what is new there into the current branch: move on to it, merge it, or rebase onto it.
    Pull(PullArgs),
    /// Update remote refs along with associated objects.
    Push(PushArgs),
    /// Fetch, then fast-forward or rebase the current branch onto its upstream (push only with --push).
    Sync {
        /// Also push the result.
        #[arg(long)]
        push: bool,
    },

    // ----- safety net -----
    /// Undo the last operation (any Veyra command, or a change made with plain git).
    Undo {
        /// Undo a specific operation instead of the latest.
        #[arg(long, value_name = "op-id")]
        op: Option<String>,
        /// Overwrite changes made after that operation (they are checkpointed first).
        #[arg(short, long)]
        force: bool,
        /// Show what would change without changing anything.
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// `veyra undo commit`: same as `veyra undo` when the last operation is a commit.
        #[arg(conflicts_with = "op")]
        what: Option<String>,
    },
    /// Redo the last undone operation.
    Redo {
        #[arg(short, long)]
        force: bool,
    },
    /// Remove the untracked files in the current directory, or those that the paths select (checkpointed first,
    /// so `veyra undo` brings them back, except those that veyra.checkpointExclude leaves out).
    Clean {
        /// Required unless --dry-run (like git's clean.requireForce).
        #[arg(short, long)]
        force: bool,
        /// Only show what would be removed.
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Also remove files in untracked directories. With paths, that is always so, as in git.
        #[arg(short)]
        d: bool,
        /// Don't list the removed files.
        #[arg(short, long)]
        quiet: bool,
        /// Remove the untracked files that these select, instead of those in the current directory.
        paths: Vec<String>,
    },
    /// Set local changes aside (git-compatible refs/stash) and restore them later.
    Stash(StashArgs),
    /// Stash local changes (alias for `stash push`).
    Shelve {
        #[arg(short, long)]
        message: Option<String>,
        #[arg(short = 'u', long)]
        include_untracked: bool,
    },
    /// Re-apply and drop the latest stash (alias for `stash pop`).
    Unshelve { entry: Option<String> },
    /// Inspect and restore the operation log.
    #[command(name = "op", alias = "operation")]
    Op(OpArgs),
    /// Snapshot the working tree without committing; list and restore checkpoints.
    Checkpoint(CheckpointArgs),

    // ----- intelligence & diagnostics -----
    /// Verify signatures of commits and tags.
    Verify(VerifyArgs),
    /// Record verifiable evidence about commits (in-toto statements in git notes).
    Attest {
        #[command(subcommand)]
        command: AttestCommand,
    },
    /// Restrict the working tree to some directories (Git's cone-mode sparse checkout).
    Sparse {
        #[command(subcommand)]
        command: SparseCommand,
    },
    /// Initialize, update or inspect submodules.
    Submodule {
        #[command(subcommand)]
        command: Option<SubmoduleCommand>,
    },
    /// Manage multiple working trees attached to this repository.
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommand,
    },
    /// Repository storage information.
    Storage {
        #[command(subcommand)]
        command: StorageCommand,
    },
    /// Keep the repository fast and small (packing, pruning) — no `git gc` needed.
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    /// Explain what a git or veyra command does, how dangerous it is, and how to recover.
    Explain {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Reuse recorded conflict resolutions (same as `veyra merge resolutions`; Git's rr-cache).
    Rerere {
        #[command(subcommand)]
        command: Option<RerereCommand>,
    },
    /// Deterministic risk checks for database migrations and infrastructure changes.
    Analyze(AnalyzeArgs),
    /// Optional AI assistance: off until configured, always a proposal you approve.
    Ai {
        #[command(subcommand)]
        command: Option<AiCommand>,
    },
    /// Summarize history by author (`git shortlog`).
    Shortlog {
        /// Revision (default: HEAD) or range, such as A..B.
        range: Option<String>,
        /// Only counts.
        #[arg(short = 's', long)]
        summary: bool,
        /// Sort by number of commits.
        #[arg(short = 'n', long)]
        numbered: bool,
        /// Show email addresses.
        #[arg(short = 'e', long)]
        email: bool,
    },
    /// Name a commit after the nearest tag (`git describe`).
    Describe {
        revision: Option<String>,
        /// Also use lightweight tags.
        #[arg(long)]
        tags: bool,
        /// Always use the long format.
        #[arg(long)]
        long: bool,
        /// Show the abbreviated id when no tag is found.
        #[arg(long)]
        always: bool,
        /// Append `-dirty` if the working tree has changes.
        #[arg(long, conflicts_with = "revision")]
        dirty: bool,
    },
    /// Search tracked files (`git grep`).
    Grep(GrepArgs),
    /// Find the commit that introduced a problem by binary search (`git bisect`).
    Bisect {
        #[command(subcommand)]
        command: BisectCommand,
    },
    /// Release notes, preflight checks and tagging, and verification of released tags.
    Release {
        #[command(subcommand)]
        command: ReleaseCommand,
    },
    /// Attach notes to commits without changing them (`git notes`).
    Notes {
        #[command(subcommand)]
        command: Option<NotesCommand>,
        /// Notes ref (default refs/notes/commits).
        #[arg(long, global = true, value_name = "REF")]
        r#ref: Option<String>,
    },
    /// Export commits as patch files in mbox format (`git format-patch`).
    FormatPatch {
        /// `A..B`, a base revision (commits since it), or `-N` style count with --count.
        range: String,
        /// Write the patches into this directory (default: current directory).
        #[arg(short = 'o', long)]
        output_directory: Option<std::path::PathBuf>,
        /// Print to stdout instead of writing files.
        #[arg(long, conflicts_with = "output_directory")]
        stdout: bool,
    },
    /// Apply a patch to the working tree and/or index (`git apply`).
    Apply {
        /// Patch files (`-` for stdin).
        #[arg(required = true)]
        patches: Vec<String>,
        /// Apply to the index only.
        #[arg(long, conflicts_with = "index")]
        cached: bool,
        /// Apply to both the index and the working tree.
        #[arg(long)]
        index: bool,
        /// Only check that it applies.
        #[arg(long)]
        check: bool,
        /// Undo the patch.
        #[arg(short = 'R', long)]
        reverse: bool,
    },
    /// Apply mailed patches (format-patch output) as commits (`git am`).
    Am {
        /// mbox files (`-` for stdin).
        #[arg(required = true)]
        mailboxes: Vec<String>,
    },
    /// Write a commit's tree as tar, tar.gz or zip (`git archive`).
    Archive {
        /// Commit, branch or tag (default: HEAD).
        revision: Option<String>,
        /// Only these paths.
        paths: Vec<String>,
        /// tar, tgz or zip (default: from --output, else tar).
        #[arg(long)]
        format: Option<String>,
        /// Prefix every path, e.g. `project-1.0/`.
        #[arg(long)]
        prefix: Option<String>,
        #[arg(short = 'o', long)]
        output: Option<std::path::PathBuf>,
    },
    /// Move history as a single file (`git bundle`).
    Bundle {
        #[command(subcommand)]
        command: BundleCommand,
    },
    /// Open a local, read-only web viewer: history with signatures and intents, the undo
    /// journal, checkpoints, impact and branches.
    Serve {
        #[arg(long, default_value_t = 7420)]
        port: u16,
        /// Don't open a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Check repository health.
    Doctor {
        /// Also read back and rehash every object, verify pack checksums and check that
        /// everything reachable exists (like `git fsck --full`; slower).
        #[arg(long)]
        full: bool,
    },
    /// What a change can affect: dependents, tests to run, co-changed files and risk, with evidence.
    Impact(ImpactArgs),
    /// Scan for committed or staged secrets.
    Security(SecurityArgs),
    /// Record and verify *why* code exists.
    Intent(IntentArgs),
    /// Get and set configuration (same files as `git config`).
    Config(ConfigArgs),

    // ----- plumbing (hidden from the main help) -----
    #[command(hide = true, name = "rev-parse")]
    RevParse {
        #[arg(required = true)]
        specs: Vec<String>,
        #[arg(long)]
        short: bool,
    },
    #[command(hide = true, name = "cat-file")]
    CatFile {
        #[arg(short = 't', group = "what")]
        kind: bool,
        #[arg(short = 's', group = "what")]
        size: bool,
        #[arg(short = 'p', group = "what")]
        pretty: bool,
        object: String,
    },
    #[command(hide = true, name = "hash-object")]
    HashObject {
        #[arg(short = 'w')]
        write: bool,
        #[arg(required = true)]
        files: Vec<std::path::PathBuf>,
    },
    #[command(hide = true, name = "ls-files")]
    LsFiles {
        #[arg(short = 's', long)]
        stage: bool,
    },
    #[command(hide = true, name = "ls-tree")]
    LsTree(LsTreeArgs),
    #[command(hide = true, name = "show-ref")]
    ShowRef,
    #[command(hide = true, name = "ls-remote")]
    LsRemote {
        remote: Option<String>,
        /// Only refs under refs/heads (`-b`, `--branches`, as in git).
        #[arg(short = 'b', long, alias = "branches")]
        heads: bool,
        /// Only refs under refs/tags.
        #[arg(short = 't', long)]
        tags: bool,
    },
    /// Write the index as a tree and print its id.
    #[command(hide = true, name = "write-tree")]
    WriteTree,
    /// Create a commit object from a tree.
    #[command(hide = true, name = "commit-tree")]
    CommitTree {
        tree: String,
        #[arg(short = 'p')]
        parent: Vec<String>,
        #[arg(short = 'm', required = true)]
        message: Vec<String>,
    },
    /// Set (or with -d delete) a ref, optionally only if it currently has OLD.
    #[command(hide = true, name = "update-ref")]
    UpdateRef {
        #[arg(short = 'd')]
        delete: bool,
        name: String,
        new: Option<String>,
        old: Option<String>,
        #[arg(short = 'm')]
        message: Option<String>,
    },
    /// List refs with a format: %(refname), %(objectname) and %(upstream), each also with `:short`, %(upstream:track),
    /// %(upstream:trackshort), %(objecttype), %(subject), `%%` and a character as `%0a`.
    #[command(hide = true, name = "for-each-ref")]
    ForEachRef {
        patterns: Vec<String>,
        #[arg(long)]
        format: Option<String>,
    },
    /// Best common ancestor of two commits.
    #[command(hide = true, name = "merge-base")]
    MergeBase {
        a: String,
        b: String,
        /// Exit 0 if A is an ancestor of B, 1 otherwise.
        #[arg(long)]
        is_ancestor: bool,
    },
    /// Write a pack of the objects listed on stdin (one id per line) to stdout.
    #[command(hide = true, name = "pack-objects")]
    PackObjects {
        #[arg(long, required = true)]
        stdout: bool,
    },
}

impl Command {
    /// `-q`: only say what goes wrong.
    pub fn is_quiet(&self) -> bool {
        use Command::*;
        match self {
            Init { quiet, .. }
            | Clone { quiet, .. }
            | Switch { quiet, .. }
            | Checkout { quiet, .. }
            | Merge { quiet, .. }
            | Reset { quiet, .. }
            | Clean { quiet, .. }
            | Worktree { command: WorktreeCommand::Add { quiet, .. } } => *quiet,
            Rm(args) => args.quiet,
            Restore(args) => args.quiet,
            Commit(args) => args.quiet,
            Branch(args) => args.quiet,
            Rebase(args) => args.quiet,
            Fetch(args) => args.quiet,
            Pull(args) => args.quiet,
            Push(args) => args.quiet,
            Stash(args) => match &args.command {
                Some(
                    StashCommand::Push { quiet, .. }
                    | StashCommand::Apply { quiet, .. }
                    | StashCommand::Pop { quiet, .. }
                    | StashCommand::Drop { quiet, .. },
                ) => *quiet,
                _ => args.quiet,
            },
            _ => false,
        }
    }
}

#[derive(Args, Debug, Default)]
pub struct RebaseArgs {
    /// Commits not in <upstream> are replayed (default: the branch's upstream).
    #[arg(conflicts_with = "seq")]
    pub upstream: Option<String>,
    /// Replay onto this commit instead of <upstream>.
    #[arg(long, conflicts_with = "seq")]
    pub onto: Option<String>,
    /// Edit the list of commits first: reorder, reword, edit, squash, fixup or drop them.
    #[arg(short, long, conflicts_with = "seq")]
    pub interactive: bool,
    /// Leave out commits that were in the upstream once, but are gone there, by its reflog. (The default if no upstream is
    /// given, unless `rebase.forkPoint` says something else.)
    #[arg(long, overrides_with_all = ["fork_point", "no_fork_point"], conflicts_with = "seq")]
    pub fork_point: bool,
    /// Replay them, too.
    #[arg(long, overrides_with_all = ["fork_point", "no_fork_point"], conflicts_with = "seq")]
    pub no_fork_point: bool,
    /// Put uncommitted changes aside, and bring them back when the rebase is done.
    #[arg(long, overrides_with_all = ["autostash", "no_autostash"], conflicts_with = "seq")]
    pub autostash: bool,
    /// Don't, even if `rebase.autoStash` says so.
    #[arg(long, overrides_with_all = ["autostash", "no_autostash"], conflicts_with = "seq")]
    pub no_autostash: bool,
    /// Commit the resolved conflict and go on.
    #[arg(long = "continue", group = "seq")]
    pub continue_: bool,
    /// Leave out the commit that stopped, and go on.
    #[arg(long, group = "seq")]
    pub skip: bool,
    /// Go back to where the rebase began.
    #[arg(long, group = "seq")]
    pub abort: bool,
    /// Forget the rebase, but leave HEAD, files and index as they are.
    #[arg(long, group = "seq")]
    pub quit: bool,
    /// Only say what goes wrong.
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Args, Debug, Default)]
pub struct PullArgs {
    /// A remote, a URL or a path. Without it, the remote of the current branch.
    pub remote: Option<String>,
    /// What to pull: one or more branches, or `tag <name>`. Without any, the upstream of the current branch.
    #[arg(value_name = "REFSPEC")]
    pub refspecs: Vec<String>,
    /// If both sides have new commits, put yours on top of theirs. (`pull.rebase` or `branch.<name>.rebase` can say so for
    /// good.)
    #[arg(short, long, value_name = "BOOL", num_args = 0..=1, require_equals = true, default_missing_value = "true",
          overrides_with_all = ["rebase", "no_rebase"])]
    pub rebase: Option<String>,
    /// If both sides have new commits, merge them.
    #[arg(long, overrides_with_all = ["rebase", "no_rebase"])]
    pub no_rebase: bool,
    /// Just move on to what is there if this side has no new commits, and make a merge commit otherwise.
    #[arg(long, overrides_with_all = ["ff", "no_ff", "ff_only"])]
    pub ff: bool,
    /// Always make a merge commit.
    #[arg(long, overrides_with_all = ["ff", "no_ff", "ff_only"])]
    pub no_ff: bool,
    /// Refuse if both sides have new commits.
    #[arg(long, overrides_with_all = ["ff", "no_ff", "ff_only"])]
    pub ff_only: bool,
    /// Put uncommitted changes aside, and bring them back at the end.
    #[arg(long, overrides_with_all = ["autostash", "no_autostash"])]
    pub autostash: bool,
    /// Don't, even if `rebase.autoStash` or `merge.autoStash` says so.
    #[arg(long, overrides_with_all = ["autostash", "no_autostash"])]
    pub no_autostash: bool,
    /// Also delete the refs here that follow branches that are gone there.
    #[arg(short, long, overrides_with = "no_prune")]
    pub prune: bool,
    /// Don't delete any refs, even if the settings (`fetch.prune`) say so.
    #[arg(long, overrides_with = "prune")]
    pub no_prune: bool,
    /// Take the prepared message as it is. (Veyra always does.)
    #[arg(long)]
    pub no_edit: bool,
    /// Only say what goes wrong.
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Args, Debug, Default)]
pub struct FetchArgs {
    /// A remote, a URL or a path. Without it, the remote of the current branch.
    pub remote: Option<String>,
    /// What to fetch: names of branches or tags, `<there>:<here>` to update that ref here (`+` in front: also if it loses
    /// commits), or `tag <name>`. Without any, what the settings of the remote say.
    #[arg(value_name = "REFSPEC")]
    pub refspecs: Vec<String>,
    /// Also delete the refs here that follow branches that are gone there.
    #[arg(short, long, overrides_with = "no_prune")]
    pub prune: bool,
    /// Don't delete any refs, even if the settings (`fetch.prune`) say so.
    #[arg(long, overrides_with = "prune")]
    pub no_prune: bool,
    /// Shallow: only the last N commits of each branch.
    #[arg(long, value_name = "N", conflicts_with = "unshallow")]
    pub depth: Option<u32>,
    /// Fetch the rest of a shallow repository's history.
    #[arg(long)]
    pub unshallow: bool,
    /// Only say what goes wrong.
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Args, Debug)]
pub struct GrepArgs {
    pub pattern: String,
    /// Search this revision instead of the working tree.
    pub revision: Option<String>,
    #[arg(short = 'i', long)]
    pub ignore_case: bool,
    #[arg(short = 'w', long)]
    pub word_regexp: bool,
    /// The pattern is a basic one: `+ ? | ( ) {` are plain characters, unless a backslash precedes them. (The default, unless
    /// `grep.patternType` says something else.)
    #[arg(short = 'G', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub basic_regexp: bool,
    /// The pattern is an extended one: `+ ? | ( ) {` have a meaning.
    #[arg(short = 'E', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub extended_regexp: bool,
    /// The pattern is plain text.
    #[arg(short = 'F', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub fixed_strings: bool,
    /// The pattern is written as in Perl, with `\d`, `(?=...)` and the like.
    #[arg(short = 'P', long, overrides_with_all = ["basic_regexp", "extended_regexp", "fixed_strings", "perl_regexp"])]
    pub perl_regexp: bool,
    #[arg(short = 'n', long)]
    pub line_number: bool,
    /// Only print file names (`--name-only` is the same, as in git).
    #[arg(short = 'l', long, alias = "name-only")]
    pub files_with_matches: bool,
    /// Count matches per file.
    #[arg(short = 'c', long)]
    pub count: bool,
    /// Search the staged versions.
    #[arg(long, conflicts_with = "revision")]
    pub cached: bool,
    /// Print paths from the top of the repository, not from the current directory.
    #[arg(long)]
    pub full_name: bool,
    /// Search only these (default: the current directory).
    #[arg(last = true)]
    pub paths: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum BisectCommand {
    /// Start; optionally give the bad and good commits right away.
    Start { bad: Option<String>, good: Vec<String> },
    /// The current (or given) commit has the problem.
    #[command(alias = "new")]
    Bad { revision: Option<String> },
    /// The current (or given) commits don't have the problem.
    #[command(alias = "old")]
    Good { revisions: Vec<String> },
    /// The current (or given) commit can't be tested.
    Skip { revision: Option<String> },
    /// Run a command at each step: exit 0 = good, 125 = skip, 1–127 = bad.
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Show the marks so far.
    Log,
    /// Show the commits that are left, with the options of `log`.
    #[command(alias = "view")]
    Visualize(Box<LogArgs>),
    /// Stop and go back to where you started.
    Reset,
}

#[derive(Subcommand, Debug)]
pub enum ReleaseCommand {
    /// Release notes from Conventional Commits (default: since the last tag).
    Notes {
        /// `A..B`, or a base revision.
        range: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
    /// Check that HEAD is ready to release as VERSION, then create the annotated tag.
    Prepare {
        version: String,
        /// Only run the checks.
        #[arg(long)]
        dry_run: bool,
        /// Sign the tag.
        #[arg(short = 's', long)]
        sign: bool,
        /// Tag even if a blocking check fails.
        #[arg(long)]
        force: bool,
    },
    /// Verify a released tag: its signature, the commits it ships, and attestations.
    Verify { tag: String },
}

#[derive(Subcommand, Debug)]
pub enum NotesCommand {
    /// List notes (`<note blob> <commit>`).
    List,
    /// Show the note of a commit (default HEAD).
    Show { revision: Option<String> },
    /// Add a note (replacing an existing one with -f).
    Add {
        #[arg(short = 'm', long, required_unless_present = "file")]
        message: Vec<String>,
        /// Read the note from a file (`-` reads standard input); several `-m` / `-F` become
        /// paragraphs in command-line order.
        #[arg(short = 'F', long, value_name = "FILE")]
        file: Vec<std::path::PathBuf>,
        revision: Option<String>,
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Append to a commit's note.
    Append {
        #[arg(short = 'm', long, required_unless_present = "file")]
        message: Vec<String>,
        /// Read the text from a file (`-` reads standard input).
        #[arg(short = 'F', long, value_name = "FILE")]
        file: Vec<std::path::PathBuf>,
        revision: Option<String>,
    },
    /// Remove a commit's note.
    Remove { revision: Option<String> },
}

#[derive(Subcommand, Debug)]
pub enum BundleCommand {
    /// Bundle refs (default: all branches and tags), excluding what `--exclude`/`A..` reaches.
    Create {
        file: std::path::PathBuf,
        /// Refs or ranges: `main`, `--all` style is the default; `v1.0..main` excludes v1.0's history.
        revs: Vec<String>,
    },
    /// Check a bundle and that this repository has its prerequisites.
    Verify { file: std::path::PathBuf },
    /// List the refs in a bundle.
    ListHeads { file: std::path::PathBuf },
    /// Store a bundle's objects here and print its refs (then e.g. `veyra branch create x <id>`).
    Unbundle { file: std::path::PathBuf },
}

#[derive(Args, Debug, Default)]
pub struct RestoreArgs {
    #[arg(required_unless_present = "pathspec_from_file")]
    pub paths: Vec<String>,
    /// Restore the index instead of the working tree.
    #[arg(short = 'S', long)]
    pub staged: bool,
    /// With --staged, also restore the working tree.
    #[arg(short = 'W', long)]
    pub worktree: bool,
    /// Restore from this commit instead of the index (or HEAD for --staged).
    #[arg(short, long)]
    pub source: Option<String>,
    /// Print nothing but errors.
    #[arg(short, long)]
    pub quiet: bool,
    /// Read the paths from a file, one per line (`-` reads standard input).
    #[arg(long, value_name = "FILE", conflicts_with = "paths")]
    pub pathspec_from_file: Option<std::path::PathBuf>,
    /// The paths in that file are separated by NUL characters and never quoted.
    #[arg(long)]
    pub pathspec_file_nul: bool,
}

#[derive(Args, Debug)]
pub struct RmArgs {
    #[arg(required_unless_present = "pathspec_from_file")]
    pub paths: Vec<String>,
    /// Only remove from the index; keep the file.
    #[arg(long)]
    pub cached: bool,
    /// Also remove files with changes.
    #[arg(short, long)]
    pub force: bool,
    /// Also remove the files in the given directories.
    #[arg(short)]
    pub recursive: bool,
    /// Only show what would be removed.
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Don't list the removed files.
    #[arg(short, long)]
    pub quiet: bool,
    /// Succeed even if a path matches no tracked file.
    #[arg(long)]
    pub ignore_unmatch: bool,
    /// Also remove files outside the sparse checkout, and files marked skip-worktree.
    #[arg(long)]
    pub sparse: bool,
    /// Read the paths from a file, one per line (`-` reads standard input).
    #[arg(long, value_name = "FILE", conflicts_with = "paths")]
    pub pathspec_from_file: Option<std::path::PathBuf>,
    /// The paths in that file are separated by NUL characters and never quoted.
    #[arg(long)]
    pub pathspec_file_nul: bool,
}

#[derive(Args, Debug, Default)]
pub struct CommitArgs {
    /// Commit message (multiple -m become separate paragraphs).
    #[arg(short, long)]
    pub message: Vec<String>,
    /// Read the message from a file (`-` reads standard input). Can't be combined with -m, as in git.
    #[arg(short = 'F', long, conflicts_with = "message")]
    pub file: Option<std::path::PathBuf>,
    /// Stage modified and deleted tracked files first.
    #[arg(short, long)]
    pub all: bool,
    /// Commit only the named files, as they are now, whatever else is staged. (Naming files means that, except with -i.)
    #[arg(short, long)]
    pub only: bool,
    /// Commit the named files together with what is staged.
    #[arg(short, long, conflicts_with = "only")]
    pub include: bool,
    /// Replace the last commit.
    #[arg(long)]
    pub amend: bool,
    /// With --amend, keep the previous message.
    #[arg(long)]
    pub no_edit: bool,
    /// Take the prepared message without its comments, as an editor would leave it (for `merge --continue`).
    #[arg(skip)]
    pub without_comments: bool,
    #[arg(long)]
    pub allow_empty: bool,
    /// Add a trailer, e.g. --trailer "Reviewed-by: A <a@b>".
    #[arg(long, value_name = "key: value")]
    pub trailer: Vec<String>,
    /// Declare AI assistance (adds an `Assisted-by:` trailer).
    #[arg(long, value_name = "tool")]
    pub assisted_by: Option<String>,
    /// Link the commit to an intent (adds an `Intent:` trailer).
    #[arg(long, value_name = "intent-id")]
    pub intent: Vec<String>,
    /// Commit even if the secret scan finds high-confidence secrets.
    #[arg(long)]
    pub allow_secrets: bool,
    /// Skip hooks, the secret scan and intent verification.
    #[arg(short = 'n', long)]
    pub no_verify: bool,
    /// Don't print the summary after a successful commit.
    #[arg(short, long)]
    pub quiet: bool,
    /// Sign the commit (gpg, x509 or ssh, per `gpg.format`).
    #[arg(short = 'S', long = "gpg-sign", overrides_with_all = ["gpg_sign", "no_gpg_sign"])]
    pub gpg_sign: bool,
    /// Don't sign, even if `commit.gpgSign` is set.
    #[arg(long, overrides_with_all = ["gpg_sign", "no_gpg_sign"])]
    pub no_gpg_sign: bool,
    /// Let the configured AI propose the message (you approve or edit it).
    #[arg(long, conflicts_with_all = ["message", "file", "amend", "split"])]
    pub smart: bool,
    /// Let the configured AI propose splitting the staged change (by file or by hunk) into several commits.
    #[arg(long, conflicts_with_all = ["message", "file", "amend", "only", "include", "paths", "allow_empty"])]
    pub split: bool,
    /// Show what would be committed, like `git status`, and commit nothing (exit 1 if nothing
    /// would be). With --smart/--split: show what would be sent to the AI, send nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Commit only what changed in these files (tracked, or added). Other staged changes stay staged.
    #[arg(value_name = "FILE")]
    pub paths: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum AiCommand {
    /// Show the provider and privacy settings (default).
    Status,
    /// Turn AI assistance on: the Claude API (default) or a local command.
    Configure {
        /// `anthropic` (Claude API, ANTHROPIC_API_KEY), `command` (local model) or `off`.
        #[arg(long)]
        provider: Option<String>,
        /// Model for the Claude API (default claude-opus-5-5).
        #[arg(long)]
        model: Option<String>,
        /// low · medium · high · xhigh · max.
        #[arg(long)]
        effort: Option<String>,
        /// For `--provider command`: run this; it gets a JSON request on stdin and answers on stdout.
        #[arg(long)]
        command: Option<String>,
        /// Write to the global Git config instead of this repository's.
        #[arg(long)]
        global: bool,
    },
    /// Turn AI assistance off.
    Disable {
        #[arg(long)]
        global: bool,
    },
    /// Propose a commit message (or, with --split, several commits) for the staged changes.
    Commit {
        #[arg(long)]
        split: bool,
        /// Show what would be sent; send nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Explain a change in plain language (default: uncommitted changes).
    Explain {
        /// A commit to explain.
        revision: Option<String>,
        #[arg(long, conflicts_with = "revision")]
        staged: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Review a change for bugs, security issues and missing tests.
    Review {
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long)]
        dry_run: bool,
    },
    /// Summarize commits for a PR description or release notes (default: this branch).
    Summarize {
        /// `A..B`, or a base revision (default: where this branch forked from the default branch).
        range: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Risks of a change, on top of the deterministic `veyra impact` report.
    Risks {
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long)]
        dry_run: bool,
    },
    /// Propose resolutions for conflicted files; each one needs your approval.
    Resolve {
        paths: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args, Debug)]
pub struct LogArgs {
    #[command(flatten)]
    pub choice: Choice,
    #[command(flatten)]
    pub look: Look,
    /// Show where the branch, or HEAD, has been, instead of the history: the newest first.
    #[arg(short = 'g', long, conflicts_with_all = ["graph", "reverse"])]
    pub walk_reflogs: bool,
    /// Draw the history as a graph.
    #[arg(long, conflicts_with_all = ["reverse", "no_walk"])]
    pub graph: bool,
    /// Show a diffstat of each commit's changes (against its parent; none for merges).
    #[arg(long, conflicts_with = "graph")]
    pub stat: bool,
    /// Show only commits with this trailer, e.g. --trailer Intent=int-8a92c1.
    #[arg(long, value_name = "key=value")]
    pub trailer: Option<String>,
    /// Show only commits that change these files or directories.
    #[arg(last = true)]
    pub paths: Vec<String>,
}

#[derive(Args, Debug)]
pub struct RevListArgs {
    #[command(flatten)]
    pub choice: Choice,
    #[command(flatten)]
    pub look: Look,
    /// Read revisions from standard input, too, one in a line, and paths after a line with `--`.
    #[arg(long)]
    pub stdin: bool,
    /// Where the branch, or HEAD, has been, instead of the history.
    #[arg(short = 'g', long, conflicts_with_all = ["graph", "reverse", "objects"])]
    pub walk_reflogs: bool,
    /// Print nothing: only the exit code says if the revisions are valid.
    #[arg(short, long)]
    pub quiet: bool,
    /// Only print how many commits there are. With --left-right, of each side.
    #[arg(long, conflicts_with = "graph")]
    pub count: bool,
    /// Also the folders and files of the commits, each once.
    #[arg(long, conflicts_with = "graph")]
    pub objects: bool,
    /// Without the names of the files.
    #[arg(long, requires = "objects")]
    pub no_object_names: bool,
    /// Also the parents of each commit.
    #[arg(long, conflicts_with = "children")]
    pub parents: bool,
    /// Also the children of each commit.
    #[arg(long)]
    pub children: bool,
    /// Also when it was committed, in seconds since 1970.
    #[arg(long)]
    pub timestamp: bool,
    /// The whole commits, as they are stored, with a NUL after each.
    #[arg(long)]
    pub header: bool,
    /// Without the line `commit <id>` before what --format prints.
    #[arg(long, overrides_with = "commit_header")]
    pub no_commit_header: bool,
    #[arg(long, hide = true, overrides_with = "no_commit_header")]
    pub commit_header: bool,
    /// Draw the history as a graph.
    #[arg(long, conflicts_with_all = ["reverse", "no_walk"])]
    pub graph: bool,
    /// Only commits that change these files or directories.
    #[arg(last = true)]
    pub paths: Vec<String>,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ReflogArgs {
    #[command(subcommand)]
    pub command: Option<ReflogCommand>,
    #[command(flatten)]
    pub show: ReflogShowArgs,
}

#[derive(Subcommand, Debug)]
pub enum ReflogCommand {
    /// Show where a branch, or HEAD, has been, the newest first (the default).
    Show(Box<ReflogShowArgs>),
    /// List all refs that have a reflog.
    List,
    /// Exit with 0 if a ref, such as refs/heads/main, has a reflog.
    Exists { name: String },
    #[command(hide = true)]
    Expire {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    #[command(hide = true)]
    Delete {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
}

#[derive(Args, Debug)]
pub struct ReflogShowArgs {
    #[command(flatten)]
    pub choice: Choice,
    #[command(flatten)]
    pub look: Look,
    /// With a diffstat of each commit.
    #[arg(long)]
    pub stat: bool,
    /// Only entries whose commit changes these files or directories.
    #[arg(last = true)]
    pub paths: Vec<String>,
}

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// Zero, one or two revisions.
    pub revisions: Vec<String>,
    /// Compare HEAD with the index.
    #[arg(long, alias = "cached")]
    pub staged: bool,
    #[arg(long)]
    pub stat: bool,
    #[arg(long, conflicts_with = "name_status")]
    pub name_only: bool,
    #[arg(long)]
    pub name_status: bool,
    #[arg(short = 'U', long = "unified", default_value_t = 3)]
    pub context: usize,
    /// Show which functions, methods and types changed (Tree-sitter), not lines.
    #[arg(long, visible_alias = "functions", conflicts_with_all = ["stat", "name_only", "name_status", "context"])]
    pub semantic: bool,
    #[arg(last = true)]
    pub paths: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ShowArgs {
    /// Commits (`main`), ranges (`main..side`), files (`HEAD:README.md`, `HEAD:./here.txt`, or `:a` as it is staged) and folders
    /// (`HEAD:src`). Then paths: only what changed there. Default: HEAD.
    pub objects: Vec<String>,
    #[command(flatten)]
    pub look: Look,
    /// Only the commits, without their changes.
    #[arg(short = 's', long, conflicts_with = "stat")]
    pub no_patch: bool,
    #[arg(long)]
    pub stat: bool,
    #[arg(last = true)]
    pub paths: Vec<String>,
}

#[derive(Args, Debug)]
pub struct LsTreeArgs {
    /// A commit, or a folder in one, such as `HEAD:src`.
    pub tree: String,
    /// Only these files and folders. With a `/` at the end, it is what is in the folder.
    pub paths: Vec<String>,
    /// Also what is in the folders, instead of the folders.
    #[arg(short = 'r')]
    pub recursive: bool,
    /// Only folders and submodules.
    #[arg(short = 'd')]
    pub only_trees: bool,
    /// Also the folders whose content is listed.
    #[arg(short = 't')]
    pub with_trees: bool,
    /// With the sizes of the files.
    #[arg(short, long, group = "layout")]
    pub long: bool,
    #[arg(long, group = "layout")]
    pub name_only: bool,
    #[arg(long, group = "layout")]
    pub name_status: bool,
    #[arg(long, group = "layout")]
    pub object_only: bool,
    /// Made of `%(objectmode)`, `%(objecttype)`, `%(objectname)`, `%(objectsize)`, `%(objectsize:padded)`, `%(path)`, `%%`
    /// and `%x00`.
    #[arg(long, group = "layout")]
    pub format: Option<String>,
    /// NUL characters instead of line breaks, and names as they are.
    #[arg(short = 'z')]
    pub nul: bool,
    /// Paths from the top, not from the current directory.
    #[arg(long)]
    pub full_name: bool,
    /// As if this was started at the top.
    #[arg(long)]
    pub full_tree: bool,
    /// Short ids, with at least this many digits.
    #[arg(long, value_name = "n", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub abbrev: Option<String>,
    #[arg(long, overrides_with = "abbrev")]
    pub no_abbrev: bool,
}

/// Which change to look at: uncommitted (default), staged, one commit, or a whole branch.
#[derive(Args, Debug, Clone, Default)]
pub struct ScopeArgs {
    /// Only the staged changes (default: all uncommitted changes).
    #[arg(long, alias = "cached")]
    pub staged: bool,
    /// One commit.
    #[arg(long, value_name = "REV", conflicts_with_all = ["staged", "branch"])]
    pub commit: Option<String>,
    /// The whole branch since it forked from BASE (default: the default branch).
    #[arg(long, value_name = "BASE", num_args = 0..=1, default_missing_value = "", conflicts_with = "staged")]
    pub branch: Option<String>,
}

#[derive(Args, Debug)]
pub struct AnalyzeArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Only database migrations (SQL and ORM migrations).
    #[arg(long)]
    pub migration: bool,
    /// Only infrastructure (Terraform, Kubernetes, Dockerfiles, CI workflows).
    #[arg(long)]
    pub infra: bool,
    /// Exit with an error if there is a finding at this severity or above (high, medium, low).
    #[arg(long, value_name = "SEVERITY")]
    pub fail_on: Option<String>,
    /// Trust the `[[plugin]]` with this id in .veyra/analyzers.toml, exactly as it is defined
    /// now, so it runs here (repeatable). A later change to its definition needs trusting again.
    #[arg(long, value_name = "ID")]
    pub trust_plugin: Vec<String>,
    /// Stop trusting a plugin.
    #[arg(long, value_name = "ID")]
    pub revoke_plugin: Vec<String>,
    /// Don't run any plugins.
    #[arg(long)]
    pub no_plugins: bool,
}

#[derive(Args, Debug)]
pub struct ImpactArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Only list the tests to run.
    #[arg(long)]
    pub tests: bool,
    /// How many commits of history to mine for co-changes (0 to skip).
    #[arg(long, default_value_t = 500)]
    pub history: usize,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct BranchArgs {
    #[command(subcommand)]
    pub command: Option<BranchCommand>,
    /// Create a branch with this name (git style), and where it starts; or list when omitted. With `-d`, the branches to delete.
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,
    /// Delete merged branches.
    #[arg(short = 'd', long = "delete", conflicts_with_all = ["rename", "all"])]
    pub delete: bool,
    /// Delete branches even if unmerged.
    #[arg(short = 'D', conflicts_with_all = ["rename", "all"])]
    pub force_delete: bool,
    /// Rename a branch: `branch -m <old> <new>` or `branch -m <new>`.
    #[arg(short = 'm', long = "move", conflicts_with = "all")]
    pub rename: bool,
    /// List remote-tracking branches too.
    #[arg(short = 'a', long, conflicts_with = "names")]
    pub all: bool,
    /// Print the current branch name, or nothing if HEAD is detached. (As in Git, a name given with it means nothing.)
    #[arg(long, conflicts_with_all = ["delete", "force_delete", "rename"])]
    pub show_current: bool,
    /// Show the tip commit of each branch.
    #[arg(short = 'v', long)]
    pub verbose: bool,
    /// Only say what goes wrong.
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Subcommand, Debug)]
pub enum BranchCommand {
    /// List branches.
    List {
        #[arg(short, long)]
        all: bool,
    },
    /// Create a branch.
    Create { name: String, start: Option<String> },
    /// Delete branches.
    Delete {
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        #[arg(short, long)]
        force: bool,
    },
    /// Rename a branch.
    Rename { old: String, new: String },
    /// Show how branches relate (by commit ancestry, not by name).
    Graph,
    /// Explain a branch: its base, how far it diverged, what it touches, and likely conflicts.
    Explain { name: Option<String> },
    /// Delete local branches that are fully merged into the default branch (undoable).
    Cleanup {
        /// Only list what would be deleted.
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Compare two branches: commits ahead/behind and files that differ.
    Compare {
        /// The branch to compare.
        branch: String,
        /// The branch to compare against (default: the current branch).
        base: Option<String>,
    },
    /// Branches with no commits for a while, and whether they are merged.
    Stale {
        #[arg(long, default_value_t = 90)]
        days: i64,
    },
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct TagArgs {
    #[command(subcommand)]
    pub command: Option<TagCommand>,
    /// The new tag, and what it is for (default: HEAD); or list when omitted. With `-d`, the tags to delete.
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,
    #[arg(short = 'a', long, requires = "names")]
    pub annotate: bool,
    /// The message (makes an annotated tag); several `-m` become paragraphs.
    #[arg(short, long, requires = "names")]
    pub message: Vec<String>,
    /// Read the message from a file (`-` reads standard input); makes an annotated tag.
    #[arg(
        short = 'F',
        long,
        value_name = "FILE",
        conflicts_with = "message",
        overrides_with = "file",
        requires = "names"
    )]
    pub file: Option<std::path::PathBuf>,
    #[arg(short = 'd', long, conflicts_with_all = ["annotate", "message", "file", "force", "sign"])]
    pub delete: bool,
    #[arg(short, long, requires = "names")]
    pub force: bool,
    /// Make a signed, annotated tag.
    #[arg(short = 's', long, requires = "names")]
    pub sign: bool,
}

#[derive(Subcommand, Debug)]
pub enum TagCommand {
    List,
    Create {
        name: String,
        target: Option<String>,
        /// The message (makes an annotated tag); several `-m` become paragraphs.
        #[arg(short, long)]
        message: Vec<String>,
    },
    Delete {
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
    },
}

#[derive(Args, Debug)]
pub struct RemoteArgs {
    #[command(subcommand)]
    pub command: Option<RemoteCommand>,
    #[arg(short, long)]
    pub verbose: bool,
}

#[derive(Subcommand, Debug)]
pub enum RemoteCommand {
    Add {
        name: String,
        url: String,
    },
    #[command(alias = "rm")]
    Remove {
        name: String,
    },
    List {
        #[arg(short, long)]
        verbose: bool,
    },
    /// The refs a remote has (`git ls-remote`).
    Refs {
        /// A remote name or URL (default: origin).
        remote: Option<String>,
        /// Only refs under refs/heads (`-b`, `--branches`, as in git).
        #[arg(short = 'b', long, alias = "branches")]
        heads: bool,
        /// Only refs under refs/tags.
        #[arg(short = 't', long)]
        tags: bool,
    },
}

#[derive(Args, Debug)]
pub struct OpArgs {
    #[command(subcommand)]
    pub command: OpCommand,
}

#[derive(Subcommand, Debug)]
pub enum OpCommand {
    /// List operations, newest first.
    Log {
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        all: bool,
    },
    /// Show one operation in detail.
    Show { id: String },
    /// Make the whole repository match the state after an operation (or before, with --before).
    Restore {
        id: String,
        #[arg(long)]
        before: bool,
    },
    /// Delete operation records older than a duration (e.g. 14d).
    Prune {
        #[arg(long, default_value = "30d")]
        older_than: String,
    },
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct CheckpointArgs {
    #[command(subcommand)]
    pub command: Option<CheckpointCommand>,
    /// Describe the checkpoint.
    #[arg(short, long)]
    pub message: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum CheckpointCommand {
    /// List checkpoints (every operation snapshots the worktree first).
    List {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Show what a checkpoint contains compared to the working tree.
    Diff {
        id: String,
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Restore worktree files from a checkpoint (all, or the given paths).
    Restore {
        id: String,
        paths: Vec<String>,
        /// Use the snapshot taken *before* that operation ran (default for non-checkpoint operations).
        #[arg(long)]
        before: bool,
    },
    /// Take checkpoints on every veyra command, including read-only ones.
    Enable,
    /// Only checkpoint on mutating commands (the default).
    Disable,
    /// Keep taking checkpoints at an interval while you work (Ctrl-C to stop).
    Watch {
        #[arg(long, default_value = "10m")]
        interval: String,
    },
    /// Delete old checkpoints (and operation records).
    Prune {
        #[arg(long, default_value = "14d")]
        older_than: String,
    },
}

#[derive(Args, Debug)]
pub struct SecurityArgs {
    #[command(subcommand)]
    pub command: SecurityCommand,
}

#[derive(Subcommand, Debug)]
pub enum SecurityCommand {
    /// Scan the worktree (default), the index, or a revision for secrets.
    #[command(alias = "secrets")]
    Scan {
        #[arg(long, group = "source")]
        staged: bool,
        #[arg(long, group = "source")]
        rev: Option<String>,
    },
    /// Allowlist a reviewed false positive by fingerprint (written to .veyra/secrets.toml).
    Allow { fingerprint: String },
}

#[derive(Args, Debug)]
pub struct IntentArgs {
    #[command(subcommand)]
    pub command: IntentCommand,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)] // parsed once per process
pub enum IntentCommand {
    /// Record a new intent in .veyra/intents/.
    Create {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "feature")]
        kind: String,
        #[arg(long)]
        objective: Option<String>,
        #[arg(long)]
        problem: Option<String>,
        #[arg(long)]
        solution: Option<String>,
        #[arg(long)]
        constraint: Vec<String>,
        #[arg(long)]
        related: Vec<String>,
        #[arg(long)]
        verification: Vec<String>,
        /// Guard paths (glob), used with --guard-contains.
        #[arg(long)]
        guard_path: Vec<String>,
        /// Text that must remain in at least one file matching --guard-path.
        #[arg(long)]
        guard_contains: Option<String>,
        #[arg(long, requires = "guard_contains")]
        guard_message: Option<String>,
    },
    List {
        #[arg(long)]
        all: bool,
    },
    Show {
        id: String,
    },
    /// Check active intents' guards against the worktree, the index, or a revision.
    Verify {
        #[arg(long, group = "source")]
        staged: bool,
        #[arg(long, group = "source")]
        rev: Option<String>,
    },
    /// Mark an intent closed (or superseded).
    Close {
        id: String,
        #[arg(long)]
        superseded_by: Option<String>,
    },
    /// Commits linked to an intent via `Intent:` trailers.
    Log {
        id: String,
    },
    /// Let the configured AI propose an intent with guards for these files (you approve it).
    /// Proposed guards that the current code doesn't satisfy are dropped.
    Suggest {
        #[arg(required = true)]
        paths: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args, Debug)]
pub struct ConfigArgs {
    pub key: Option<String>,
    #[arg(conflicts_with = "unset")]
    pub value: Option<String>,
    #[arg(long)]
    pub global: bool,
    #[arg(long)]
    pub unset: bool,
    #[arg(short, long, conflicts_with_all = ["key", "unset"])]
    pub list: bool,
}

/// What `--force-with-lease` without a value stands for. Nothing on a command line can be this.
pub const EVERY_REF: &str = "\0";

#[derive(Args, Debug, Default)]
pub struct PushArgs {
    /// Remote name (default: the branch's push remote, then `origin`).
    pub remote: Option<String>,
    /// Refspecs: `main`, `main:release`, `+main`, `:old` (delete). Default: the current branch, to the same name, unless
    /// `remote.<name>.push` or `push.default` says otherwise. If its upstream has another name, say which one is meant.
    pub refspecs: Vec<String>,
    /// Allow non-fast-forward updates (prefer --force-with-lease), and move tags.
    #[arg(short, long)]
    pub force: bool,
    /// Overwrite or delete only if the remote still has what we last fetched. With a value, this is only for that ref, and
    /// `<ref>:<commit>` says what it has to be there (`<ref>:` that it isn't there yet). Can be given several times.
    #[arg(
        long,
        value_name = "REF[:COMMIT]",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = EVERY_REF,
        overrides_with = "no_force_with_lease"
    )]
    pub force_with_lease: Vec<String>,
    /// Forget every `--force-with-lease` that comes before this.
    #[arg(long, overrides_with = "force_with_lease")]
    pub no_force_with_lease: bool,
    /// Remember the remote branch as upstream (`branch.<name>.remote/merge`), for every branch that is pushed.
    #[arg(short = 'u', long)]
    pub set_upstream: bool,
    /// Also push all tags.
    #[arg(long)]
    pub tags: bool,
    /// Delete the named branches and tags on the remote. If one of them isn't there, nothing is deleted.
    #[arg(short, long, conflicts_with = "tags")]
    pub delete: bool,
    /// Show what would be pushed without sending anything.
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Skip the pre-push hook.
    #[arg(long)]
    pub no_verify: bool,
    /// Only say what goes wrong.
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Args, Debug)]
pub struct SequenceArgs {
    /// Commits to apply, in order.
    #[arg(conflicts_with = "seq")]
    pub commits: Vec<String>,
    /// Apply to index and worktree without committing.
    #[arg(short = 'n', long, conflicts_with = "seq")]
    pub no_commit: bool,
    /// Append "(cherry picked from commit …)" to the message.
    #[arg(short = 'x', conflicts_with = "seq")]
    pub record_origin: bool,
    /// Parent number of the mainline when replaying a merge commit.
    #[arg(short = 'm', long, conflicts_with = "seq")]
    pub mainline: Option<usize>,
    /// Take the message as it is. (Veyra always does.)
    #[arg(long)]
    pub no_edit: bool,
    /// Commit the resolved conflict and go on.
    #[arg(long = "continue", group = "seq")]
    pub continue_: bool,
    /// Give up and return to the state before.
    #[arg(long, group = "seq")]
    pub abort: bool,
    /// Leave the stopped commit out and go on with the rest.
    #[arg(long, group = "seq")]
    pub skip: bool,
    /// Forget what stopped, and the rest, but leave files, index and commits as they are.
    #[arg(long, group = "seq")]
    pub quit: bool,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct StashArgs {
    #[command(subcommand)]
    pub command: Option<StashCommand>,
    /// Message for the new entry (bare `veyra stash` = push).
    #[arg(short, long)]
    pub message: Option<String>,
    #[arg(short = 'u', long)]
    pub include_untracked: bool,
    #[arg(short = 'k', long)]
    pub keep_index: bool,
    /// Only say what goes wrong.
    #[arg(short, long)]
    pub quiet: bool,
    /// Only put away what changed in these files. (They need the `--` here; `veyra stash push <file>` works without.)
    #[arg(last = true, value_name = "FILE")]
    pub paths: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum StashCommand {
    /// Save local changes and reset them away.
    Push {
        #[arg(short, long)]
        message: Option<String>,
        /// Also stash untracked files.
        #[arg(short = 'u', long)]
        include_untracked: bool,
        /// Keep staged changes in the index.
        #[arg(short = 'k', long)]
        keep_index: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
        /// Only put away what changed in these files.
        #[arg(value_name = "FILE")]
        paths: Vec<String>,
    },
    /// List entries, newest first.
    List,
    /// Show the changes in an entry.
    Show {
        entry: Option<String>,
        #[arg(short, long)]
        patch: bool,
    },
    /// Apply an entry and keep it.
    Apply {
        entry: Option<String>,
        #[arg(long)]
        index: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Apply an entry and drop it if it applied cleanly.
    Pop {
        entry: Option<String>,
        #[arg(long)]
        index: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Delete an entry.
    Drop {
        entry: Option<String>,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Delete all entries.
    Clear,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct VerifyArgs {
    #[command(subcommand)]
    pub command: Option<VerifyCommand>,
    /// Report the signature status of every commit in the history.
    #[arg(long, conflicts_with = "provenance")]
    pub history: bool,
    /// Show and check the attestations recorded for a commit.
    #[arg(long)]
    pub provenance: bool,
    /// Where the history starts (default: HEAD).
    #[arg(long, value_name = "rev")]
    pub rev: Option<String>,
    #[arg(short = 'n', long, default_value_t = 50, conflicts_with = "provenance")]
    pub max_count: usize,
}

#[derive(Subcommand, Debug)]
pub enum VerifyCommand {
    /// Verify one commit's signature (`git verify-commit`).
    Commit { revision: Option<String> },
    /// Verify an annotated tag's signature (`git verify-tag`).
    Tag { name: String },
}

#[derive(Subcommand, Debug)]
pub enum StorageCommand {
    /// Object counts and sizes (`git count-objects -v`).
    Stats,
}

#[derive(Subcommand, Debug)]
pub enum MaintenanceCommand {
    /// Pack loose objects, then prune unreachable ones older than the grace period.
    Run {
        /// Grace period for unreachable loose objects.
        #[arg(long, default_value = "2w")]
        prune_expire: String,
    },
    /// Move loose objects into a new pack.
    PackLoose,
    /// Delete unreachable loose objects older than the grace period.
    Prune {
        #[arg(long, default_value = "2w")]
        expire: String,
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum WorktreeCommand {
    /// Create a worktree at <path> (branch defaults to the directory name, created from HEAD if new).
    Add {
        path: std::path::PathBuf,
        /// An existing branch or commit to check out.
        commitish: Option<String>,
        /// Create this new branch.
        #[arg(short = 'b')]
        new_branch: Option<String>,
        /// Detach HEAD at the commit.
        #[arg(short, long, conflicts_with = "new_branch")]
        detach: bool,
        /// Only say what goes wrong.
        #[arg(short, long)]
        quiet: bool,
    },
    /// List worktrees.
    List,
    /// Remove a worktree.
    Remove {
        path: std::path::PathBuf,
        #[arg(short, long)]
        force: bool,
    },
    /// Forget worktrees whose directories were deleted.
    Prune,
}

#[derive(Subcommand, Debug)]
pub enum SubmoduleCommand {
    /// Show each submodule's recorded and checked-out commit.
    Status,
    /// Copy submodule URLs from .gitmodules into .git/config.
    Init { paths: Vec<String> },
    /// Clone missing submodules and check out the recorded commits.
    Update {
        #[arg(long)]
        init: bool,
        #[arg(long)]
        recursive: bool,
        paths: Vec<String>,
    },
    /// Add a repository as a submodule.
    Add { url: String, path: Option<String> },
    /// Run a shell command in each checked-out submodule.
    Foreach { command: String },
}

#[derive(Subcommand, Debug)]
pub enum MergeCommand {
    /// Recorded conflict resolutions (rerere): replayed automatically when a conflict comes back.
    Resolutions {
        #[command(subcommand)]
        command: Option<RerereCommand>,
    },
}

#[derive(Subcommand, Debug)]
pub enum RerereCommand {
    /// Show whether it's enabled and the conflicts of the operation in progress (default).
    Status,
    /// List every recorded conflict.
    List,
    /// Forget the recorded resolution for a conflicted path (or conflict id).
    Forget { path: String },
    /// Delete all recorded conflicts and resolutions.
    Clear,
    /// Turn on recording and replay (`rerere.enabled=true`, shared with Git).
    Enable {
        /// Also stage replayed resolutions (`rerere.autoUpdate=true`).
        #[arg(long)]
        auto_stage: bool,
    },
    /// Turn it off (`rerere.enabled=false`).
    Disable,
}

#[derive(Subcommand, Debug)]
pub enum SparseCommand {
    /// Check out only these directories (plus root files).
    Set {
        dirs: Vec<String>,
        /// Use a named scope from .veyra/scopes.toml.
        #[arg(long, conflicts_with_all = ["dirs", "no_cone"])]
        scope: Option<String>,
        /// Treat the arguments as gitignore-style patterns (Git's non-cone mode), e.g.
        /// `'/*' '!/*/' '*.md'`.
        #[arg(long)]
        no_cone: bool,
    },
    /// Add directories (or, in non-cone mode, patterns) to the sparse checkout.
    Add { dirs: Vec<String> },
    /// Show the selected directories (or patterns).
    List,
    /// Check out everything again.
    Disable,
}

#[derive(Subcommand, Debug)]
pub enum AttestCommand {
    /// Run a command (e.g. your tests) and attest its result for a commit.
    Run {
        #[arg(long)]
        rev: Option<String>,
        /// Sign the attestation with your commit-signing key.
        #[arg(long)]
        sign: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Attest a code review decision for a commit.
    Review {
        #[arg(long)]
        rev: Option<String>,
        #[arg(long)]
        reviewer: Option<String>,
        /// Record a rejection instead of an approval.
        #[arg(long)]
        reject: bool,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(long)]
        sign: bool,
    },
    /// List a commit's attestations.
    List { rev: Option<String> },
}
