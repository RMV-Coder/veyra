//! Git's pathspec magic: what a path argument that starts with a colon means. See `pathspec` in `git help glossary`.

use anyhow::{Result, bail};

/// The magic of one path argument.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Magic {
    /// `:!a`, `:^a` or `:(exclude)a`: leave out what this selects.
    pub exclude: bool,
    /// `:/a` or `:(top)a`: from the top of the repository, not from the current directory.
    pub top: bool,
    /// `:(icase)a`: upper and lower case are the same.
    pub icase: bool,
    pub wildcards: Wildcards,
}

/// What `*`, `?` and `[` are in a path argument.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Wildcards {
    /// Wildcards that also match a slash.
    #[default]
    Any,
    /// `:(literal)`: ordinary characters.
    Literal,
    /// `:(glob)`: wildcards that don't match a slash, except for `**`.
    Glob,
}

/// Does this argument have any magic? Everything that starts with a colon is special to Git, also `:a` and `:`.
pub fn is_magic(arg: &str) -> bool {
    arg.starts_with(':')
}

/// Is this pathspec magic, even where a revision is expected? (There, `:/text` is a commit with that text, and
/// `:path` a file in the index.)
pub fn is_certainly_magic(arg: &str) -> bool {
    arg == ":/" || [":(", ":!", ":^"].iter().any(|magic| arg.starts_with(magic))
}

/// The magic of `arg`, and the path after it. An empty path is the directory that it starts from.
///
/// Fails if any of it is unknown, contradictory or not supported: an exclusion that is misunderstood could cost the
/// files that it is meant to keep.
pub fn parse(arg: &str) -> Result<(Magic, &str)> {
    let mut magic = Magic::default();
    let Some(rest) = arg.strip_prefix(':') else { return Ok((magic, arg)) };
    let hint = format!("  hint: a file of that name is `./{arg}`");

    // The long form is only one right after the first colon: `:!(a)` excludes a file called `(a)`.
    if let Some(rest) = rest.strip_prefix('(') {
        let Some((words, path)) = rest.split_once(')') else {
            bail!("'{arg}' has no ')' at the end of its pathspec magic\n{hint}");
        };
        for word in words.split(',') {
            let wildcards = match word {
                "" => continue,
                "exclude" => {
                    magic.exclude = true;
                    continue;
                }
                "top" => {
                    magic.top = true;
                    continue;
                }
                "icase" => {
                    magic.icase = true;
                    continue;
                }
                "literal" => Wildcards::Literal,
                "glob" => Wildcards::Glob,
                _ if word == "attr" || word.starts_with("attr:") => {
                    bail!("'{arg}' selects files by their attributes, which isn't supported\n{hint}")
                }
                _ => bail!("'{arg}' has unknown pathspec magic: '{word}'\n{hint}"),
            };
            if magic.wildcards != Wildcards::Any && magic.wildcards != wildcards {
                bail!("'{arg}': 'literal' and 'glob' contradict each other");
            }
            magic.wildcards = wildcards;
        }
        return Ok((magic, path));
    }

    let mut chars = rest.chars();
    loop {
        let path = chars.as_str();
        match chars.next() {
            Some('/') => magic.top = true,
            Some('!' | '^') => magic.exclude = true,
            // This only ends the magic.
            Some(':') => return Ok((magic, chars.as_str())),
            // Git keeps the other symbols for magic to come, except for those that patterns have.
            Some(c) if c.is_ascii_punctuation() && !"*?[]\\$.|+(){}".contains(c) => {
                bail!("'{arg}' has unknown pathspec magic: '{c}'\n{hint}")
            }
            _ => return Ok((magic, path)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: Magic = Magic { exclude: false, top: false, icase: false, wildcards: Wildcards::Any };
    const EXCLUDE: Magic = Magic { exclude: true, ..PLAIN };
    const TOP: Magic = Magic { top: true, ..PLAIN };
    const BOTH: Magic = Magic { exclude: true, top: true, ..PLAIN };

    /// All of this is what `git ls-files` makes of it.
    #[test]
    fn forms() {
        for (arg, magic, path) in [
            ("a", PLAIN, "a"),
            ("./:!a", PLAIN, "./:!a"),
            (":", PLAIN, ""),
            (":a", PLAIN, "a"),
            ("::a", PLAIN, "a"),
            (":::a", PLAIN, ":a"),
            (":*.rs", PLAIN, "*.rs"),
            (":ä", PLAIN, "ä"),
            (":)a", PLAIN, ")a"),
            (":!a", EXCLUDE, "a"),
            (":^a", EXCLUDE, "a"),
            (":!^a", EXCLUDE, "a"),
            (":!:a", EXCLUDE, "a"),
            (":!:!a", EXCLUDE, "!a"),
            (":!../a", EXCLUDE, "../a"),
            (":!", EXCLUDE, ""),
            (":/", TOP, ""),
            (":/a", TOP, "a"),
            (":/:a", TOP, "a"),
            (":/!a", BOTH, "a"),
            (":!/a", BOTH, "a"),
            // The long form doesn't go with the short one.
            (":!(top)a", EXCLUDE, "(top)a"),
            (":/(a)/b", TOP, "(a)/b"),
            (":()a", PLAIN, "a"),
            (":(top)a", TOP, "a"),
            (":(top)!a", TOP, "!a"),
            (":(,top,)a", TOP, "a"),
            (":(exclude)(a)", EXCLUDE, "(a)"),
            (":(top,exclude)a", BOTH, "a"),
            (":(exclude,top)", BOTH, ""),
            (":(icase)a", Magic { icase: true, ..PLAIN }, "a"),
            (":(literal)*", Magic { wildcards: Wildcards::Literal, ..PLAIN }, "*"),
            (":(glob,glob)*", Magic { wildcards: Wildcards::Glob, ..PLAIN }, "*"),
            (":(exclude,glob,icase)*", Magic { icase: true, wildcards: Wildcards::Glob, ..EXCLUDE }, "*"),
        ] {
            assert_eq!(parse(arg).unwrap(), (magic, path), "{arg}");
        }
    }

    #[test]
    fn what_is_wrong_or_not_supported_is_an_error() {
        for (arg, problem) in [
            (":(attr:x)a", "isn't supported"),
            (":(exclude,attr:x=y)a", "isn't supported"),
            (":(attr)a", "isn't supported"),
            (":(bogus)a", "unknown pathspec magic: 'bogus'"),
            (":(TOP)a", "unknown pathspec magic: 'TOP'"),
            (":( top)a", "unknown pathspec magic: ' top'"),
            (":(prefix:0)a", "unknown pathspec magic: 'prefix:0'"),
            (":(a)/b", "unknown pathspec magic: 'a'"),
            (":(top a", "no ')'"),
            (":(literal,glob)a", "contradict"),
            (":(glob,top,literal)a", "contradict"),
            (":-a", "unknown pathspec magic: '-'"),
            (":!-a", "unknown pathspec magic: '-'"),
            (":%a", "unknown pathspec magic: '%'"),
            (":<a", "unknown pathspec magic: '<'"),
            (":_a", "unknown pathspec magic: '_'"),
        ] {
            let err = parse(arg).unwrap_err().to_string();
            assert!(err.starts_with(&format!("'{arg}'")) && err.contains(problem), "{err}");
        }
    }
}
