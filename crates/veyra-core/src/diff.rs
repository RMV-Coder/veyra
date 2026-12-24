//! Text diffs in Git's unified format.

use anyhow::Result;
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};
use gix::objs::tree::EntryKind;

use crate::Repo;
use crate::flat::{FlatEntry, PathChange};

/// Where the new side of a diff comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewSide {
    /// Use the blob in the change's `new` entry.
    Objects,
    /// Read the file from the worktree (through the clean filter).
    Worktree,
}

/// One file's diff.
#[derive(Debug, Clone, Default)]
pub struct FileDiff {
    pub path: BString,
    pub old: Option<FlatEntry>,
    pub new: Option<FlatEntry>,
    pub binary: bool,
    /// Unified hunks (`@@ … @@` headers plus ` `, `+`, `-` lines). Empty for binary or mode-only changes.
    pub hunks: String,
    pub added: usize,
    pub removed: usize,
    /// The file is in conflict: the index has no version of it that could be compared.
    pub unmerged: bool,
}

impl FileDiff {
    /// The file `path`, which is in conflict.
    pub fn unmerged(path: BString) -> FileDiff {
        FileDiff { path, unmerged: true, ..Default::default() }
    }
}

/// Heuristic used by Git: a NUL byte in the first 8000 bytes means binary.
pub fn is_binary(data: &[u8]) -> bool {
    data.iter().take(8000).any(|b| *b == 0)
}

/// Compute unified hunks between two texts.
pub fn unified(old: &[u8], new: &[u8], context: usize) -> (String, usize, usize) {
    let old = old.to_str_lossy();
    let new = new.to_str_lossy();
    let diff =
        similar::TextDiff::configure().algorithm(similar::Algorithm::Myers).diff_lines(old.as_ref(), new.as_ref());
    let mut added = 0;
    let mut removed = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    let mut out = String::new();
    for hunk in diff.unified_diff().context_radius(context).missing_newline_hint(true).iter_hunks() {
        out.push_str(&hunk.to_string());
    }
    (out, added, removed)
}

/// The git mode string, e.g. `100644`.
pub fn mode_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Tree => "040000",
        EntryKind::Blob => "100644",
        EntryKind::BlobExecutable => "100755",
        EntryKind::Link => "120000",
        EntryKind::Commit => "160000",
    }
}

impl Repo {
    pub(crate) fn side_bytes(&self, entry: Option<FlatEntry>, path: &BString, from_worktree: bool) -> Result<Vec<u8>> {
        if from_worktree {
            return Ok(self.read_worktree_as_git(path.as_ref())?.unwrap_or_default());
        }
        match entry {
            Some(e) if matches!(e.kind, EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link) => {
                self.read_blob(e.id)
            }
            Some(e) if e.kind == EntryKind::Commit => Ok(format!("Subproject commit {}\n", e.id).into_bytes()),
            _ => Ok(Vec::new()),
        }
    }

    /// Diff each change. For `NewSide::Worktree`, the new content is read from disk.
    pub fn diff_changes(&self, changes: &[PathChange], new_side: NewSide, context: usize) -> Result<Vec<FileDiff>> {
        let mut out = Vec::with_capacity(changes.len());
        for change in changes {
            let old = self.side_bytes(change.old, &change.path, false)?;
            let new =
                self.side_bytes(change.new, &change.path, new_side == NewSide::Worktree && change.new.is_some())?;
            let binary = is_binary(&old) || is_binary(&new);
            let (hunks, added, removed) = if binary { (String::new(), 0, 0) } else { unified(&old, &new, context) };
            out.push(FileDiff {
                path: change.path.clone(),
                old: change.old,
                new: change.new,
                binary,
                hunks,
                added,
                removed,
                unmerged: false,
            });
        }
        Ok(out)
    }

    /// Hash bytes as a blob id without writing them (for `index a..b` lines of worktree diffs).
    pub fn hash_blob(&self, data: &[u8]) -> Result<ObjectId> {
        Ok(gix::objs::compute_hash(self.object_hash(), gix::objs::Kind::Blob, data)?)
    }
}

/// One file's entry in a diffstat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatFile {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    /// For binary files: the blob sizes before and after, in bytes.
    pub binary: Option<(u64, u64)>,
    /// The file is in conflict, so there is nothing to count.
    pub unmerged: bool,
}

/// One rendered diffstat line: `text` (` name | count`, or the forms with `Bin a -> b bytes` and `Unmerged`),
/// followed, when `plus + minus > 0`, by a space and `plus` `+` signs then `minus` `-` signs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatRow {
    pub text: String,
    pub plus: usize,
    pub minus: usize,
}

impl StatRow {
    /// The row without colour.
    pub fn plain(&self) -> String {
        if self.plus + self.minus == 0 {
            self.text.clone()
        } else {
            format!("{} {}{}", self.text, "+".repeat(self.plus), "-".repeat(self.minus))
        }
    }
}

/// Lay out a diffstat the way `git diff --stat` does on output that is not a terminal (80
/// columns): one row per file, then the summary line. Behaviour pinned down by observing Git:
///
/// * Rows are at most 79 columns. The count column is as wide as the widest count (at least 3
///   when there is a binary file, for `Bin`).
/// * Names get the room they need and the graph the rest. When both don't fit, the graph keeps
///   what it needs if the names can still have 50 columns; otherwise names get 50 columns and
///   the graph the rest. A shortened name is `...` plus its tail, cut back to a `/` if the tail
///   has one.
/// * A graph wider than its room is scaled: a non-zero count `n` gets `1 + n * (room - 1) / max`
///   signs. Insertions and deletions are scaled separately; when their signs add up to more than
///   the scaled total, the side with more changed lines (insertions on a tie) gives one sign up,
///   keeping at least one.
/// * A file in conflict has the word `Unmerged` in place of count and graph. It takes as much room from the
///   names as a graph of 4 columns, and the summary doesn't count it.
pub fn diffstat(files: &[StatFile]) -> (Vec<StatRow>, String) {
    const WIDTH: usize = 80;
    const NAME_SHARE: usize = WIDTH * 5 / 8;
    const UNMERGED_NEED: usize = 4;
    let counted: Vec<&StatFile> = files.iter().filter(|f| !f.unmerged).collect();
    let count_width = counted
        .iter()
        .map(|f| if f.binary.is_some() { 3 } else { (f.added + f.removed).to_string().len() })
        .max()
        .unwrap_or(1);
    let name_need = files.iter().map(|f| f.path.chars().count()).max().unwrap_or(0);
    let max_change = counted.iter().filter(|f| f.binary.is_none()).map(|f| f.added + f.removed).max().unwrap_or(0);
    let graph_need = if counted.len() < files.len() { max_change.max(UNMERGED_NEED) } else { max_change };
    // Leading space, " | ", the count and the space before the graph; one column stays free.
    let room = (WIDTH - 1).saturating_sub(5 + count_width);
    let (name_width, graph_width) = if name_need + graph_need <= room {
        (name_need, graph_need)
    } else {
        let name = room.saturating_sub(graph_need).max(name_need.min(NAME_SHARE)).min(name_need);
        (name, room.saturating_sub(name))
    };
    let scale = |n: usize| {
        if n == 0 || max_change <= graph_width { n } else { 1 + n * graph_width.saturating_sub(1) / max_change }
    };
    let rows = files
        .iter()
        .map(|f| {
            let name = shorten_name(&f.path, name_width);
            if f.unmerged {
                return StatRow { text: format!(" {name:<name_width$} | Unmerged"), plus: 0, minus: 0 };
            }
            match f.binary {
                Some((old, new)) => StatRow {
                    text: format!(" {name:<name_width$} | {:>count_width$} {old} -> {new} bytes", "Bin"),
                    plus: 0,
                    minus: 0,
                },
                None => {
                    let (mut plus, mut minus) = (scale(f.added), scale(f.removed));
                    if plus + minus > scale(f.added + f.removed) {
                        if f.added >= f.removed && plus > 1 {
                            plus -= 1;
                        } else if minus > 1 {
                            minus -= 1;
                        }
                    }
                    StatRow {
                        text: format!(" {name:<name_width$} | {:>count_width$}", f.added + f.removed),
                        plus,
                        minus,
                    }
                }
            }
        })
        .collect();
    let insertions: usize = files.iter().map(|f| f.added).sum();
    let deletions: usize = files.iter().map(|f| f.removed).sum();
    let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut summary = format!(" {}", plural(counted.len(), "file changed", "files changed"));
    if counted.is_empty() {
        return (rows, summary);
    }
    if insertions > 0 || deletions == 0 {
        summary.push_str(&format!(", {}", plural(insertions, "insertion(+)", "insertions(+)")));
    }
    if deletions > 0 || insertions == 0 {
        summary.push_str(&format!(", {}", plural(deletions, "deletion(-)", "deletions(-)")));
    }
    (rows, summary)
}

/// `...` plus the tail of `name` that fits in `width` columns, starting at a `/` when it has one.
fn shorten_name(name: &str, width: usize) -> String {
    let len = name.chars().count();
    if len <= width {
        return name.to_owned();
    }
    let keep = width.saturating_sub(3);
    let tail: String = name.chars().skip(len - keep).collect();
    match tail.find('/') {
        Some(i) => format!("...{}", &tail[i..]),
        None => format!("...{tail}"),
    }
}

/// Render a file diff in `git diff` format (without colour).
pub fn render(diff: &FileDiff, worktree_new_id: Option<ObjectId>) -> String {
    let p = diff.path.to_str_lossy();
    if diff.unmerged {
        return format!("* Unmerged path {p}\n");
    }
    let mut out = String::new();
    out.push_str(&format!("diff --git a/{p} b/{p}\n"));
    let null = "0000000";
    let old_id = diff.old.map(|e| crate::short(&e.id)).unwrap_or_else(|| null.into());
    let new_id = worktree_new_id.or(diff.new.map(|e| e.id)).map(|id| crate::short(&id)).unwrap_or_else(|| null.into());
    match (diff.old, diff.new) {
        (None, Some(n)) => {
            out.push_str(&format!("new file mode {}\n", mode_str(n.kind)));
            out.push_str(&format!("index {old_id}..{new_id}\n"));
        }
        (Some(o), None) => {
            out.push_str(&format!("deleted file mode {}\n", mode_str(o.kind)));
            out.push_str(&format!("index {old_id}..{new_id}\n"));
        }
        (Some(o), Some(n)) if o.kind != n.kind => {
            out.push_str(&format!("old mode {}\nnew mode {}\n", mode_str(o.kind), mode_str(n.kind)));
            out.push_str(&format!("index {old_id}..{new_id}\n"));
        }
        (Some(o), Some(_)) => out.push_str(&format!("index {old_id}..{new_id} {}\n", mode_str(o.kind))),
        (None, None) => {}
    }
    if diff.binary {
        out.push_str(&format!(
            "Binary files {} and {} differ\n",
            if diff.old.is_some() { format!("a/{p}") } else { "/dev/null".into() },
            if diff.new.is_some() { format!("b/{p}") } else { "/dev/null".into() }
        ));
        return out;
    }
    if diff.hunks.is_empty() {
        return out;
    }
    out.push_str(&format!("--- {}\n", if diff.old.is_some() { format!("a/{p}") } else { "/dev/null".into() }));
    out.push_str(&format!("+++ {}\n", if diff.new.is_some() { format!("b/{p}") } else { "/dev/null".into() }));
    out.push_str(&diff.hunks);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_counts_lines() {
        let (hunks, added, removed) = unified(b"a\nb\nc\n", b"a\nB\nc\nd\n", 3);
        assert_eq!((added, removed), (2, 1));
        assert!(hunks.starts_with("@@ -1,3 +1,4 @@"));
        assert!(hunks.contains("-b\n+B\n"));
    }

    fn stat(files: &[(&str, usize, usize)]) -> Vec<String> {
        stat_beside(files, &[])
    }

    /// The diffstat of these files, followed by files in conflict.
    fn stat_beside(files: &[(&str, usize, usize)], unmerged: &[&str]) -> Vec<String> {
        let files =
            files.iter().map(|(p, a, r)| StatFile { path: (*p).into(), added: *a, removed: *r, ..Default::default() });
        let unmerged = unmerged.iter().map(|p| StatFile { path: (*p).into(), unmerged: true, ..Default::default() });
        let (rows, summary) = diffstat(&files.chain(unmerged).collect::<Vec<_>>());
        rows.iter().map(StatRow::plain).chain([summary]).collect()
    }

    // Expected strings below were observed from `git log --stat` (Git 2.52, not a terminal).
    #[test]
    fn diffstat_small_changes_are_not_scaled() {
        assert_eq!(
            stat(&[("a.txt", 2, 0), ("b.txt", 1, 0)]),
            [" a.txt | 2 ++", " b.txt | 1 +", " 2 files changed, 3 insertions(+)"]
        );
        assert_eq!(stat(&[("m", 0, 0)]), [" m | 0", " 1 file changed, 0 insertions(+), 0 deletions(-)"]);
        assert_eq!(stat(&[("g", 0, 1)]), [" g | 1 -", " 1 file changed, 1 deletion(-)"]);
    }

    #[test]
    fn diffstat_scales_insertions_and_deletions_separately() {
        let rows = stat(&[("del.txt", 0, 50), ("mid.txt", 80, 30), ("small.txt", 4, 0)]);
        assert_eq!(rows[0], format!(" del.txt   |  50 {}", "-".repeat(28)));
        assert_eq!(rows[1], format!(" mid.txt   | 110 {}{}", "+".repeat(45), "-".repeat(17)));
        assert_eq!(rows[2], " small.txt |   4 +++");
        assert_eq!(rows[3], " 3 files changed, 84 insertions(+), 80 deletions(-)");
        let rows = stat(&[("big", 200, 0), ("f1", 1, 1)]);
        assert_eq!(rows[1], " f1  |   2 +-");
        // When the two runs overshoot the scaled total, the longer one gives a sign up.
        let rows = stat(&[
            ("CHANGELOG.md", 8, 0),
            ("crates/veyra-cli/src/cmd/repo.rs", 8, 0),
            ("crates/veyra-cli/tests/cli.rs", 60, 0),
            ("crates/veyra-core/src/index.rs", 22, 4),
            ("docs/COMMANDS.md", 1, 1),
        ]);
        assert_eq!(rows[2], format!(" crates/veyra-cli/tests/cli.rs    | 60 {}", "+".repeat(40)));
        assert_eq!(rows[3], format!(" crates/veyra-core/src/index.rs   | 26 {}---", "+".repeat(14)));
        assert_eq!(rows[4], " docs/COMMANDS.md                 |  2 +-");
        let rows = stat(&[
            ("{a => b}/f002", 6, 9),
            ("{a => b}/f010", 30, 11),
            ("{a => b}/f071", 60, 60),
            ("{a => b}/zbig", 240, 0),
        ]);
        assert_eq!(rows[0], " {a => b}/f002 |  15 ++--");
        assert_eq!(rows[1], " {a => b}/f010 |  41 +++++++---");
        assert_eq!(rows[2], format!(" {{a => b}}/f071 | 120 {}{}", "+".repeat(14), "-".repeat(15)));
        assert_eq!(rows[3], format!(" {{a => b}}/zbig | 240 {}", "+".repeat(58)));
        // Equal runs: the side with more changed lines gives the sign up.
        let rows = stat(&[("{a => b}/f000", 23, 22), ("{a => b}/f003", 14, 15), ("{a => b}/zbig", 240, 0)]);
        assert_eq!(rows[0], " {a => b}/f000 |  45 +++++------");
        assert_eq!(rows[1], " {a => b}/f003 |  29 ++++---");
    }

    #[test]
    fn diffstat_shortens_long_names() {
        let long = format!("d/{}.txt", "n".repeat(70));
        // The graph needs little room: the name gets the rest.
        assert_eq!(stat(&[(&long, 1, 0)])[0], format!(" ...{}.txt | 1 +", "n".repeat(65)));
        // The graph needs much: names get 50 columns, cut back to a `/`.
        let path = "aaaaaaaaaaaa/bbbbbbbbbbbb/cccccccccccc/dddddddddddd/eeeeeeeeeeee/ffff.txt";
        assert_eq!(
            stat(&[(path, 300, 0)])[0],
            format!(" {:<50} | 300 {}", ".../dddddddddddd/eeeeeeeeeeee/ffff.txt", "+".repeat(21))
        );
        let name = "m".repeat(60);
        assert_eq!(stat(&[(&name, 295, 0)])[0], format!(" ...{} | 295 {}", "m".repeat(47), "+".repeat(21)));
        assert_eq!(stat(&[(&name, 5, 0)])[0], format!(" {name} | 5 +++++"));
    }

    #[test]
    fn diffstat_binary_files() {
        let files = [
            StatFile { path: "k".into(), added: 1000, ..Default::default() },
            StatFile { path: "z".into(), binary: Some((0, 1)), ..Default::default() },
        ];
        let (rows, summary) = diffstat(&files);
        assert_eq!(rows[0].plain(), format!(" k | 1000 {}", "+".repeat(69)));
        assert_eq!(rows[1].plain(), " z |  Bin 0 -> 1 bytes");
        assert_eq!(summary, " 2 files changed, 1000 insertions(+)");
    }

    // Observed from `git diff --staged --stat` during a merge (Git 2.52).
    #[test]
    fn diffstat_files_in_conflict() {
        assert_eq!(stat_beside(&[], &["c", "d/c"]), [" c   | Unmerged", " d/c | Unmerged", " 0 files changed"]);
        let graph = "+".repeat(65);
        assert_eq!(
            stat_beside(&[("big", 300, 1), ("small", 1, 0)], &["c"]),
            [
                &format!(" big   | 301 {graph}-"),
                " small |   1 +",
                " c     | Unmerged",
                " 2 files changed, 301 insertions(+), 1 deletion(-)"
            ]
        );
        // The room for names: 69 columns, and less beside a graph of more than 4.
        let m = |n: usize| "m".repeat(n);
        assert_eq!(stat_beside(&[], &[&m(69)])[0], format!(" {} | Unmerged", m(69)));
        assert_eq!(stat_beside(&[], &[&m(70)])[0], format!(" ...{} | Unmerged", m(66)));
        assert_eq!(stat_beside(&[("f", 4, 0)], &[&m(90)])[1], format!(" ...{} | Unmerged", m(66)));
        assert_eq!(stat_beside(&[("f", 5, 0)], &[&m(90)])[1], format!(" ...{} | Unmerged", m(65)));
        assert_eq!(stat_beside(&[("f", 100, 0)], &[&m(90)])[1], format!(" ...{} | Unmerged", m(47)));
        assert_eq!(stat_beside(&[("f", 100, 0)], &[&m(90)])[0], format!(" {:<50} | 100 {}", "f", "+".repeat(21)));
    }

    #[test]
    fn a_file_in_conflict_is_only_named() {
        assert_eq!(render(&FileDiff::unmerged("d/c".into()), None), "* Unmerged path d/c\n");
    }

    #[test]
    fn binary_detection() {
        assert!(is_binary(b"abc\0def"));
        assert!(!is_binary(b"plain text"));
    }
}
