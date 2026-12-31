//! Reads the reflogs, where Git notes what a branch or HEAD was at.

use anyhow::{Context, Result};
use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};

use crate::Repo;

/// One line of a reflog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// What the ref was at from then on.
    pub id: ObjectId,
    pub name: BString,
    pub email: BString,
    pub seconds: i64,
    pub offset: i32,
    pub message: BString,
}

impl Repo {
    /// The full name of the ref that Git finds under `name`: `refs/heads/main` for `main`, `heads/main` or itself.
    pub fn full_ref_name(&self, name: &str) -> Result<Option<String>> {
        if name == "HEAD" {
            return Ok(Some(name.to_owned()));
        }
        let refs = self.read_refs()?;
        // The order is that of gitrevisions(7).
        let places = ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"].map(|dir| format!("{dir}{name}"));
        let is_known = |full: &String| {
            full.starts_with("refs/") && (refs.plain.contains_key(full) || refs.symbolic.contains_key(full))
        };
        let head = format!("refs/remotes/{name}/HEAD");
        Ok(places.into_iter().chain([head]).find(is_known))
    }

    fn reflog_path(&self, name: &str) -> std::path::PathBuf {
        // A linked worktree has its own HEAD (and refs/bisect and refs/worktree), and shares the others.
        let is_own =
            !name.starts_with("refs/") || name.starts_with("refs/bisect/") || name.starts_with("refs/worktree/");
        let dir = if is_own { self.git_dir() } else { self.common_dir() };
        dir.join("logs").join(name)
    }

    /// The lines of the reflog of `name` (such as `HEAD` or `refs/heads/main`), the newest first. Empty if there is none.
    pub fn reflog(&self, name: &str) -> Result<Vec<LogLine>> {
        let path = self.reflog_path(name);
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
        };
        let mut lines: Vec<LogLine> = data.lines().filter_map(parse).collect();
        lines.reverse();
        Ok(lines)
    }

    /// The names of all refs that have a reflog.
    pub fn reflogs(&self) -> Result<Vec<String>> {
        let mut names = std::collections::BTreeSet::new();
        for top in [self.git_dir().join("logs"), self.common_dir().join("logs")] {
            let mut dirs = vec![top.clone()];
            while let Some(dir) = dirs.pop() {
                let entries = match std::fs::read_dir(&dir) {
                    Ok(entries) => entries,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err).with_context(|| format!("could not read {}", dir.display())),
                };
                for entry in entries {
                    let path = entry?.path();
                    if path.is_dir() {
                        dirs.push(path);
                        continue;
                    }
                    let name = path.strip_prefix(&top)?.to_string_lossy().replace('\\', "/");
                    // (The HEAD of the main worktree isn't the one of a linked worktree.)
                    if self.reflog_path(&name) == path {
                        names.insert(name);
                    }
                }
            }
        }
        Ok(names.into_iter().collect())
    }
}

/// `<old id> <new id> <name> <<email>> <seconds> <offset>\t<message>`. A line that can't be read says nothing.
fn parse(line: &[u8]) -> Option<LogLine> {
    let (head, message) = line.split_once_str("\t").unwrap_or((line, b""));
    let (_, rest) = head.split_once_str(" ")?;
    let (id, who) = rest.split_once_str(" ")?;
    let (who, when) = who.rsplit_once_str("> ")?;
    let (name, email) = who.rsplit_once_str("<")?;
    let (seconds, offset) = when.to_str().ok()?.split_once(' ')?;
    let offset: i32 = offset.parse().ok()?;
    Some(LogLine {
        id: ObjectId::from_hex(id).ok()?,
        name: name.trim_end().into(),
        email: email.into(),
        seconds: seconds.parse().ok()?,
        offset: (offset / 100 * 60 + offset % 100) * 60,
        message: message.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_who_when_and_why() {
        let (old, new) = ("0".repeat(40), "1234567890".repeat(4));
        let line =
            parse(format!("{old} {new} Ann <x> Lee <ann@example.com> 1700000000 -0330\tcommit: a\tb").as_bytes())
                .unwrap();
        assert_eq!(
            (line.id.to_string(), line.name.to_string(), line.email.to_string()),
            (new.clone(), "Ann <x> Lee".into(), "ann@example.com".into())
        );
        assert_eq!(
            (line.seconds, line.offset, line.message.to_string()),
            (1_700_000_000, -(3 * 60 + 30) * 60, "commit: a\tb".into())
        );
        let bare = parse(format!("{old} {new} Ann <> 5 +0530").as_bytes()).unwrap();
        assert_eq!((bare.email.len(), bare.offset, bare.message.len()), (0, 19_800, 0));
        for wrong in ["", "x", &format!("{old} {new}"), &format!("{old} zz Ann <a> 5 +0000\tx")] {
            assert_eq!(parse(wrong.as_bytes()), None, "{wrong}");
        }
    }
}
