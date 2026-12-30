//! What is in a tree (`ls-tree`), and how names are written for programs.

use anyhow::Result;
use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::tree::EntryKind;
use gix::prelude::ObjectIdExt;

use crate::Repo;

/// One entry of a tree, or of a tree in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeLine {
    pub kind: EntryKind,
    pub id: ObjectId,
    /// From the top of the tree.
    pub path: BString,
}

/// What [`Repo::list_tree`] lists.
#[derive(Debug, Clone, Default)]
pub struct TreeOptions {
    /// Also what is in the folders (`-r`), instead of the folders themselves.
    pub recursive: bool,
    /// Only folders and submodules (`-d`).
    pub only_trees: bool,
    /// Also the folders whose content is listed (`-t`).
    pub with_trees: bool,
    /// Only what has one of these names, and what is in there: names from the top of the tree, no wildcards. With a `/` at the
    /// end, it is what is in the folder, not the folder itself. All if there are none.
    pub paths: Vec<BString>,
}

impl TreeOptions {
    /// Is this what was asked for, or something in it?
    fn selects(&self, path: &BStr, is_folder: bool) -> bool {
        self.paths.is_empty()
            || self.paths.iter().any(|given| {
                let name = given.strip_suffix(b"/").unwrap_or(given);
                match path.strip_prefix(name) {
                    _ if name.is_empty() => true,
                    Some(b"") => is_folder || name.len() == given.len(),
                    Some(rest) => rest.starts_with(b"/"),
                    None => false,
                }
            })
    }

    /// Is something in this folder asked for, so that it isn't about the folder itself?
    fn leads_through(&self, folder: &BStr) -> bool {
        self.paths.iter().any(|given| given.strip_prefix(folder.as_bytes()).is_some_and(|rest| rest.starts_with(b"/")))
    }
}

impl Repo {
    /// The entries of `tree`, in its order.
    pub fn list_tree(&self, tree: ObjectId, options: &TreeOptions) -> Result<Vec<TreeLine>> {
        let mut lines = Vec::new();
        self.list_folder(tree, BStr::new(""), options, &mut lines)?;
        Ok(lines)
    }

    /// `folder` is the path of `tree`, with a `/` at the end if it isn't the top.
    fn list_folder(
        &self,
        tree: ObjectId,
        folder: &BStr,
        options: &TreeOptions,
        lines: &mut Vec<TreeLine>,
    ) -> Result<()> {
        for entry in self.read_tree(tree)?.decode()?.entries {
            let path = BString::from([folder.as_bytes(), entry.filename.as_bytes()].concat());
            let kind = entry.mode.kind();
            let is_folder = matches!(kind, EntryKind::Tree | EntryKind::Commit);
            let leads_through = kind == EntryKind::Tree && options.leads_through(path.as_ref());
            if !leads_through && !options.selects(path.as_ref(), is_folder) {
                continue;
            }
            let enter = kind == EntryKind::Tree && (leads_through || options.recursive);
            let is_shown = match is_folder {
                true => !enter || options.with_trees || (options.recursive && options.only_trees),
                false => !options.only_trees,
            };
            if is_shown {
                lines.push(TreeLine { kind, id: entry.oid.to_owned(), path: path.clone() });
            }
            if enter {
                let folder = BString::from([path.as_bytes(), b"/"].concat());
                self.list_folder(entry.oid.to_owned(), folder.as_ref(), options, lines)?;
            }
        }
        Ok(())
    }

    /// `id` with as many digits as it takes to tell it from all other objects, but at least `digits` of them. `None` stands for
    /// `core.abbrev`.
    pub fn short_id(&self, id: ObjectId, digits: Option<usize>) -> Result<String> {
        let (at_least, all) = (digits.map(|n| n.max(4)), id.kind().len_in_hex());
        let short = match at_least {
            Some(n) if n >= all => return Ok(id.to_string()),
            Some(n) => {
                self.git.objects.disambiguate_prefix(gix::odb::store::prefix::disambiguate::Candidate::new(id, n)?)?
            }
            None => id.attach(&self.git).shorten().ok(),
        };
        // (An object that isn't here, such as the commit of a submodule.)
        Ok(short.map_or_else(|| id.to_hex_with_len(at_least.unwrap_or(7)).to_string(), |short| short.to_string()))
    }

    /// `path` as Git writes it where programs read it line by line, see [`quoted`].
    pub fn quoted_path(&self, path: &BStr) -> BString {
        quoted(path, self.config_bool("core.quotePath").unwrap_or(true))
    }
}

/// `path` in double quotes and with escapes as in C, if it has a character that could be misunderstood: a control character, a
/// quote or a backslash, and with `all` anything that isn't ASCII.
pub fn quoted(path: &BStr, all: bool) -> BString {
    let is_unusual = |c: u8| c < b' ' || c == b'"' || c == b'\\' || c == 0x7f || (all && c >= 0x80);
    if !path.iter().any(|c| is_unusual(*c)) {
        return path.to_owned();
    }
    let mut out = b"\"".to_vec();
    for &c in path.iter() {
        match c {
            0x07 => out.extend(b"\\a"),
            0x08 => out.extend(b"\\b"),
            b'\t' => out.extend(b"\\t"),
            b'\n' => out.extend(b"\\n"),
            0x0b => out.extend(b"\\v"),
            0x0c => out.extend(b"\\f"),
            b'\r' => out.extend(b"\\r"),
            b'"' | b'\\' => out.extend([b'\\', c]),
            c if is_unusual(c) => out.extend(format!("\\{c:03o}").bytes()),
            c => out.push(c),
        }
    }
    out.push(b'"');
    out.into()
}

/// The path in a tree that `arg` stands for in its folder `dir`, whatever is in the working tree. A `/` at the end stays, and
/// `.` gets one: that is what is in the folder. The top of the tree is empty. `None` if it leads out of the tree.
pub fn path_in_tree(dir: &str, arg: &str) -> Option<String> {
    let arg = if cfg!(windows) { arg.replace('\\', "/") } else { arg.to_owned() };
    let mut names: Vec<&str> = dir.split('/').filter(|name| !name.is_empty()).collect();
    for name in arg.split('/') {
        match name {
            "" | "." => {}
            ".." => drop(names.pop()?),
            name => names.push(name),
        }
    }
    let is_inside = matches!(arg.rsplit('/').next(), Some("" | "." | ".."));
    let slash = if is_inside && !names.is_empty() { "/" } else { "" };
    Some(names.join("/") + slash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusual_names_are_quoted() {
        for (name, always, ascii) in [
            ("a b/c", "a b/c", "a b/c"),
            ("\u{e9}", "\"\\303\\251\"", "\u{e9}"),
            ("a\tb", "\"a\\tb\"", "\"a\\tb\""),
            ("\u{e9}\"\\\n", "\"\\303\\251\\\"\\\\\\n\"", "\"\u{e9}\\\"\\\\\\n\""),
            ("\u{1}\u{7f}\u{7}\u{8}\u{b}\u{c}\r", "\"\\001\\177\\a\\b\\v\\f\\r\"", "\"\\001\\177\\a\\b\\v\\f\\r\""),
        ] {
            assert_eq!(quoted(name.into(), true), always, "{name:?}");
            assert_eq!(quoted(name.into(), false), ascii, "{name:?}");
        }
    }

    #[test]
    fn paths_lead_from_a_folder_through_the_tree() {
        for (dir, arg, path) in [
            ("", "a", Some("a")),
            ("d", "a", Some("d/a")),
            ("d", ".", Some("d/")),
            ("d", "./", Some("d/")),
            ("d", "..", Some("")),
            ("d/e", "..", Some("d/")),
            ("d/e", "../x", Some("d/x")),
            ("", "./d/", Some("d/")),
            ("", "d//x", Some("d/x")),
            ("", "d/../a", Some("a")),
            ("", ".", Some("")),
            ("d", "../..", None),
            ("", "../a", None),
        ] {
            assert_eq!(path_in_tree(dir, arg).as_deref(), path, "{arg} in {dir}");
        }
    }
}
