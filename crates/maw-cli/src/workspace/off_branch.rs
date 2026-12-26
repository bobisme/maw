//! Commits of a merge target that its branch does not have (bn-1ltm7).
//!
//! The target of a merge is normally on its branch. If HEAD is detached, or on
//! another branch, somebody can have committed there. maw brings the target to
//! its branch when it is done, and those commits were then on no ref: only the
//! reflog had them, and their changes looked like uncommitted ones.
//!
//! So whatever is about to move the HEAD of a target asks here first, before
//! anything has moved, and refuses ([`refuse`]). Where it is too late for that,
//! the commits are pinned ([`pin`]).

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use maw_git::{GitOid, GitRepo as _, GixRepo};

use super::merge::shell_quote_path;

/// How many commits a message names.
const NAMED: usize = 5;

/// Where HEAD of a worktree is.
pub struct Head {
    pub commit: GitOid,
    /// `None`: detached.
    pub branch: Option<String>,
}

/// Commits that HEAD has and the branch does not.
pub struct OffBranch {
    head: Head,
    /// Id and subject, newest first.
    commits: Vec<(GitOid, String)>,
}

/// `None` if there is no commit yet.
///
/// # Errors
///
/// Returns an error if HEAD cannot be read. It must not be moved then.
pub fn head(ws_path: &Path) -> Result<Option<Head>> {
    let read = || -> Result<Option<Head>, maw_git::GitError> {
        let repo = GixRepo::open(ws_path)?;
        let branch = repo.init_head_branch()?;
        let commit = repo.rev_parse_opt("HEAD")?;
        Ok(commit.map(|commit| Head { commit, branch }))
    };
    read().map_err(|e| anyhow!("cannot read HEAD of {}: {e}", ws_path.display()))
}

/// The commits that HEAD of `ws_path` has and `tip` does not.
///
/// # Errors
///
/// Returns an error if that cannot be told. HEAD must not be moved then.
pub fn find(ws_path: &Path, tip: &str) -> Result<Option<OffBranch>> {
    let Some(head) = head(ws_path)? else {
        return Ok(None);
    };
    let commits = commits_beyond(ws_path, head.commit, tip).map_err(|e| {
        anyhow!(
            "cannot tell whether {} has commits that are not on its branch: {e:#}",
            ws_path.display()
        )
    })?;
    Ok((!commits.is_empty()).then_some(OffBranch { head, commits }))
}

/// Id and subject of the commits that `commit` has and `tip` does not, newest
/// first.
fn commits_beyond(repo: &Path, commit: GitOid, tip: &str) -> Result<Vec<(GitOid, String)>> {
    let repo = GixRepo::open(repo)?;
    let tip: GitOid = tip.parse().map_err(|e| anyhow!("{tip}: {e}"))?;
    if repo.is_ancestor(commit, tip)? {
        return Ok(Vec::new());
    }
    repo.walk_commits(tip, commit, false)?
        .into_iter()
        .map(|oid| {
            let message = repo.read_commit(oid)?.message;
            let subject = message.lines().next().unwrap_or_default();
            Ok((oid, subject.chars().filter(|c| !c.is_control()).collect()))
        })
        .collect()
}

/// Commits that a workspace started from and that a merge of it does not bring
/// (bn-2rwzt).
pub struct LeftOut(Vec<(GitOid, String)>);

impl LeftOut {
    /// "2 commit(s): 1234567890ab first subject; ..."
    #[must_use]
    pub fn list(&self) -> String {
        let named = self.0.iter().take(NAMED);
        let mut named: Vec<String> = named
            .map(|(oid, subject)| format!("{} {subject}", &oid.to_string()[..12]))
            .collect();
        if self.0.len() > NAMED {
            named.push(format!("and {} more", self.0.len() - NAMED));
        }
        format!("{} commit(s): {}", self.0.len(), named.join("; "))
    }
}

/// The commits up to `base` that `tip` does not have, neither the commits nor
/// what they change: after a rebase or a squash they have other ids there.
///
/// # Errors
///
/// Returns an error if that cannot be told.
pub fn left_out(root: &Path, base: &str, tip: &str) -> Result<Option<LeftOut>> {
    let commit = base.parse().map_err(|e| anyhow!("{base}: {e}"))?;
    let commits = commits_beyond(root, commit, tip)?;
    Ok(
        (!commits.is_empty() && !merging_changes_nothing(root, tip, base))
            .then_some(LeftOut(commits)),
    )
}

/// Whether a merge of `other` into `tip` would give the files of `tip`. `false`
/// if git cannot tell.
fn merging_changes_nothing(root: &Path, tip: &str, other: &str) -> bool {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    let merged = git(&["merge-tree", "--write-tree", tip, other]);
    merged.is_some() && merged == git(&["rev-parse", &format!("{tip}^{{tree}}")])
}

/// `git -C <ws_path> <args>` for a message. Whoever runs it pastes it into a
/// shell, and a branch can be called `x;reboot`.
#[must_use]
pub fn git_command(ws_path: &Path, args: &[&str]) -> String {
    let mut command = format!("git -C {}", shell_quote_path(ws_path));
    for arg in args {
        let _ = write!(command, " {}", shell_quote_path(Path::new(arg)));
    }
    command
}

impl OffBranch {
    /// What is wrong and how to go on. `name` is the workspace.
    #[must_use]
    pub fn describe(&self, ws_path: &Path, name: &str, branch: &str) -> String {
        let at = ws_path.display();
        let (place, keep, source) = self.head.branch.as_ref().map_or_else(
            || {
                let commit = self.head.commit.to_string();
                let kept = format!("kept-{}", &commit[..8]);
                let keep = git_command(ws_path, &["branch", &kept, &commit]);
                let place = "on no branch (detached HEAD)".to_owned();
                (place, format!("\n    {keep}"), kept)
            },
            |on| (format!("on branch '{on}'"), String::new(), on.clone()),
        );
        let count = self.commits.len();
        let mut text = format!(
            "Workspace '{name}' ({at}) is {place} and has {count} commit(s) that '{branch}' does \
             not have:"
        );
        for (oid, subject) in self.commits.iter().take(NAMED) {
            let _ = write!(text, "\n    {} {subject}", &oid.to_string()[..12]);
        }
        if count > NAMED {
            let _ = write!(text, "\n    and {} more", count - NAMED);
        }
        let _ = write!(
            text,
            "\n  To fix: put them on '{branch}', then retry:{keep}\n    {}\n    {}\n  \
             To leave them out for now, skip the last command.",
            git_command(ws_path, &["switch", branch]),
            git_command(ws_path, &["merge", &source])
        );
        text
    }
}

/// Refuse to go on if HEAD of `ws_path` has commits that `tip`, where `branch`
/// is, does not have; or if it is detached because git is in the middle of a
/// rebase or a bisect, which needs it where it is.
///
/// # Errors
///
/// Returns an error if there are such commits, or if that cannot be told.
pub fn refuse(ws_path: &Path, name: &str, branch: &str, tip: &str) -> Result<()> {
    if !ws_path.exists() {
        return Ok(());
    }
    if head(ws_path)?.is_some_and(|head| head.branch.is_none())
        && super::sync::git_operation_in_progress(ws_path)
    {
        bail!(
            "Workspace '{name}' ({at}) is in the middle of a git operation, such as a rebase or \
             a bisect. Nothing was changed.\n  \
             To fix: finish or abort it, then retry. See: {}",
            git_command(ws_path, &["status"]),
            at = ws_path.display()
        );
    }
    if let Some(off) = find(ws_path, tip)? {
        bail!(
            "{}\n  Nothing was changed.",
            off.describe(ws_path, name, branch)
        );
    }
    Ok(())
}

/// Put the commits that moving HEAD to `tip` would leave behind on a recovery
/// ref, and say so. For the places that cannot refuse any more: a merge that is
/// already committed, and the recovery of one that was interrupted.
///
/// # Errors
///
/// Returns an error if they could not be pinned. HEAD must not be moved then.
pub fn pin(root: &Path, ws_path: &Path, name: &str, tip: &str) -> Result<()> {
    let Some(off) = find(ws_path, tip)? else {
        return Ok(());
    };
    // A branch keeps its commits.
    if off.head.branch.is_some() {
        return Ok(());
    }
    let commit = off.head.commit.to_string();
    let Some(pinned) = super::merge::pin_recovery_ref_from_oid(root, name, &commit) else {
        bail!(
            "Workspace '{name}' ({}) has {} commit(s) on no branch, and they could not be pinned.\n  \
             To fix: {}\n  Then: maw ws merge --recover",
            ws_path.display(),
            off.commits.len(),
            git_command(
                ws_path,
                &["branch", &format!("kept-{}", &commit[..8]), &commit]
            )
        );
    };
    eprintln!(
        "  WARNING: '{name}' had {} commit(s) on no branch (up to {}). They are kept at {pinned}.\n    \
         To take them: {}",
        off.commits.len(),
        &commit[..12],
        git_command(ws_path, &["merge", &commit])
    );
    Ok(())
}
