//! `pull`: fetch, and then merge or rebase.

use anyhow::{Context, Result, bail};
use veyra_core::merge::{FastForward, MergeHead, MergeOptions};
use veyra_core::pick::RebaseOptions;
use veyra_core::refs::shorten;
use veyra_core::{ObjectId, Repo};

use super::plural;
use crate::Ctx;
use crate::cli::{FetchArgs, PullArgs};

/// What to do with the commits that were fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// Move on to them, or refuse.
    MoveOn,
    Rebase,
    /// Merge them. Without a choice here, `merge.ff` says if that may be a fast-forward.
    Merge(Option<FastForward>),
    /// Nobody has said what to do if both sides have new commits.
    Undecided,
}

/// What the options say about it, or the settings.
#[derive(Debug, Clone, Copy, Default)]
struct Said {
    ff: Option<FastForward>,
    rebase: Option<bool>,
}

/// The way that Git goes with these options and settings.
fn pull_way(options: Said, settings: Said) -> Way {
    use FastForward::Only;
    let is_only = settings.ff == Some(Only);
    match (options.ff, options.rebase) {
        (Some(Only), _) => return Way::MoveOn,
        (_, Some(true)) => return Way::Rebase,
        (ff, Some(false)) => return Way::Merge(ff.or(settings.ff.filter(|_| !is_only))),
        (None, None) if is_only => return Way::MoveOn,
        _ => {}
    }
    let ff = options.ff.or(settings.ff);
    match (settings.rebase, ff) {
        (Some(true), _) => Way::Rebase,
        (Some(false), _) => Way::Merge(ff),
        (None, Some(_)) => Way::Merge(ff),
        (None, None) => Way::Undecided,
    }
}

/// What says whether to rebase, and where it says it: an option, or the name of a setting.
struct Rebase {
    value: String,
    from: String,
}

impl Rebase {
    /// Yes or no.
    fn is_wanted(&self) -> Result<bool> {
        let Rebase { value, from } = self;
        match value.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "" | "false" | "no" | "off" | "0" => Ok(false),
            _ if self.is_special() => Ok(true),
            _ => bail!("{from} is '{value}', but only true and false mean something there"),
        }
    }

    /// Whether this stands for a way to rebase that only Git has.
    fn is_special(&self) -> bool {
        ["merges", "m", "interactive", "i"].iter().any(|way| self.value.eq_ignore_ascii_case(way))
    }
}

/// The value of a setting. One without a value is true.
fn setting(repo: &Repo, key: &str) -> Option<String> {
    repo.config_get(key).or_else(|| repo.config_bool(key).map(|value| value.to_string()))
}

/// What `pull.ff` says.
fn ff_setting(repo: &Repo) -> Result<Option<FastForward>> {
    let ff = setting(repo, "pull.ff").map(|value| match value.to_ascii_lowercase().as_str() {
        "only" => Ok(FastForward::Only),
        "true" | "yes" | "on" | "1" => Ok(FastForward::Allow),
        "" | "false" | "no" | "off" | "0" => Ok(FastForward::Never),
        _ => bail!("pull.ff is '{value}', but only true, false and only mean something there"),
    });
    ff.transpose()
}

/// What the settings say about a rebase, for the current `branch`.
fn rebase_setting(repo: &Repo, branch: Option<&str>) -> Option<Rebase> {
    let own = branch.map(|branch| format!("branch.{branch}.rebase"));
    let mut keys = own.into_iter().chain(["pull.rebase".to_owned()]);
    keys.find_map(|key| Some(Rebase { value: setting(repo, &key)?, from: key }))
}

/// The ref here that follows what is going to be pulled, if it is a single branch of a remote with a name.
fn follower(repo: &Repo, args: &PullArgs, branch: Option<&str>) -> Result<Option<String>> {
    let configured = |key: &str| branch.and_then(|branch| repo.config_get(&format!("branch.{branch}.{key}")));
    let Some(refspec) = args.refspecs.first() else {
        let is_upstream = args.remote.is_none() || args.remote == configured("remote");
        return match branch.filter(|_| is_upstream) {
            Some(branch) => repo.upstream_of(branch),
            None => Ok(None),
        };
    };
    let name = refspec.trim_start_matches('+').split(':').next().unwrap_or_default();
    let full = if name.starts_with("refs/") { name.to_owned() } else { format!("refs/heads/{name}") };
    args.remote.as_ref().map_or(Ok(None), |remote| repo.follower_of(remote, &full))
}

pub fn pull(ctx: &Ctx, args: PullArgs) -> Result<()> {
    let repo = ctx.repo()?;
    let branch = repo.head_state()?.branch_short().map(str::to_owned);
    if branch.is_none() && args.refspecs.is_empty() {
        bail!("cannot pull with a detached HEAD\n  hint: say what to pull, e.g. `veyra pull origin main`");
    }
    let ff = match (args.ff, args.no_ff, args.ff_only) {
        (true, ..) => Some(FastForward::Allow),
        (_, true, _) => Some(FastForward::Never),
        (.., true) => Some(FastForward::Only),
        _ => None,
    };
    let option = match (&args.rebase, args.no_rebase) {
        (Some(value), _) => Some(Rebase { value: value.clone(), from: "--rebase".to_owned() }),
        (None, true) => Some(Rebase { value: "false".to_owned(), from: "--no-rebase".to_owned() }),
        (None, false) => None,
    };
    let from_settings = if option.is_none() { rebase_setting(&repo, branch.as_deref()) } else { None };
    let is_wanted = |rebase: &Option<Rebase>| rebase.as_ref().map(Rebase::is_wanted).transpose();
    let way = pull_way(
        Said { ff, rebase: is_wanted(&option)? },
        Said { ff: ff_setting(&repo)?, rebase: is_wanted(&from_settings)? },
    );
    let autostash = match (args.autostash, args.no_autostash) {
        (true, _) => true,
        (_, true) => false,
        _ => {
            let key = if way == Way::Rebase { "rebase.autoStash" } else { "merge.autoStash" };
            repo.config_bool(key).unwrap_or(false)
        }
    };

    // Nothing is fetched if it is clear that nothing can come of it.
    repo.refuse_conflicts("pull")?;
    if way == Way::Rebase || repo.merge_head()?.is_some() {
        repo.refuse_while_stopped("pull")?;
    }
    if way == Way::Rebase && !autostash && repo.has_uncommitted_changes()? {
        bail!(
            "cannot pull with a rebase: you have uncommitted changes, so nothing was fetched\n  \
             hint: commit them, or `veyra pull --rebase --autostash` puts them aside and brings them back"
        );
    }
    let head = repo.head_commit_id()?;
    let follower = follower(&repo, &args, branch.as_deref())?;
    // (The fetch may be what makes the upstream drop commits.)
    let fork_point = match (&follower, head) {
        (Some(name), Some(head)) if way == Way::Rebase => repo.fork_point(name, head)?,
        _ => None,
    };

    let fetch = FetchArgs {
        remote: args.remote.clone(),
        refspecs: args.refspecs.clone(),
        prune: args.prune,
        no_prune: args.no_prune,
        ..Default::default()
    };
    let remote = super::remote::fetch_and_report(ctx, &repo, &fetch)?.remote;
    let mut heads = repo.fetched_to_merge()?;
    let mut what = match &follower {
        Some(name) if args.refspecs.len() < 2 => shorten(name).to_owned(),
        _ => heads.iter().map(|head| head.label.as_str()).collect::<Vec<_>>().join(", "),
    };
    if heads.is_empty() {
        what = by_name(&repo, &args, branch.as_deref(), &remote)?;
        heads = repo.heads_to_merge(std::slice::from_ref(&what))?;
    }
    for head in &mut heads {
        head.label = name_in_conflicts(&repo, &remote, head)?;
    }

    let merge = |ff: Option<FastForward>| {
        let options = MergeOptions { ff, autostash: Some(autostash), ..Default::default() };
        super::branch::merge_heads(ctx, &repo, "pull", &what, &heads, &options, false)
    };
    let ids: Vec<ObjectId> = heads.iter().map(|head| head.id).collect();
    match way {
        Way::MoveOn => {
            if let Some(head) = head {
                refuse_diverged(&repo, head, &ids, &what, branch.as_deref(), "but only a fast-forward was asked for")?;
            }
            merge(Some(FastForward::Only))
        }
        Way::Merge(ff) => merge(ff),
        Way::Rebase => {
            let [theirs] = ids[..] else {
                bail!("can't rebase onto several branches at once\n  hint: `--no-rebase` merges them");
            };
            // Without commits of one's own there is nothing to replay.
            let is_behind = head.map_or(Ok(true), |head| repo.is_ancestor(head, theirs))?;
            if is_behind {
                return merge(Some(FastForward::Allow));
            }
            if let Some(Rebase { value, from }) = option.or(from_settings).filter(Rebase::is_special) {
                if head.map_or(Ok(false), |head| repo.is_ancestor(theirs, head))? {
                    return merge(Some(FastForward::Allow));
                }
                bail!(
                    "{from} is '{value}', and Veyra can't rebase in that way yet. The new commits of {what} were fetched, but \
                     nothing else is done yet\n  \
                     hint: `--rebase=true` leaves merges out, and `--no-rebase` merges; `git pull` can do it"
                );
            }
            let options = RebaseOptions { fork_point, autostash, ..Default::default() };
            super::sequence::start_rebase(ctx, &repo, &what, theirs, options)
        }
        Way::Undecided => {
            if let Some(head) = head {
                refuse_diverged(&repo, head, &ids, &what, branch.as_deref(), "but nothing is merged yet: say how")?;
            }
            merge(None)
        }
    }
}

/// What to pull if the fetch didn't say it: the branch of the same name there.
fn by_name(repo: &Repo, args: &PullArgs, branch: Option<&str>, remote: &str) -> Result<String> {
    let branch = branch.filter(|_| args.refspecs.is_empty()).context("nothing was fetched that could be merged")?;
    let upstream = repo.config_get(&format!("branch.{branch}.merge"));
    let full = upstream.unwrap_or_else(|| format!("refs/heads/{branch}"));
    let follower = repo.follower_of(remote, &full)?;
    match follower.filter(|name| repo.ref_target(name).is_ok_and(|target| target.is_some())) {
        Some(name) => Ok(shorten(&name).to_owned()),
        None => bail!(
            "there is no '{}' at '{remote}', so there is nothing to merge\n  \
             hint: `veyra pull {remote} <branch>` says which branch to take, and `veyra push -u` makes this one there",
            shorten(&full)
        ),
    }
}

/// What conflicts call the other side: the ref here that follows it, if there is one, or else the commit, as in Git. Its name
/// there would often be that of the branch that is checked out.
fn name_in_conflicts(repo: &Repo, remote: &str, head: &MergeHead) -> Result<String> {
    let follower = repo.follower_of(remote, &format!("refs/heads/{}", head.label))?;
    let is_there = |name: &String| repo.ref_target(name).is_ok_and(|target| target == Some(head.id));
    Ok(follower.filter(is_there).map_or_else(|| head.id.to_string(), |name| shorten(&name).to_owned()))
}

/// Fail if both sides have new commits. Before Veyra 1.4, they were merged, but whether they should be is a matter of
/// taste, and hard to change once it is pushed.
fn refuse_diverged(
    repo: &Repo,
    head: ObjectId,
    theirs: &[ObjectId],
    what: &str,
    branch: Option<&str>,
    why: &str,
) -> Result<()> {
    let mut there = 0;
    for id in theirs {
        let (ahead, behind) = repo.ahead_behind(head, *id)?;
        if behind == 0 || (ahead == 0 && theirs.len() == 1) {
            continue;
        }
        there += behind;
    }
    if there == 0 {
        return Ok(());
    }
    // (Whatever is chosen, it can't begin now.)
    repo.refuse_while_stopped("pull")?;
    let here = repo.ahead_behind(head, theirs[0])?.0;
    bail!(
        "{} has {} that {what} doesn't have, and {what} has {}. They were fetched, {why}\n  \
         hint: `veyra pull --rebase` puts yours on top of theirs, and `veyra pull --no-rebase` merges them\n  \
         hint: `veyra config pull.rebase true` (or `false`) makes that the rule",
        branch.map_or_else(|| "HEAD".to_owned(), |branch| format!("'{branch}'")),
        plural(here, "commit"),
        plural(there, "new commit"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use FastForward::{Allow, Never, Only};

    #[test]
    fn the_first_rule_decides() {
        let said = |ff: Option<FastForward>, rebase: Option<bool>| Said { ff, rebase };
        let none = said(None, None);
        let (yes, no) = (Some(true), Some(false));
        for (options, settings, way) in [
            // `--ff-only` counts before anything else.
            (said(Some(Only), yes), none, Way::MoveOn),
            (said(Some(Only), no), said(Some(Never), yes), Way::MoveOn),
            // Then `--rebase` and `--no-rebase`, also if `pull.ff` is `only`.
            (said(None, yes), said(Some(Only), no), Way::Rebase),
            (said(Some(Never), yes), none, Way::Rebase),
            (said(None, no), said(Some(Only), yes), Way::Merge(None)),
            (said(None, no), said(Some(Never), yes), Way::Merge(Some(Never))),
            (said(Some(Allow), no), said(Some(Never), yes), Way::Merge(Some(Allow))),
            // Then `pull.ff=only`, unless an option says something else.
            (none, said(Some(Only), yes), Way::MoveOn),
            (none, said(Some(Only), None), Way::MoveOn),
            (said(Some(Allow), None), said(Some(Only), yes), Way::Rebase),
            (said(Some(Never), None), said(Some(Only), None), Way::Merge(Some(Never))),
            // Then `pull.rebase`.
            (said(Some(Never), None), said(None, yes), Way::Rebase),
            (none, said(Some(Never), yes), Way::Rebase),
            (none, said(None, no), Way::Merge(None)),
            (said(Some(Never), None), said(Some(Allow), no), Way::Merge(Some(Never))),
            // Then any choice about fast-forwards.
            (said(Some(Allow), None), none, Way::Merge(Some(Allow))),
            (none, said(Some(Never), None), Way::Merge(Some(Never))),
            (none, none, Way::Undecided),
        ] {
            assert_eq!(pull_way(options, settings), way, "{options:?}, {settings:?}");
        }
    }

    #[test]
    fn values_that_mean_nothing_are_refused() {
        let rebase = |value: &str| Rebase { value: value.to_owned(), from: "pull.rebase".to_owned() };
        for (value, expected) in [("true", true), ("YES", true), ("1", true), ("", false), ("off", false)] {
            assert_eq!(rebase(value).is_wanted().unwrap(), expected, "{value}");
            assert!(!rebase(value).is_special(), "{value}");
        }
        for value in ["merges", "Interactive", "i"] {
            assert!(rebase(value).is_wanted().unwrap() && rebase(value).is_special(), "{value}");
        }
        for value in ["xyz", "2"] {
            let said = rebase(value).is_wanted().unwrap_err().to_string();
            assert!(said.contains("pull.rebase") && said.contains(value), "{said}");
        }
    }
}
