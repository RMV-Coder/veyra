//! History views: `blame`, `log --graph`, and `clean`.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Result, anyhow};
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};

use crate::Repo;
use crate::commit::CommitInfo;
use crate::flat;
use crate::log::LogEntry;
use crate::worktree::TrackedDirectories;

/// One line of `blame` output.
#[derive(Debug, Clone)]
pub struct BlameLine {
    /// 1-based line number in the blamed file.
    pub line: usize,
    pub commit: ObjectId,
    pub author: String,
    pub time: i64,
    pub offset: i32,
    /// The path in the source commit, when it differs (the file was renamed since).
    pub source_path: Option<String>,
    pub text: String,
}

/// One row of a rendered history graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphRow {
    /// A commit line: graph prefix and the index of the commit in the input.
    Commit {
        prefix: String,
        index: usize,
        /// How many lanes go on after the edges below it.
        lanes: usize,
        /// How many columns the graph takes beside the text of the commit.
        width: usize,
    },
    /// A connector line between commits (`|\`, `|/`).
    Edge(String),
}

impl Repo {
    /// Who last changed each line of `path` as of `rev`.
    pub fn blame(&self, path: &BStr, rev: ObjectId) -> Result<Vec<BlameLine>> {
        let outcome =
            self.git.blame_file(path, rev, Default::default()).map_err(|e| anyhow!("could not blame {path}: {e}"))?;
        let lines: Vec<&[u8]> = outcome.blob.lines_with_terminator().collect();
        let mut infos: HashMap<ObjectId, CommitInfo> = HashMap::new();
        let mut out = Vec::with_capacity(lines.len());
        for entry in &outcome.entries {
            let info = match infos.entry(entry.commit_id) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(self.commit_info(entry.commit_id)?),
            };
            let start = entry.start_in_blamed_file as usize;
            for i in start..start + entry.len.get() as usize {
                let text = lines
                    .get(i)
                    .map(|l| l.trim_end_with(|c| c == '\n' || c == '\r').to_str_lossy().into_owned())
                    .unwrap_or_default();
                out.push(BlameLine {
                    line: i + 1,
                    commit: entry.commit_id,
                    author: info.author_name.clone(),
                    time: info.author_time,
                    offset: info.author_offset,
                    source_path: entry.source_file_name.as_ref().map(|p| p.to_string()),
                    text,
                });
            }
        }
        out.sort_by_key(|l| l.line);
        Ok(out)
    }

    /// Remove the untracked (non-ignored) files that `paths` selects. Without `dirs`, files inside wholly untracked
    /// directories are left alone, like `git clean` without `-d` and without paths. Returns the removed paths.
    pub fn clean(&self, paths: &crate::worktree::Pathspec, dirs: bool, dry_run: bool) -> Result<Vec<BString>> {
        let changes = self.worktree_changes()?;
        let index = self.flat_index()?;
        let tracked_dirs = TrackedDirectories::of(index.keys());
        let whole_dirs = self.untracked_directories_selected(paths, &changes.untracked, &tracked_dirs)?;
        let doomed: Vec<BString> = changes
            .untracked
            .iter()
            .filter(|p| {
                (paths.selects(p.as_ref()) || flat::ancestors(p).any(|dir| whole_dirs.contains(&dir)))
                    && !paths.leaves_out_untracked(p, &tracked_dirs, true)
            })
            .filter(|p| {
                dirs || match p.rfind_byte(b'/') {
                    None => true,
                    Some(i) => tracked_dirs.contains(&BString::from(&p[..i])),
                }
            })
            .cloned()
            .collect();
        if !dry_run && !doomed.is_empty() {
            let deletions: Vec<_> = doomed.iter().map(|p| (p.clone(), None)).collect();
            self.before_overwriting(&deletions, None, crate::saving::Loss::Allow)?;
            self.delete_from_worktree(&doomed)?;
        }
        Ok(doomed)
    }

    /// The directories without tracked files that a wildcard selects with everything in them. As in Git, it has to match
    /// all directories in there too: `*/` matches `a/` and `a/b/`, but `?/` only `a/`, so `a` isn't deleted.
    fn untracked_directories_selected(
        &self,
        paths: &crate::worktree::Pathspec,
        untracked: &[BString],
        tracked_dirs: &TrackedDirectories,
    ) -> Result<BTreeSet<BString>> {
        fn selects_all_below(paths: &crate::worktree::Pathspec, name: &BString, dir: &std::path::Path) -> bool {
            let Ok(entries) = std::fs::read_dir(dir) else { return false };
            paths.wildcard_selects_directory(name)
                && entries.into_iter().all(|entry| {
                    let Ok(entry) = entry else { return false };
                    let Ok(kind) = entry.file_type() else { return false };
                    let Ok(file) = gix::path::os_string_into_bstring(entry.file_name()) else { return !kind.is_dir() };
                    let below = BString::from([name.as_slice(), b"/", file.as_slice()].concat());
                    !kind.is_dir() || selects_all_below(paths, &below, &entry.path())
                })
        }
        let dirs: BTreeSet<BString> = untracked.iter().flat_map(flat::ancestors).collect();
        let mut selected = BTreeSet::new();
        for dir in dirs {
            if !tracked_dirs.contains(&dir)
                && selects_all_below(paths, &dir, &self.workdir()?.join(crate::repo::fs_path(dir.as_ref())?))
            {
                selected.insert(dir);
            }
        }
        Ok(selected)
    }
}

/// Render `git log --graph`-style lanes for commits already in topological order.
pub fn render_graph(commits: &[LogEntry]) -> Vec<GraphRow> {
    let edge = |row: String| GraphRow::Edge(row.trim_end().to_owned());
    let mut rows = Vec::new();
    // The commits that the lanes lead to.
    let mut lanes: Vec<ObjectId> = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        let col = lanes.iter().position(|id| *id == commit.id).unwrap_or_else(|| {
            lanes.push(commit.id);
            lanes.len() - 1
        });
        let prefix = "| ".repeat(col) + "* " + &"| ".repeat(lanes.len() - col - 1);
        let (place, before) = (rows.len(), lanes.len());
        rows.push(GraphRow::Commit { prefix, index, lanes: 0, width: 0 });

        // The lane goes on with the first parent, the others open new lanes to the right of it.
        lanes.splice(col..=col, commit.links.iter().copied());
        let columns = 2 * before.max(lanes.len());
        if commit.links.len() > 1 {
            rows.push(edge("| ".repeat(col) + "|" + &"\\ ".repeat(lanes.len() - col - 1)));
        } else if commit.links.is_empty() && col < lanes.len() {
            // The lane ends here, and those to the right of it move over.
            rows.push(edge("| ".repeat(col) + &" /".repeat(lanes.len() - col)));
        }

        // Two lanes waiting for the same commit merge back together. The right one crosses those between.
        for id in &commit.links {
            let mut waiting = (0..lanes.len()).filter(|i| lanes[*i] == *id);
            let (Some(left), Some(right)) = (waiting.next(), waiting.next()) else { continue };
            rows.push(edge("| ".repeat(right - 1) + "|" + &"/ ".repeat(lanes.len() - right)));
            lanes.remove(right);
            for i in (left + 1..right).rev() {
                rows.push(edge("| ".repeat(i - 1) + "|/" + &"| ".repeat(lanes.len() - i)));
            }
        }
        if let GraphRow::Commit { lanes: after, width, .. } = &mut rows[place] {
            (*after, *width) = (lanes.len(), columns);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::sample::Index;

    use super::*;

    fn id(n: u8) -> ObjectId {
        let mut b = [0u8; 20];
        b[19] = n;
        ObjectId::from_bytes_or_panic(&b)
    }

    fn commit(n: u8, links: &[u8]) -> LogEntry {
        LogEntry { id: id(n), links: links.iter().map(|p| id(*p)).collect(), mark: Default::default(), source: None }
    }

    fn render(commits: &[LogEntry]) -> String {
        render_graph(commits)
            .into_iter()
            .map(|r| match r {
                GraphRow::Commit { prefix, index, .. } => format!("{}{}", prefix, index),
                GraphRow::Edge(e) => e,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Text of several lines goes on beside the edges, and then beside the lanes that are left.
    #[test]
    fn a_commit_knows_what_stands_beside_its_text() {
        let commits = [commit(4, &[3, 2]), commit(2, &[1]), commit(3, &[1]), commit(1, &[])];
        let rows = render_graph(&commits).into_iter().filter_map(|row| match row {
            GraphRow::Commit { lanes, width, .. } => Some((lanes, width)),
            GraphRow::Edge(_) => None,
        });
        assert_eq!(rows.collect::<Vec<_>>(), [(2, 4), (2, 4), (1, 4), (0, 2)]);
    }

    #[test]
    fn linear_history_is_a_single_lane() {
        let commits = vec![commit(3, &[2]), commit(2, &[1]), commit(1, &[])];
        assert_eq!(render(&commits), "* 0\n* 1\n* 2");
    }

    #[test]
    fn a_merge_opens_and_closes_a_lane() {
        // 4 = merge(3, 2); 3 -> 1; 2 -> 1
        let commits = vec![commit(4, &[3, 2]), commit(2, &[1]), commit(3, &[1]), commit(1, &[])];
        assert_eq!(render(&commits), "* 0\n|\\\n| * 1\n* | 2\n|/\n* 3");
    }

    #[test]
    fn a_lane_that_ends_makes_room() {
        // 5 = merge(2, 1); 4 -> 1. The parent of 2 isn't shown. As it isn't the child of 2, 4 has a new lane.
        let commits = vec![commit(5, &[2, 1]), commit(2, &[]), commit(4, &[1]), commit(1, &[])];
        assert_eq!(render(&commits), "* 0\n|\\\n* | 1\n /\n| * 2\n|/\n* 3");
        // Without other lanes, the next one is in the same place.
        assert_eq!(render(&[commit(2, &[]), commit(1, &[])]), "* 0\n* 1");
    }

    #[test]
    fn a_lane_crosses_those_on_its_way() {
        // 6 = merge(3, 2, 1); 5 -> 3
        let commits = vec![commit(6, &[3, 2, 1]), commit(5, &[3]), commit(3, &[]), commit(2, &[]), commit(1, &[])];
        assert_eq!(render(&commits), "* 0\n|\\ \\\n| | | * 1\n| | |/\n| |/|\n|/| |\n* | | 2\n / /\n* | 3\n /\n* 4");
    }

    /// The commits that the lines lead to that start at the commit in the row `start`.
    fn follow(rows: &[Vec<u8>], start: usize) -> Vec<usize> {
        let at = |row: usize, x: usize| rows.get(row).and_then(|r| r.get(x)).copied().unwrap_or(b' ');
        let x = rows[start].iter().position(|c| *c == b'*').unwrap();
        // Lines as the row and the position they come from, and whether they go to the left. They keep to
        // that where they cross others.
        let mut lines = Vec::new();
        if x > 0 && at(start + 1, x - 1) == b'/' {
            lines.push((start + 1, x - 2, true));
        }
        if b"|*".contains(&at(start + 1, x)) {
            lines.push((start, x, false));
        }
        if at(start + 1, x + 1) == b'\\' {
            lines.push((start + 1, x + 2, false));
        }
        let mut ends = Vec::new();
        for (mut row, mut x, mut left) in lines {
            loop {
                row += 1;
                let slash = x > 0 && at(row, x - 1) == b'/';
                match at(row, x) {
                    _ if slash && left => x -= 2,
                    b'*' => break,
                    b'|' => left = false,
                    _ if slash => (x, left) = (x - 2, true),
                    _ if at(row, x + 1) == b'\\' => (x, left) = (x + 2, false),
                    _ => panic!("a line ends in row {row}"),
                }
            }
            ends.push(row);
        }
        ends
    }

    proptest! {
        #[test]
        fn lines_lead_to_the_parents(links in prop::collection::vec(prop::collection::vec(any::<Index>(), 0..3), 1..12)) {
            let count = links.len();
            let links: Vec<Vec<usize>> = links.into_iter().enumerate().map(|(n, links)| {
                let later = count - n - 1;
                let mut links: Vec<usize> = links.iter().filter(|_| later > 0).map(|i| n + 1 + i.index(later)).collect();
                links.dedup();
                links
            }).collect();
            let commits: Vec<LogEntry> = links.iter().enumerate().map(|(n, links)| {
                commit(n as u8, &links.iter().map(|n| *n as u8).collect::<Vec<_>>())
            }).collect();
            let mut rows = Vec::new();
            let mut places = Vec::new();
            for row in render_graph(&commits) {
                rows.push(match row {
                    GraphRow::Commit { prefix, index, .. } => {
                        prop_assert_eq!(index, places.len());
                        places.push(rows.len());
                        prefix.into_bytes()
                    }
                    GraphRow::Edge(edge) => edge.into_bytes(),
                });
            }
            for (n, links) in links.iter().enumerate() {
                let mut found = follow(&rows, places[n]);
                if links.is_empty() {
                    // Nothing leads to the next commit, even if that is right below.
                    found.retain(|row| *row != places[n] + 1);
                }
                found.sort_unstable();
                let mut expected: Vec<usize> = links.iter().map(|n| places[*n]).collect();
                expected.sort_unstable();
                prop_assert_eq!(found, expected, "commit {} in {:#?}", n, rows.iter().map(|r| r.to_str_lossy()).collect::<Vec<_>>());
            }
        }
    }
}
