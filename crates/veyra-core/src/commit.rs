//! Creating and reading commits.

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::{BStr, ByteSlice};

use crate::{HeadState, Repo, flat};

/// Everything needed to create a commit from the current index.
#[derive(Debug, Clone, Default)]
pub struct CommitRequest {
    pub message: String,
    /// Replace the current HEAD commit instead of adding a new one.
    pub amend: bool,
    /// Allow a commit whose tree equals its parent's.
    pub allow_empty: bool,
    /// Trailers appended to the message, e.g. `("Assisted-by", "Claude")`.
    pub trailers: Vec<(String, String)>,
    /// Use this author instead of the configured identity (cherry-pick and rebase keep the original author).
    pub author: Option<gix::actor::Signature>,
    /// Whether to sign the commit (`-S`, `--no-gpg-sign`, or `commit.gpgSign`).
    pub sign: crate::sign::SignMode,
}

/// A decoded commit, for display.
#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub id: ObjectId,
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author_name: String,
    pub author_email: String,
    pub author_time: i64,
    pub author_offset: i32,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_time: i64,
    pub message: String,
}

impl CommitInfo {
    /// The first line of the message.
    pub fn summary(&self) -> &str {
        self.message.lines().next().unwrap_or("").trim()
    }
}

/// Normalise a message like `git commit --cleanup=whitespace`, or like `--cleanup=strip` when
/// `comment` is given: lines starting with it are comments and are dropped. `comment` comes from
/// [`CommentString`] (`core.commentChar` / `core.commentString`), never a hard-coded `#`.
pub fn clean_message(message: &str, comment: Option<&str>) -> String {
    // A UTF-8 byte-order mark (Windows PowerShell 5.1's `Set-Content -Encoding utf8` writes one)
    // would otherwise become the first character of the subject.
    let message = message.strip_prefix('\u{feff}').unwrap_or(message);
    let mut lines: Vec<&str> =
        message.lines().filter(|l| !comment.is_some_and(|c| l.starts_with(c))).map(str::trim_end).collect();
    // Collapse runs of blank lines and trim leading/trailing blank lines.
    let mut out: Vec<&str> = Vec::new();
    for line in lines.drain(..) {
        if line.is_empty() && out.last().is_none_or(|l: &&str| l.is_empty()) {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        return String::new();
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// `message` without the list of conflicts that ends it if Git or Veyra stopped at one. Other lines that begin with `comment`
/// stay: they are what the author wrote.
pub(crate) fn without_conflict_list<'a>(message: &'a str, comment: &str) -> &'a str {
    let Some((before, list)) = message.rsplit_once(&format!("\n{comment} Conflicts:\n")) else { return message };
    let is_path =
        |line: &str| line.trim().is_empty() || line.strip_prefix(comment).is_some_and(|l| l.starts_with('\t'));
    if list.lines().all(is_path) { before } else { message }
}

/// What marks a comment line in a message, from `core.commentChar` / `core.commentString`
/// (Git reads both keys the same way; the last one set wins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentString {
    /// Lines starting with this text are comments: `#` unless configured otherwise.
    Fixed(String),
    /// `auto`: a commit message being prepared gets a character none of its lines begins with
    /// (see [`auto_comment_char`]); everywhere else (tag messages, the conflict list in
    /// `MERGE_MSG`, rebase todo lists) it is `#`.
    Auto,
}

impl Default for CommentString {
    fn default() -> Self {
        CommentString::Fixed("#".to_owned())
    }
}

impl CommentString {
    /// Read a `core.commentChar` / `core.commentString` value (`key` names it in errors). Like
    /// Git, `auto` is accepted in any case, and an empty value or one with a newline is an error.
    pub fn from_config(key: &str, value: &str) -> Result<CommentString> {
        if value.eq_ignore_ascii_case("auto") {
            Ok(CommentString::Auto)
        } else if value.is_empty() {
            bail!("{key} must have at least one character")
        } else if value.contains('\n') {
            bail!("{key} cannot contain a newline")
        } else {
            Ok(CommentString::Fixed(value.to_owned()))
        }
    }

    /// The comment prefix for text that is not a commit message being prepared: tag messages,
    /// the conflict list Veyra writes to `MERGE_MSG`, rebase todo lists. `auto` means `#` here.
    pub fn fixed(&self) -> &str {
        match self {
            CommentString::Fixed(s) => s,
            CommentString::Auto => "#",
        }
    }

    /// The comment prefix for preparing the commit message `text` (an editor template, or a
    /// message about to be committed with comments stripped). With `auto`, a character no line
    /// of `text` begins with; an error if every candidate is taken.
    pub fn for_message(&self, text: &str) -> Result<String> {
        match self {
            CommentString::Fixed(s) => Ok(s.clone()),
            CommentString::Auto => auto_comment_char(text).map(String::from).context(
                "unable to select a comment character that is not used in the current commit message\n  \
                 hint: set core.commentChar to a character, or remove the `auto` setting",
            ),
        }
    }
}

/// Candidates for `core.commentChar=auto`, in order of preference.
const AUTO_COMMENT_CHARS: [char; 10] = ['#', ';', '@', '!', '$', '%', '^', '&', '|', ':'];

/// The comment character `core.commentChar=auto` gives the commit message `text`: the first
/// candidate (`#`, `;`, `@`, `!`, `$`, `%`, `^`, `&`, `|`, `:`) that no line begins with (a
/// carriage return also starts a line here), or `None` if every one is taken. As in Git, a
/// trailing block of `#` lines and blank lines after the first line (such as the conflict list
/// in `MERGE_MSG`) is left out, so it doesn't push the choice away from `#`.
pub fn auto_comment_char(text: &str) -> Option<char> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut end = lines.len();
    while end > 1 {
        let line = lines[end - 1];
        if line.starts_with('#') || line.bytes().all(|b| b.is_ascii_whitespace()) {
            end -= 1;
        } else {
            break;
        }
    }
    let starts: Vec<char> =
        lines[..end].iter().flat_map(|line| line.split('\r')).filter_map(|part| part.chars().next()).collect();
    AUTO_COMMENT_CHARS.into_iter().find(|c| !starts.contains(c))
}

/// Append `trailers` to `message`, joining an existing trailer block if there is one.
pub fn add_trailers(message: &str, trailers: &[(String, String)]) -> String {
    if trailers.is_empty() {
        return message.to_owned();
    }
    let body = message.trim_end_matches('\n');
    let last_paragraph = body.rsplit("\n\n").next().unwrap_or("");
    let has_trailer_block =
        body.contains("\n\n") && !last_paragraph.is_empty() && last_paragraph.lines().all(is_trailer_line);
    let mut out = String::from(body);
    out.push_str(if has_trailer_block { "\n" } else { "\n\n" });
    for (i, (key, value)) in trailers.iter().enumerate() {
        let line = format!("{key}: {value}");
        if body.lines().any(|l| l == line) {
            continue; // don't duplicate
        }
        if i > 0 && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&line);
        out.push('\n');
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn is_trailer_line(line: &str) -> bool {
    match line.split_once(": ") {
        Some((key, _)) => !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
        None => false,
    }
}

/// Parse `Key: value` trailers from the last paragraph of a message.
pub fn parse_trailers(message: &str) -> Vec<(String, String)> {
    let body = message.trim_end();
    if !body.contains("\n\n") {
        return Vec::new();
    }
    let last = body.rsplit("\n\n").next().unwrap_or("");
    if !last.lines().all(is_trailer_line) {
        return Vec::new();
    }
    last.lines().filter_map(|l| l.split_once(": ").map(|(k, v)| (k.to_owned(), v.trim().to_owned()))).collect()
}

impl Repo {
    /// Create a commit from the index and advance HEAD (or the branch it points to).
    pub fn commit(&self, request: &CommitRequest) -> Result<ObjectId> {
        self.require_identity()?;
        let index = self.load_index()?;
        if index.entries().iter().any(|e| e.stage_raw() != 0) {
            bail!(
                "cannot commit: there are unresolved conflicts\n  hint: fix them, `veyra add` the files, then commit"
            );
        }
        let flat = flat::flat_from_index_state(&index);
        let tree = self.write_flat(&flat)?;

        let head = self.head_state()?;
        let head_commit = head.commit();
        let (parents, author) = if request.amend {
            let old = head_commit.ok_or_else(|| anyhow!("nothing to amend: the current branch has no commits yet"))?;
            let old = self.git.find_commit(old)?;
            let parents: Vec<ObjectId> = old.parent_ids().map(|id| id.detach()).collect();
            let author: gix::actor::Signature = old.author()?.to_owned()?;
            (parents, Some(author))
        } else {
            (head_commit.into_iter().collect(), None)
        };

        if !request.allow_empty && !request.amend {
            let parent_tree = match parents.first() {
                Some(p) => self.commit_tree_id(*p)?,
                None => self.empty_tree_id(),
            };
            if parent_tree == tree {
                bail!("nothing to commit (use `veyra add` to stage changes, or --allow-empty)");
            }
        }

        let message = add_trailers(&request.message, &request.trailers);
        if message.trim().is_empty() {
            bail!("aborting commit due to empty commit message");
        }

        let committer: gix::actor::Signature =
            self.git.committer().ok_or_else(|| anyhow!("committer identity is not configured"))??.to_owned()?;
        let author = match request.author.clone().or(author) {
            Some(a) => a,
            None => self.git.author().ok_or_else(|| anyhow!("author identity is not configured"))??.to_owned()?,
        };

        let commit = gix::objs::Commit {
            message: message.as_str().into(),
            tree,
            author,
            committer,
            encoding: None,
            parents: parents.iter().copied().collect(),
            extra_headers: Default::default(),
        };
        let id = self.write_commit_object(commit, self.should_sign(request.sign))?;

        let summary = message.lines().next().unwrap_or_default();
        let reflog = match (request.amend, head_commit) {
            (true, _) => format!("commit (amend): {summary}"),
            (false, None) => format!("commit (initial): {summary}"),
            (false, Some(_)) => format!("commit: {summary}"),
        };
        self.update_head_target(id, head_commit, &reflog)?;
        // Like in Git, that uses up the message prepared by what stopped, such as a rebase, and its conflicts are over.
        self.rerere_record()?;
        for file in ["MERGE_MSG", "SQUASH_MSG", "AUTO_MERGE"] {
            match std::fs::remove_file(self.git_dir().join(file)) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    return Err(err).with_context(|| format!("could not remove {file}"));
                }
                _ => {}
            }
        }
        Ok(id)
    }

    /// Decode a commit for display.
    pub fn commit_info(&self, id: ObjectId) -> Result<CommitInfo> {
        let commit = self.git.find_commit(id).with_context(|| format!("{id} is not a commit"))?;
        let decoded = commit.decode()?;
        let author = decoded.author()?;
        let committer = decoded.committer()?;
        let author_time = author.time()?;
        let committer_time = committer.time()?;
        let text = |bytes: &BStr| {
            let encoding = decoded.encoding.map(|name| name.as_bytes()).unwrap_or_default();
            crate::text::decoded(bytes, encoding).unwrap_or_else(|| bytes.to_str_lossy().into_owned())
        };
        Ok(CommitInfo {
            id,
            tree: decoded.tree(),
            parents: decoded.parents().collect(),
            author_name: text(author.name),
            author_email: text(author.email),
            author_time: author_time.seconds,
            author_offset: author_time.offset,
            committer_name: text(committer.name),
            committer_email: text(committer.email),
            committer_time: committer_time.seconds,
            message: text(decoded.message),
        })
    }

    /// The current branch name for messages, e.g. `main` or `HEAD (detached)`.
    pub fn head_label(&self) -> Result<String> {
        Ok(match self.head_state()? {
            HeadState::Branch { name, .. } => crate::refs::shorten(&name.to_str_lossy()).to_owned(),
            HeadState::Detached(id) => format!("HEAD (detached at {})", crate::short(&id)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_collapses_blank_lines_and_strips_comments() {
        assert_eq!(clean_message("\n\nsubject  \n\n\n\nbody\n\n", None), "subject\n\nbody\n");
        assert_eq!(clean_message("subject\n# comment\n", Some("#")), "subject\n");
        assert_eq!(clean_message("# only comments\n", Some("#")), "");
        // A blank message (e.g. an empty `-F -`) cleans to nothing, so the commit is refused.
        assert_eq!(clean_message("\n  \n\t\n", None), "");
        // Without comment stripping (`-F` with no editor) '#' lines are kept, as in git.
        assert_eq!(clean_message("subject\n# kept", None), "subject\n# kept\n");
    }

    #[test]
    fn cleanup_strips_lines_starting_with_the_configured_comment_string() {
        let message = "subject\n# hash\n; semi\n;; double\n// slashes\n  ; indented\nbody\n";
        assert_eq!(clean_message(message, Some(";")), "subject\n# hash\n// slashes\n  ; indented\nbody\n");
        assert_eq!(clean_message(message, Some("; ")), "subject\n# hash\n;; double\n// slashes\n  ; indented\nbody\n");
        assert_eq!(clean_message(message, Some("//")), "subject\n# hash\n; semi\n;; double\n  ; indented\nbody\n");
        assert_eq!(clean_message(message, Some("#")), "subject\n; semi\n;; double\n// slashes\n  ; indented\nbody\n");
    }

    #[test]
    fn comment_string_config_values_parse_like_git() {
        let fixed = |s: &str| CommentString::Fixed(s.to_owned());
        assert_eq!(CommentString::default(), fixed("#"));
        assert_eq!(CommentString::from_config("core.commentChar", ";").unwrap(), fixed(";"));
        assert_eq!(CommentString::from_config("core.commentString", "//").unwrap(), fixed("//"));
        assert_eq!(CommentString::from_config("core.commentChar", "auto").unwrap(), CommentString::Auto);
        assert_eq!(CommentString::from_config("core.commentString", "AUTO").unwrap(), CommentString::Auto);
        assert!(CommentString::from_config("core.commentChar", "").is_err());
        assert!(CommentString::from_config("core.commentChar", "a\nb").is_err());
        // `auto` means `#` outside a commit message, and a chosen character inside one.
        assert_eq!(CommentString::Auto.fixed(), "#");
        assert_eq!(fixed(";").fixed(), ";");
        assert_eq!(CommentString::Auto.for_message("a\n# b\nc\n").unwrap(), ";");
        assert_eq!(fixed("//").for_message("a\n// b\n").unwrap(), "//");
        assert!(CommentString::Auto.for_message("#\n;\n@\n!\n$\n%\n^\n&\n|\n:").is_err());
    }

    #[test]
    fn auto_comment_char_skips_characters_that_start_a_line() {
        assert_eq!(auto_comment_char(""), Some('#'));
        assert_eq!(auto_comment_char("subject\n"), Some('#'));
        assert_eq!(auto_comment_char("a # mid-line\nb\n"), Some('#'));
        assert_eq!(auto_comment_char("  # indented\nb\n"), Some('#'));
        assert_eq!(auto_comment_char("# first\n"), Some(';'));
        assert_eq!(auto_comment_char("#\n"), Some(';'));
        assert_eq!(auto_comment_char("# x\n# y\n"), Some(';'));
        assert_eq!(auto_comment_char("a\n# x\n; y\n"), Some('@'));
        assert_eq!(auto_comment_char("first\n# h\n; s\n@ a\n"), Some('!'));
        assert_eq!(auto_comment_char("a\r# x\nb"), Some(';'), "a carriage return starts a line");
        let all = ['#', ';', '@', '!', '$', '%', '^', '&', '|', ':'];
        for n in 0..all.len() {
            let text: String = all[..n].iter().map(|c| format!("{c} x\nend\n")).collect();
            assert_eq!(auto_comment_char(&text), all.get(n).copied(), "{text:?}");
        }
    }

    #[test]
    fn auto_comment_char_ignores_a_trailing_block_of_hash_and_blank_lines() {
        // The conflict list git and Veyra append to MERGE_MSG doesn't count.
        assert_eq!(auto_comment_char("Merge branch 'side'\n\n# Conflicts:\n#\tc.txt\n"), Some('#'));
        assert_eq!(auto_comment_char("a\n# x\n# y\n"), Some('#'));
        assert_eq!(auto_comment_char("a\n; x\n# y\n"), Some('#'));
        assert_eq!(auto_comment_char("a # mid\n; b\n\n# last\n"), Some('#'));
        assert_eq!(auto_comment_char("a\n# x\n   \n\t\n# y\n\n"), Some('#'));
        // ...but only a block at the end: a `#` line followed by text still counts.
        assert_eq!(auto_comment_char("a\n# x\nb\n# y\n"), Some(';'));
        assert_eq!(auto_comment_char("a\n# x\n  # y\n"), Some(';'));
        assert_eq!(auto_comment_char("cp\n# h\n; s\n\n# Conflicts:\n#\tc\n"), Some('@'));
    }

    #[test]
    fn only_the_list_of_conflicts_is_left_out() {
        for (message, expected) in [
            ("a\n\n# Conflicts:\n#\tc.txt\n#\td e\n", "a\n"),
            ("a\n# b\n\n# Conflicts:\n#\tc.txt\n", "a\n# b\n"),
            ("a\n\n# Conflicts:\n# none, really\n", "a\n\n# Conflicts:\n# none, really\n"),
            ("a\n\n# Conflicts:\n#\tc.txt\nb\n", "a\n\n# Conflicts:\n#\tc.txt\nb\n"),
            ("a\n# b\n", "a\n# b\n"),
        ] {
            assert_eq!(without_conflict_list(message, "#"), expected, "{message:?}");
        }
        assert_eq!(without_conflict_list("a\n\n// Conflicts:\n//\tc\n", "//"), "a\n");
    }

    #[test]
    fn trailers_start_a_new_block_or_join_an_existing_one() {
        let t = vec![("Assisted-by".to_owned(), "Claude".to_owned())];
        assert_eq!(add_trailers("feat: x\n", &t), "feat: x\n\nAssisted-by: Claude\n");
        assert_eq!(
            add_trailers("feat: x\n\nSigned-off-by: A <a@b>\n", &t),
            "feat: x\n\nSigned-off-by: A <a@b>\nAssisted-by: Claude\n"
        );
        // A prose paragraph is not a trailer block.
        assert_eq!(
            add_trailers("feat: x\n\nSome body text.\n", &t),
            "feat: x\n\nSome body text.\n\nAssisted-by: Claude\n"
        );
    }

    #[test]
    fn trailers_round_trip() {
        let msg = "feat: x\n\nbody\n\nIntent: int-1\nAssisted-by: Claude\n";
        assert_eq!(
            parse_trailers(msg),
            vec![("Intent".into(), "int-1".into()), ("Assisted-by".into(), "Claude".into())]
        );
        assert!(parse_trailers("subject only\n").is_empty());
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn added_trailers_parse_back(subject in "[A-Za-z][A-Za-z ]{0,30}", key in "[A-Z][a-z]{1,8}(-[A-Z][a-z]{1,8})?", value in "[a-z0-9]{1,20}") {
            let message = super::add_trailers(&format!("{subject}\n"), &[(key.clone(), value.clone())]);
            prop_assert!(super::parse_trailers(&message).contains(&(key, value)));
        }
    }
}
