//! `ls-tree`: what is in a commit or folder, for scripts.

use anyhow::{Context, Result, bail};
use veyra_core::gix::objs::tree::EntryKind;
use veyra_core::listing::{TreeLine, TreeOptions, path_in_tree};
use veyra_core::magic::{self, Wildcards};
use veyra_core::worktree::refuse_empty;
use veyra_core::{BStr, BString, ByteSlice, Repo};

use crate::cli::LsTreeArgs;
use crate::{Ctx, ui};

/// A part of `--format`.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    Text(u8),
    Mode,
    Kind,
    Name,
    Size { is_padded: bool },
    Path,
}

pub fn ls_tree(ctx: &Ctx, args: LsTreeArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let object = repo.rev_parse_in(&ctx.cwd, &args.tree)?;
    let tree = repo.rev_parse_tree(&object.to_string()).with_context(|| format!("'{}' is not a tree", args.tree))?;
    let format = match () {
        _ if args.format.is_some() => args.format.as_deref().unwrap_or_default(),
        _ if args.name_only || args.name_status => "%(path)",
        _ if args.object_only => "%(objectname)",
        _ if args.long => "%(objectmode) %(objecttype) %(objectname) %(objectsize:padded)%x09%(path)",
        _ => "%(objectmode) %(objecttype) %(objectname)%x09%(path)",
    };
    let format = parts_of(format)?;
    // With `core.abbrev` if there is no number.
    let digits = match args.abbrev.as_deref() {
        None => Some(usize::MAX),
        Some("") => None,
        Some(n) => match n.parse::<i64>().with_context(|| format!("--abbrev={n}: that isn't a number"))? {
            0 => Some(usize::MAX),
            n => Some(usize::try_from(n).unwrap_or(0)),
        },
    };

    let here = if args.full_tree { String::new() } else { repo.folder_of(&ctx.cwd) };
    let mut paths = args.paths.iter().map(|path| given_path(&here, path)).collect::<Result<Vec<_>>>()?;
    if paths.is_empty() && !here.is_empty() {
        paths.push(format!("{here}/").into());
    }
    let options =
        TreeOptions { recursive: args.recursive, only_trees: args.only_trees, with_trees: args.with_trees, paths };
    let lines = repo.list_tree(tree, &options)?;
    if format.iter().any(|part| matches!(part, Part::Size { .. })) {
        repo.ensure_objects(lines.iter().filter(|line| is_file(line)).map(|line| line.id))?;
    }

    let mut out = Vec::new();
    for line in &lines {
        for part in &format {
            match part {
                Part::Text(c) => out.push(*c),
                Part::Mode => out.extend(veyra_core::diff::mode_str(line.kind).bytes()),
                Part::Kind => out.extend(match line.kind {
                    EntryKind::Tree => &b"tree"[..],
                    EntryKind::Commit => b"commit",
                    _ => b"blob",
                }),
                Part::Name => out.extend(repo.short_id(line.id, digits)?.bytes()),
                Part::Size { is_padded } => {
                    let size = size_of(&repo, line)?;
                    out.extend(if *is_padded { format!("{size:>7}") } else { size }.bytes());
                }
                Part::Path => {
                    let path = if args.full_name { line.path.clone() } else { seen_from(&here, line.path.as_ref()) };
                    out.extend(if args.nul { path } else { repo.quoted_path(path.as_ref()) }.iter());
                }
            }
        }
        out.push(if args.nul { 0 } else { b'\n' });
    }
    Ok(ui::raw(&out)?)
}

fn is_file(line: &TreeLine) -> bool {
    !matches!(line.kind, EntryKind::Tree | EntryKind::Commit)
}

/// How many bytes a file has. Folders and submodules have no size.
fn size_of(repo: &Repo, line: &TreeLine) -> Result<String> {
    if !is_file(line) {
        return Ok("-".into());
    }
    let header = repo.git().find_header(line.id).with_context(|| format!("could not read {}", line.path))?;
    Ok(header.size().to_string())
}

/// The path in the tree that an argument typed in its folder `here` means. There are no wildcards.
fn given_path(here: &str, arg: &str) -> Result<BString> {
    refuse_empty(arg)?;
    let (magic, path) = magic::parse(arg)?;
    if magic.exclude || magic.icase || magic.wildcards == Wildcards::Glob {
        bail!("'{arg}': `ls-tree` has no wildcards and no exclusions\n  hint: a file of that name is `./{arg}`");
    }
    let here = if magic.top { "" } else { here };
    let path = path_in_tree(here, path).with_context(|| format!("'{arg}' is outside the repository"))?;
    Ok(path.into())
}

/// `path` as seen from the folder `here`, which is `./`. The folders that it is in are `../`, `../../`, and so on.
fn seen_from(here: &str, path: &BStr) -> BString {
    let here: Vec<&[u8]> = here.as_bytes().split_str("/").filter(|name| !name.is_empty()).collect();
    let names: Vec<&[u8]> = path.split_str("/").collect();
    let common = here.iter().zip(&names).take_while(|(a, b)| a == b).count();
    let mut out = b"../".repeat(here.len() - common);
    out.extend(names[common..].join(&b'/'));
    if out.is_empty() { "./".into() } else { out.into() }
}

fn parts_of(format: &str) -> Result<Vec<Part>> {
    let mut parts = Vec::new();
    let mut rest = format;
    while let Some(percent) = rest.find('%') {
        parts.extend(rest.bytes().take(percent).map(Part::Text));
        rest = &rest[percent + 1..];
        let (part, len) = match rest.as_bytes() {
            [b'%', ..] => (Part::Text(b'%'), 1),
            [b'x', a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => {
                (Part::Text(u8::from_str_radix(&rest[1..3], 16)?), 3)
            }
            [b'(', ..] => {
                let Some(end) = rest.find(')') else { bail!("--format: '%{rest}' has no ')'") };
                let part = match &rest[1..end] {
                    "objectmode" => Part::Mode,
                    "objecttype" => Part::Kind,
                    "objectname" => Part::Name,
                    "objectsize" => Part::Size { is_padded: false },
                    "objectsize:padded" => Part::Size { is_padded: true },
                    "path" => Part::Path,
                    name => bail!(
                        "--format: there is no '%({name})'\n  hint: there are %(objectmode), %(objecttype), %(objectname), \
                         %(objectsize), %(objectsize:padded) and %(path)"
                    ),
                };
                (part, end + 1)
            }
            _ => bail!(
                "--format: '%{rest}' isn't valid\n  hint: a percent sign is '%%', and a character is '%x' with two digits"
            ),
        };
        parts.push(part);
        rest = &rest[len..];
    }
    parts.extend(rest.bytes().map(Part::Text));
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_seen_from_a_folder() {
        for (here, path, seen) in [
            ("", "d/x", "d/x"),
            ("d", "d/x", "x"),
            ("d", "a", "../a"),
            ("d", "d", "./"),
            ("d/e", "d", "../"),
            ("d/e", "d/e", "./"),
            ("d/e", "d/x", "../x"),
            ("d/e", "a", "../../a"),
            ("d", "dd/x", "../dd/x"),
        ] {
            assert_eq!(seen_from(here, path.into()), seen, "{path} from {here}");
        }
    }

    #[test]
    fn a_format_has_fields_and_text() {
        use Part::*;
        assert_eq!(parts_of("a%%%x41%(path)").unwrap(), [Text(b'a'), Text(b'%'), Text(b'A'), Path]);
        assert_eq!(parts_of("").unwrap(), []);
        for wrong in ["%", "%x4", "%xzz", "%q", "%(path", "%(zzz)", "%x\u{fc}"] {
            assert!(parts_of(wrong).is_err(), "{wrong}");
        }
    }
}
