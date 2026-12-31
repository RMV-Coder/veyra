//! Reading and writing Git configuration. Veyra's own settings live under `veyra.*`
//! in the same files, so `git config` and `veyra config` are interchangeable.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use gix::bstr::ByteSlice;

use crate::Repo;

/// Which configuration file to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// `.git/config`
    Local,
    /// `~/.gitconfig` (or `$XDG_CONFIG_HOME/git/config` if that is what exists)
    Global,
}

/// A parsed `section[.subsection].name` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub section: String,
    pub subsection: Option<String>,
    pub name: String,
}

impl Key {
    pub fn parse(key: &str) -> Result<Key> {
        let first = key.find('.').ok_or_else(|| anyhow!("invalid key '{key}': expected section.name"))?;
        let last = key.rfind('.').expect("found one");
        let section = &key[..first];
        let name = &key[last + 1..];
        let valid_ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid_ident(section) || !valid_ident(name) || !name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        {
            bail!("invalid key '{key}'");
        }
        let subsection = (first != last).then(|| key[first + 1..last].to_owned());
        Ok(Key { section: section.to_ascii_lowercase(), subsection, name: name.to_owned() })
    }

    pub fn full(&self) -> String {
        match &self.subsection {
            Some(sub) => format!("{}.{}.{}", self.section, sub, self.name),
            None => format!("{}.{}", self.section, self.name),
        }
    }
}

/// The path of the global configuration file.
pub fn global_config_path() -> Result<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".config")))
        .map(|d| d.join("git").join("config"));
    let home = home_dir().map(|h| h.join(".gitconfig"));
    match (home, xdg) {
        (Some(home), _) if home.exists() => Ok(home),
        (_, Some(xdg)) if xdg.exists() => Ok(xdg),
        (Some(home), _) => Ok(home),
        (None, Some(xdg)) => Ok(xdg),
        (None, None) => bail!("could not determine the home directory for --global"),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

/// Set `key = value` in the given file, creating the file if needed.
pub fn set_in_file(path: &std::path::Path, key: &str, value: &str) -> Result<()> {
    let key = Key::parse(key)?;
    let mut file = load_file(path)?;
    let mut section = file
        .section_mut_or_create_new(&key.section, key.subsection.as_deref().map(|s| s.as_bytes().as_bstr()))
        .with_context(|| format!("invalid section in key {}", key.full()))?;
    section.set(key.name.as_str(), value.as_bytes().as_bstr())?;
    write_file(path, &file)
}

/// Remove `key` from the given file. Returns whether it existed.
pub fn unset_in_file(path: &std::path::Path, key: &str) -> Result<bool> {
    let key = Key::parse(key)?;
    let mut file = load_file(path)?;
    let removed = match file.section_mut(&key.section, key.subsection.as_deref().map(|s| s.as_bytes().as_bstr())) {
        Ok(mut section) => section.remove(&key.name).is_some(),
        Err(_) => false,
    };
    if removed {
        write_file(path, &file)?;
    }
    Ok(removed)
}

/// Remove a whole section (e.g. `remote "origin"`), also if it is there several times. Returns whether it existed.
pub fn remove_section_in_file(path: &std::path::Path, section: &str, subsection: Option<&str>) -> Result<bool> {
    Ok(take_section_in_file(path, section, subsection)?.is_some())
}

/// [`remove_section_in_file`], which returns the text that was there.
pub fn take_section_in_file(path: &std::path::Path, section: &str, subsection: Option<&str>) -> Result<Option<String>> {
    let mut file = load_file(path)?;
    let subsection = subsection.map(|s| s.as_bytes().as_bstr());
    let mut removed = Vec::new();
    while let Some(section) = file.remove_section(section, subsection) {
        removed.push(section.to_ref().to_bstring().to_str_lossy().into_owned()); // (The last one comes first.)
    }
    if removed.is_empty() {
        return Ok(None);
    }
    write_file(path, &file)?;
    removed.reverse();
    Ok(Some(removed.concat()))
}

/// Add the text of sections at the end of a file.
pub fn append_in_file(path: &std::path::Path, sections: &str) -> Result<()> {
    let mut text = load_file(path)?.to_bstring();
    if !text.is_empty() && !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(sections.as_bytes());
    let meta = gix::config::file::Metadata::from(gix::config::Source::Local).at(path);
    let file = gix::config::File::from_bytes_owned(&mut text.into(), meta, Default::default())
        .with_context(|| format!("could not add to {}", path.display()))?;
    write_file(path, &file)
}

/// Rename `[<section> "<old>"]` to `[<section> "<new>"]`, with everything in it. Returns whether it existed.
pub fn rename_subsection_in_file(path: &std::path::Path, section: &str, old: &str, new: &str) -> Result<bool> {
    let mut file = load_file(path)?;
    let renamed = file.rename_section(section, old, section, new).is_ok();
    if renamed {
        write_file(path, &file)?;
    }
    Ok(renamed)
}

/// All `key=value` pairs in a file, in file order.
pub fn list_file(path: &std::path::Path) -> Result<Vec<(String, String)>> {
    let file = load_file(path)?;
    let mut out = Vec::new();
    for section in file.sections() {
        let header = section.header();
        let prefix = match header.subsection_name() {
            Some(sub) => format!("{}.{}", header.name().to_str_lossy().to_ascii_lowercase(), sub.to_str_lossy()),
            None => header.name().to_str_lossy().to_ascii_lowercase(),
        };
        let body = section.body();
        for name in body.value_names() {
            for value in body.values(&name) {
                out.push((format!("{prefix}.{}", name.to_ascii_lowercase()), value.to_str_lossy().into_owned()));
            }
        }
    }
    Ok(out)
}

fn load_file(path: &std::path::Path) -> Result<gix::config::File> {
    let meta = gix::config::file::Metadata::from(gix::config::Source::Local).at(path);
    if path.exists() {
        let bytes = std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
        gix::config::File::from_bytes_owned(&mut bytes.clone(), meta, Default::default())
            .with_context(|| format!("could not parse {}", path.display()))
    } else {
        Ok(gix::config::File::new(meta))
    }
}

fn write_file(path: &std::path::Path, file: &gix::config::File) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut lock = gix::lock::File::acquire_to_update_resource(
        path,
        gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(2)),
        None,
        0,
    )
    .with_context(|| format!("could not lock {}", path.display()))?;
    file.write_to(&mut lock)?;
    lock.commit().map_err(|e| anyhow!("could not write {}: {}", path.display(), e.error))?;
    Ok(())
}

impl Repo {
    /// The effective (merged) value of `key`, as Git would resolve it.
    pub fn config_get(&self, key: &str) -> Option<String> {
        self.git.config_snapshot().string(key).map(|v| v.to_str_lossy().into_owned())
    }

    /// Effective boolean value of `key`.
    pub fn config_bool(&self, key: &str) -> Option<bool> {
        self.git.config_snapshot().boolean(key)
    }

    /// Effective integer value of `key` (supports `k`, `m`, `g` suffixes).
    pub fn config_int(&self, key: &str) -> Option<i64> {
        self.git.config_snapshot().integer(key)
    }

    /// All effective values of a multi-valued key.
    pub fn config_strings(&self, key: &str) -> Vec<String> {
        self.git
            .config_snapshot()
            .strings(key)
            .unwrap_or_default()
            .into_iter()
            .map(|v| v.to_str_lossy().into_owned())
            .collect()
    }

    /// What marks a comment line in messages here: `core.commentChar` or `core.commentString`,
    /// whichever is set last in config order (Git treats the two keys as one setting), else `#`.
    pub fn comment_string(&self) -> Result<crate::commit::CommentString> {
        let snapshot = self.git.config_snapshot();
        let mut last: Option<(String, String)> = None;
        for section in snapshot.plumbing().sections_by_name("core").into_iter().flatten() {
            if section.header().subsection_name().is_some() {
                continue;
            }
            let body = section.body();
            // `values()` returns a key's values in order; count occurrences to pair each name
            // with its own value while walking the names in file order.
            let mut seen = std::collections::HashMap::<String, usize>::new();
            for name in body.value_names() {
                let lower = name.to_ascii_lowercase();
                let n = seen.entry(lower.clone()).or_default();
                let index = *n;
                *n += 1;
                let key = match lower.as_str() {
                    "commentchar" => "core.commentChar",
                    "commentstring" => "core.commentString",
                    _ => continue,
                };
                let value = body.values(&lower).get(index).map(|v| v.to_str_lossy().into_owned()).unwrap_or_default();
                last = Some((key.to_owned(), value));
            }
        }
        match last {
            Some((key, value)) => crate::commit::CommentString::from_config(&key, &value),
            None => Ok(crate::commit::CommentString::default()),
        }
    }

    /// Path of the config file for `scope`.
    pub fn config_path(&self, scope: Scope) -> Result<PathBuf> {
        Ok(match scope {
            Scope::Local => self.common_dir().join("config"),
            Scope::Global => global_config_path()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_parse_with_and_without_subsections() {
        assert_eq!(
            Key::parse("user.name").unwrap(),
            Key { section: "user".into(), subsection: None, name: "name".into() }
        );
        assert_eq!(
            Key::parse("remote.my.origin.url").unwrap(),
            Key { section: "remote".into(), subsection: Some("my.origin".into()), name: "url".into() }
        );
        assert!(Key::parse("nodot").is_err());
        assert!(Key::parse("user.").is_err());
        assert!(Key::parse(".name").is_err());
    }

    #[test]
    fn set_list_unset_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        set_in_file(&path, "user.name", "Ada").unwrap();
        set_in_file(&path, "veyra.checkpoint.auto", "true").unwrap();
        set_in_file(&path, "user.name", "Grace").unwrap();
        let all = list_file(&path).unwrap();
        assert_eq!(all, vec![("user.name".into(), "Grace".into()), ("veyra.checkpoint.auto".into(), "true".into())]);
        assert!(unset_in_file(&path, "user.name").unwrap());
        assert!(!unset_in_file(&path, "user.name").unwrap());
    }

    #[test]
    fn a_renamed_section_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let old = concat!(
            "[branch \"old\"]\n\tremote = origin\n\tmerge = refs/heads/a\n\tmerge = refs/heads/b\n",
            "\t# A note\n\tdescription = \"two words\"\n",
            "[branch \"other\"]\n\tremote = fork\n[branch \"old\"]\n\trebase = true\n",
        );
        std::fs::write(&path, old).unwrap();
        assert!(!rename_subsection_in_file(&path, "branch", "nosuch", "new").unwrap());
        assert!(!remove_section_in_file(&path, "branch", Some("nosuch")).unwrap());
        assert!(rename_subsection_in_file(&path, "branch", "old", "new").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old.replace("\"old\"", "\"new\""));
        let taken = take_section_in_file(&path, "branch", Some("new")).unwrap().unwrap();
        let rest = "[branch \"other\"]\n\tremote = fork\n";
        assert_eq!(std::fs::read_to_string(&path).unwrap(), rest);
        append_in_file(&path, &taken).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{rest}{taken}"));
        assert_eq!(taken.len() + rest.len(), old.len());
    }
}
