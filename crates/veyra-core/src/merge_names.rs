//! What a merge is called if nobody says so, such as `Merge branch 'side' of ../o into feature`.

use anyhow::Result;
use gix::ObjectId;
use gix::bstr::ByteSlice;

use crate::fetched::FetchedHead;
use crate::refs::{branch_full_name, shorten};
use crate::sparse::wildmatch;
use crate::{HeadState, Repo};

/// The kinds of things to merge, in the order in which they are named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// HEAD of another repository.
    Head,
    Branch,
    RemoteBranch,
    Tag,
    Commit,
}

/// Something to merge, as the message names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Source {
    kind: Kind,
    /// Its name as it was typed, in quotes.
    name: String,
    /// The repository that it is from: `.` is this one. What is from the same one is named together, and `None` alone.
    from: Option<String>,
    /// What an annotated tag says.
    message: Option<String>,
}

/// A commit to merge, for [`Repo::merge_with`].
#[derive(Debug, Clone)]
pub struct MergeHead {
    pub id: ObjectId,
    /// What conflicts call it.
    pub label: String,
    source: Source,
    /// Is it named even if everything in it is here already?
    is_always_named: bool,
    /// Is it an annotated tag that isn't here under its own name? Then it gets a merge commit, whose message keeps what
    /// the tag says.
    pub(crate) keeps_tag: bool,
}

impl Source {
    fn new(kind: Kind, name: &str, from: Option<&str>) -> Source {
        Source { kind, name: name.to_owned(), from: from.map(str::to_owned), message: None }
    }

    /// From a description in `FETCH_HEAD`: `branch 'main' of ../o`.
    fn fetched(description: &str) -> Source {
        let kinds = [
            ("branch '", Kind::Branch),
            ("remote-tracking branch '", Kind::RemoteBranch),
            ("tag '", Kind::Tag),
            ("'", Kind::Commit),
        ];
        for (start, kind) in kinds {
            let Some(rest) = description.strip_prefix(start) else { continue };
            if let Some((name, url)) = rest.split_once("' of ") {
                return Source::new(kind, &format!("'{name}'"), Some(url));
            }
            if let Some(name) = rest.strip_suffix('\'') {
                return Source::new(kind, &format!("'{name}'"), None);
            }
        }
        Source::new(Kind::Head, "HEAD", Some(description))
    }

    /// ` of <url>`, unless it is from here.
    fn origin(&self) -> String {
        self.from.as_ref().filter(|from| *from != ".").map(|from| format!(" of {from}")).unwrap_or_default()
    }
}

/// `Merge branches 'a' and 'b', tag 'v1' of ../o; commit 'x'`: one part for each repository, in the order in which they come.
fn title(sources: &[&Source]) -> String {
    let mut places: Vec<Vec<&Source>> = Vec::new();
    for source in sources {
        match places.iter_mut().find(|place| source.from.is_some() && place[0].from == source.from) {
            Some(place) => place.push(source),
            None => places.push(vec![source]),
        }
    }
    let of_place = |mut place: Vec<&Source>| -> String {
        if let ([one], Some(url)) = (&place[..], &place[0].from)
            && one.kind == Kind::Head
        {
            return url.clone();
        }
        place.sort_by_key(|source| source.kind);
        let of_kind = |same: &[&Source]| -> String {
            let (one, many) = match same[0].kind {
                Kind::Head => return "HEAD".into(),
                Kind::Branch => ("branch", "branches"),
                Kind::RemoteBranch => ("remote-tracking branch", "remote-tracking branches"),
                Kind::Tag => ("tag", "tags"),
                Kind::Commit => ("commit", "commits"),
            };
            let names: Vec<&str> = same.iter().map(|source| &source.name[..]).collect();
            match &names[..] {
                [rest @ .., last] if !rest.is_empty() => format!("{many} {} and {last}", rest.join(", ")),
                _ => format!("{one} {}", names[0]),
            }
        };
        let kinds: Vec<String> = place.chunk_by(|a, b| a.kind == b.kind).map(of_kind).collect();
        kinds.join(", ") + &place[0].origin()
    };
    format!("Merge {}", places.into_iter().map(of_place).collect::<Vec<_>>().join("; "))
}

/// The message of a merge into `branch`, if that is to be named. `comment` marks which tag says what, if several say something.
fn message(sources: &[&Source], branch: Option<&str>, comment: &str) -> String {
    let mut message = title(sources);
    if let Some(branch) = branch {
        message += &format!(" into {branch}");
    }
    message.push('\n');
    let tags: Vec<(&&Source, &str)> =
        sources.iter().filter_map(|source| Some((source, source.message.as_deref()?))).collect();
    for (tag, text) in &tags {
        message.push('\n');
        if tags.len() > 1 {
            message += &format!("{comment} tag {}{}\n", tag.name, tag.origin());
        }
        message += text;
    }
    message
}

/// The branch that `name` counts from, if it is one like `side~2`, `side~` or `side^^`, and whether that leaves a part of it out.
fn part_of_branch(name: &str) -> Option<(&str, bool)> {
    let bare = name.trim_end_matches('^');
    if bare.len() < name.len() {
        return Some((bare, true));
    }
    let (bare, count) = name.rsplit_once('~')?;
    let is_early = count.is_empty() || count.bytes().any(|digit| digit != b'0');
    count.bytes().all(|c| c.is_ascii_digit()).then_some((bare, is_early))
}

impl MergeHead {
    /// The tip `id` of the branch `name`.
    pub fn branch(id: ObjectId, name: &str) -> MergeHead {
        let source = Source::new(Kind::Branch, &format!("'{name}'"), Some("."));
        MergeHead { id, label: name.to_owned(), source, is_always_named: false, keeps_tag: false }
    }
}

impl Repo {
    /// The commits that these names stand for. `FETCH_HEAD` alone is everything that was fetched to be merged, which may be
    /// nothing.
    pub fn heads_to_merge(&self, names: &[String]) -> Result<Vec<MergeHead>> {
        if names == ["FETCH_HEAD"] && self.git_dir().join("FETCH_HEAD").is_file() {
            return self.fetched_to_merge();
        }
        names.iter().map(|name| self.head_to_merge(name)).collect()
    }

    /// What the last fetch brought to be merged.
    pub fn fetched_to_merge(&self) -> Result<Vec<MergeHead>> {
        let head = |head: FetchedHead| -> Result<MergeHead> {
            let mut source = Source::fetched(&head.description);
            let label = match source.kind {
                Kind::Head => source.from.clone().unwrap_or_default(),
                _ => source.name.trim_matches('\'').to_owned(),
            };
            let keeps_tag = self.read_tag(head.id, &mut source)?;
            Ok(MergeHead { id: self.peel_to_commit(head.id)?, label, source, is_always_named: true, keeps_tag })
        };
        self.fetched_heads()?.into_iter().filter(|head| head.for_merge).map(head).collect()
    }

    fn head_to_merge(&self, typed: &str) -> Result<MergeHead> {
        let id = self.rev_parse_commit(typed)?;
        let object = self.rev_parse(typed)?;
        let name = self.without_shorthand(typed);
        let named = |kind: Kind| Source::new(kind, &format!("'{name}'"), Some("."));
        let found = self.git.try_find_reference(&*name).ok().flatten().map(|found| found.name().as_bstr().to_string());
        let mut source = match found.as_deref() {
            Some(full) if full.starts_with("refs/heads/") => named(Kind::Branch),
            Some(full) if full.starts_with("refs/remotes/") => named(Kind::RemoteBranch),
            Some(full) if full.starts_with("refs/tags/") => named(Kind::Tag),
            _ if self.git.find_header(object)?.kind() == gix::object::Kind::Tag => named(Kind::Tag),
            _ => {
                let is_branch = |bare: &str| {
                    branch_full_name(bare).is_ok_and(|full| self.ref_target(&full).is_ok_and(|tip| tip.is_some()))
                };
                match part_of_branch(&name).filter(|(bare, _)| is_branch(bare)) {
                    Some((bare, is_early)) => {
                        let part = if is_early { " (early part)" } else { "" };
                        Source::new(Kind::Branch, &format!("'{bare}'{part}"), Some("."))
                    }
                    None => Source::new(Kind::Commit, &format!("'{name}'"), None),
                }
            }
        };
        let keeps_tag = self.read_tag(object, &mut source)?;
        Ok(MergeHead { id, label: typed.to_owned(), source, is_always_named: false, keeps_tag })
    }

    /// If `object` is an annotated tag, note what it says. True if the tag isn't here under its own name.
    fn read_tag(&self, object: ObjectId, source: &mut Source) -> Result<bool> {
        let object = self.git.find_object(object)?;
        if object.kind != gix::object::Kind::Tag {
            return Ok(false);
        }
        let id = object.id;
        let tag = object.try_into_tag()?;
        let tag = tag.decode()?;
        let mut message = tag.message.to_str_lossy().into_owned();
        if !message.is_empty() {
            if !message.ends_with('\n') {
                message.push('\n');
            }
            source.message = Some(message);
        }
        let here = self.ref_target(&format!("refs/tags/{}", tag.name)).ok().flatten();
        Ok(here != Some(id))
    }

    /// `typed` with the name of the branch that `@{-1}` or `@{upstream}` stands for.
    fn without_shorthand(&self, typed: &str) -> String {
        let expanded = || -> Option<String> {
            if let Some((count, rest)) = typed.strip_prefix("@{-").and_then(|rest| rest.split_once('}')) {
                let prior = self.git.head().ok()?.prior_checked_out_branches().ok()??;
                let nth = prior.len().checked_sub(count.parse().ok().filter(|n| *n > 0)?)?;
                let name = prior[nth].0.to_str().ok()?;
                self.ref_target(&branch_full_name(name).ok()?).ok()??;
                return Some(format!("{name}{rest}"));
            }
            let lower = typed.to_ascii_lowercase();
            let bare = ["@{u}", "@{upstream}"].iter().find_map(|end| lower.strip_suffix(end))?;
            let head = self.head_state().ok()?;
            let branch = match &typed[..bare.len()] {
                "" | "HEAD" => head.branch_short()?,
                name => name,
            };
            Some(shorten(&self.upstream_of(branch).ok()??).to_owned())
        };
        expanded().unwrap_or_else(|| typed.to_owned())
    }

    /// The message for a merge of `heads`, of which only those in `merged` have something that isn't here yet.
    pub(crate) fn merge_message_for(&self, heads: &[MergeHead], merged: &[usize]) -> Result<String> {
        let sources: Vec<&Source> = heads
            .iter()
            .enumerate()
            .filter(|(i, head)| head.is_always_named || merged.contains(i))
            .map(|(_, head)| &head.source)
            .collect();
        let branch = match self.head_state()? {
            HeadState::Branch { name, .. } => shorten(&name.to_str_lossy()).to_owned(),
            HeadState::Detached(_) => "HEAD".to_owned(),
        };
        let has_many_texts = sources.iter().filter(|source| source.message.is_some()).count() > 1;
        let comment = if has_many_texts { self.comment_string()?.fixed().to_owned() } else { String::new() };
        let is_hidden = is_hidden(&branch, &self.config_strings("merge.suppressDest"));
        Ok(message(&sources, (!is_hidden).then_some(&*branch), &comment))
    }
}

/// Do the values of `merge.suppressDest` say that messages don't name `branch`? An empty one takes back those before it.
fn is_hidden(branch: &str, setting: &[String]) -> bool {
    if setting.is_empty() {
        return matches!(branch, "main" | "master");
    }
    let from = setting.iter().rposition(|pattern| pattern.is_empty()).map_or(0, |last| last + 1);
    setting[from..].iter().any(|pattern| wildmatch(pattern.as_bytes(), branch.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The titles that Git gives to what `FETCH_HEAD` says (recorded with 2.52).
    #[test]
    fn titles_are_those_of_git() {
        for (fetched, expected) in [
            (&["branch 'side' of ../o"][..], "branch 'side' of ../o"),
            (&["branch 'side' of ../o", "branch 'third' of ../o"], "branches 'side' and 'third' of ../o"),
            (&["branch 'a' of .", "branch 'b' of .", "branch 'c' of ."], "branches 'a', 'b' and 'c'"),
            (&["branch 'side' of ../o", "branch 'third' of ../p"], "branch 'side' of ../o; branch 'third' of ../p"),
            (&["branch 'side'", "branch 'third' of ../p"], "branch 'side'; branch 'third' of ../p"),
            (&["tag 'v1' of ../o", "branch 'third' of ../o"], "branch 'third', tag 'v1' of ../o"),
            (&["../o"], "../o"),
            (&["../o", "branch 'third' of ../o"], "HEAD, branch 'third' of ../o"),
            (&["'refs/pull/1/head' of ../o"], "commit 'refs/pull/1/head' of ../o"),
            (&["'refs/x' of ../o", "branch 'side' of ../o"], "branch 'side', commit 'refs/x' of ../o"),
            (&["'refs/x' of ../o", "'refs/y' of ../o"], "commits 'refs/x' and 'refs/y' of ../o"),
            (&["branch 'side' of ."], "branch 'side'"),
            (&["remote-tracking branch 'z/y' of ../o"], "remote-tracking branch 'z/y' of ../o"),
            (
                &["branch 'a' of ../o", "tag 'light' of ../o", "remote-tracking branch 'r/y' of ../o"],
                "branch 'a', remote-tracking branch 'r/y', tag 'light' of ../o",
            ),
            (&["branch 'a'", "branch 'b'", "branch 'c'"], "branch 'a'; branch 'b'; branch 'c'"),
            (&["branch 'side' of https://example.com/x of y"], "branch 'side' of https://example.com/x of y"),
        ] {
            let sources: Vec<Source> = fetched.iter().map(|description| Source::fetched(description)).collect();
            assert_eq!(title(&sources.iter().collect::<Vec<_>>()), format!("Merge {expected}"), "{fetched:?}");
        }
        // From the command line, commits stand alone.
        let (side, x) = (Source::fetched("branch 'side' of ."), Source::fetched("branch 'x' of ."));
        let third = Source::new(Kind::Commit, "'third^0'", None);
        assert_eq!(title(&[&side, &third, &x]), "Merge branches 'side' and 'x'; commit 'third^0'");
        assert_eq!(title(&[&third, &side]), "Merge commit 'third^0'; branch 'side'");
    }

    #[test]
    fn messages_say_what_tags_say() {
        let tag =
            |description: &str, message: &str| Source { message: Some(message.into()), ..Source::fetched(description) };
        let (v1, v3) = (tag("tag 'v1' of ../o", "The first\n"), tag("tag 'v3' of ../o", "The third\n\nwith more\n"));
        let side = Source::fetched("branch 'side' of ../o");
        assert_eq!(message(&[&v1], None, ""), "Merge tag 'v1' of ../o\n\nThe first\n");
        assert_eq!(
            message(&[&v1, &side], Some("feature"), ""),
            "Merge branch 'side', tag 'v1' of ../o into feature\n\nThe first\n"
        );
        assert_eq!(
            message(&[&v1, &v3], None, ";"),
            "Merge tags 'v1' and 'v3' of ../o\n\n; tag 'v1' of ../o\nThe first\n\n; tag 'v3' of ../o\nThe third\n\nwith more\n"
        );
    }

    #[test]
    fn a_part_of_a_branch_is_known_by_its_name() {
        for (name, expected) in [
            ("side~0", Some(("side", false))),
            ("side~00", Some(("side", false))),
            ("side~1", Some(("side", true))),
            ("side~01", Some(("side", true))),
            ("side~", Some(("side", true))),
            ("side^", Some(("side", true))),
            ("side^^", Some(("side", true))),
            // These aren't names of branches.
            ("side~1~1", Some(("side~1", true))),
            ("side~~", Some(("side~", true))),
            ("side~1^", Some(("side~1", true))),
            ("side", None),
            ("side^0", None),
            ("side^1", None),
            ("side^{commit}", None),
            ("side@{0}", None),
        ] {
            assert_eq!(part_of_branch(name), expected, "{name}");
        }
    }

    #[test]
    fn some_branches_are_not_named() {
        for (setting, branch, expected) in [
            (&[][..], "main", true),
            (&[], "master", true),
            (&[], "trunk", false),
            (&["x"], "main", false),
            (&["x", "main"], "main", true),
            (&["main", ""], "main", false),
            (&["", "main"], "main", true),
            (&["feat*"], "feat/one", false),
            (&["feat/*"], "feat/one", true),
            (&["feat/*"], "feat/one/two", false),
            (&["feat/**"], "feat/one/two", true),
            (&["**"], "feat/one", true),
            (&["*"], "feat/one", false),
            (&["f?at"], "feat", true),
            (&["[a-f]eat"], "feat", true),
            (&["FEAT"], "feat", false),
            (&["HEAD"], "HEAD", true),
        ] {
            let setting: Vec<String> = setting.iter().map(|value| value.to_string()).collect();
            assert_eq!(is_hidden(branch, &setting), expected, "{setting:?}, {branch}");
        }
    }
}
