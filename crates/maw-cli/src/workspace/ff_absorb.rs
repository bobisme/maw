//! Fast-forward absorb safety predicate for `maw ws merge`.
//!
//! When the configured target branch has advanced past the epoch (typically
//! because someone ran `git commit` directly), a merge takes these commits
//! into the epoch first. That is safe if the divergence is a pure fast-forward
//! and the target's worktree has no uncommitted edit where the commits changed
//! something: the worktree is brought to them. Collisions include exact paths
//! and directory/file prefixes.
//!
//! The other workspaces do not matter (bn-1gy5s): nothing is written to them,
//! each keeps its own base epoch, and what the commits mean for its work is
//! judged by a replay ([`super::sync::preview`]).

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, anyhow};
use maw_git::{ChangeType, EntryMode, GitOid as MawGitOid, GitRepo as _, GixRepo};

/// Whether two Git paths conflict by equality or directory/file ancestry.
///
/// bn-27n7: lives in `maw-core` as a pure function verified by Kani.
use maw_core::merge::ff_plan::paths_conflict;

/// The edited paths that writing `written` would write over.
///
/// Exact equality is not sufficient here: `shape` and `shape/file.txt` cannot
/// coexist in one Git tree, so either direction is a directory/file conflict.
#[must_use]
fn edits_in_the_way(written: &BTreeSet<PathBuf>, dirty: &BTreeSet<PathBuf>) -> Vec<String> {
    dirty
        .iter()
        .filter(|edited| written.iter().any(|path| paths_conflict(path, edited)))
        .map(|p| p.display().to_string())
        .collect()
}

/// The uncommitted changes in the merge target that absorbing the branch at
/// `branch` would write over.
///
/// What it writes is the difference between the target's HEAD and the branch,
/// not the absorbed commits: HEAD can be further behind than the epoch. If HEAD
/// is on the branch, that is nothing, whatever is uncommitted.
///
/// # Errors
///
/// Returns an error if the target cannot be inspected; nothing may be absorbed
/// then.
pub fn target_edits_in_the_way(
    root: &Path,
    target: &str,
    branch: &MawGitOid,
) -> Result<Vec<String>> {
    let path = maw_core::model::layout::LayoutFlavor::detect_with_env(root)
        .default_target_path(root, target);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let inspect = || -> Result<Vec<String>> {
        let repo = GixRepo::open(&path).map_err(|e| anyhow!("failed to open it: {e}"))?;
        let head = repo
            .rev_parse("HEAD")
            .map_err(|e| anyhow!("failed to read its HEAD: {e}"))?;
        let written = compute_ff_changed_paths(&repo, &head, branch)?;
        if written.is_empty() {
            return Ok(Vec::new());
        }
        // A path that is not in the first list has the same content in the index
        // and on disk; if it is not in the second either, that is HEAD's. Each
        // alone omits something: a staged file is equal on disk, and one that
        // was staged and then deleted is, on balance, as in HEAD.
        let edited = [repo.status(), repo.status_head_to_worktree()]
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| anyhow!("failed to read its status: {e}"))?
            .into_iter()
            .flatten()
            .map(|entry| PathBuf::from(entry.path))
            .chain(files_unlike_head(&repo, &path, &head, branch)?)
            .collect();
        Ok(edits_in_the_way(&written, &edited))
    };
    inspect().with_context(|| {
        format!(
            "cannot inspect target workspace '{target}' at {} for local edits; \
             refusing automatic FF absorb",
            path.display()
        )
    })
}

/// The files on disk that differ from `head`, among those that differ between
/// `head` and `branch`.
///
/// Compares the content, with an index of its own. The status leaves out what
/// the user's index says not to look at (`git update-index --assume-unchanged`
/// or `--skip-worktree`), and an edit there is lost like any other.
fn files_unlike_head(
    repo: &GixRepo,
    ws_path: &Path,
    head: &MawGitOid,
    branch: &MawGitOid,
) -> Result<Vec<PathBuf>> {
    let tree_of = |commit: &MawGitOid| {
        let commit = repo.read_commit(*commit);
        commit.map(|c| c.tree_oid).map_err(|e| anyhow!("{e}"))
    };
    let mut entries = Vec::new();
    for entry in repo
        .diff_trees(Some(tree_of(head)?), tree_of(branch)?)
        .map_err(|e| anyhow!("{e}"))?
    {
        let mode = match entry.old_mode {
            Some(EntryMode::Blob) => "100644",
            Some(EntryMode::BlobExecutable) => "100755",
            Some(EntryMode::Link) => "120000",
            Some(EntryMode::Tree | EntryMode::Commit) | None => continue,
        };
        entries.extend(format!("{mode} {}\t{}\0", entry.old_oid, entry.path).into_bytes());
    }
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let dir = tempfile::tempdir().context("create a temporary index")?;
    let git = |args: &[&str], input: &[u8]| -> Result<std::process::Output> {
        let mut command = Command::new("git");
        for variable in crate::git_env::VARIABLES {
            command.env_remove(variable);
        }
        let mut child = command
            .current_dir(ws_path)
            .env("GIT_INDEX_FILE", dir.path().join("index"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("run git")?;
        // A closed pipe shows up as a failed exit.
        let _ = child.stdin.take().map(|mut i| i.write_all(input));
        child.wait_with_output().context("wait for git")
    };
    let checked = |args: &[&str], input: &[u8]| -> Result<Vec<u8>> {
        let out = git(args, input)?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git {args:?}: {}", said.trim()));
        }
        Ok(out.stdout)
    };
    checked(&["update-index", "-z", "--index-info"], &entries)?;
    // Reads the files. Exits non-zero if some differ, which comes next.
    git(&["update-index", "-q", "--refresh"], &[])?;
    // Not the ones that are gone: the status has these, unless the user keeps
    // them off the disk on purpose (a sparse checkout).
    let args = ["diff-files", "-z", "--name-only", "--diff-filter=d"];
    checked(&args, &[])?
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| Ok(PathBuf::from(std::str::from_utf8(name)?)))
        .collect()
}

/// Strict-ancestor predicate: returns `true` iff `epoch != branch` AND
/// `epoch` is reachable from `branch` via parent links.
///
/// `is_ancestor` from gix is non-strict (returns `true` when the two OIDs
/// are equal). This wrapper enforces the strictness the FF-absorb logic
/// requires.
///
/// # Errors
/// Returns an error if the underlying gix walk fails.
pub fn is_strict_ancestor(repo: &GixRepo, epoch: &MawGitOid, branch: &MawGitOid) -> Result<bool> {
    if epoch == branch {
        return Ok(false);
    }
    repo.is_ancestor(*epoch, *branch)
        .map_err(|e| anyhow!("ancestry check failed: {e}"))
}

/// Compute the set of file paths changed in the commit range `epoch..branch`.
///
/// Resolves each commit to its tree and uses the `maw-git` tree-diff helper
/// to enumerate changed paths. For renames, both the old and new path are
/// included in the result — matching the behaviour of
/// [`super::touched::touched_paths_from_patchset`].
///
/// # Errors
/// Returns an error if either commit cannot be resolved or the tree diff
/// fails.
pub fn compute_ff_changed_paths(
    repo: &GixRepo,
    epoch: &MawGitOid,
    branch: &MawGitOid,
) -> Result<BTreeSet<PathBuf>> {
    let epoch_tree = repo
        .read_commit(*epoch)
        .map_err(|e| anyhow!("failed to read epoch commit {epoch}: {e}"))?
        .tree_oid;
    let branch_tree = repo
        .read_commit(*branch)
        .map_err(|e| anyhow!("failed to read branch commit {branch}: {e}"))?
        .tree_oid;

    let entries = repo
        .diff_trees(Some(epoch_tree), branch_tree)
        .map_err(|e| anyhow!("tree diff {epoch}..{branch} failed: {e}"))?;

    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    for entry in entries {
        match entry.change_type {
            ChangeType::Added | ChangeType::Modified | ChangeType::Deleted => {
                paths.insert(PathBuf::from(entry.path));
            }
            ChangeType::Renamed { from } => {
                paths.insert(PathBuf::from(entry.path));
                if !from.is_empty() {
                    paths.insert(PathBuf::from(from));
                }
            }
        }
    }
    Ok(paths)
}

/// Open the gix repo at `root` for FF-absorb queries. Convenience wrapper.
///
/// # Errors
/// Returns an error if the repository cannot be opened.
pub fn open_repo(root: &Path) -> Result<GixRepo> {
    GixRepo::open(root).map_err(|e| anyhow!("failed to open repo at {}: {e}", root.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths<I: IntoIterator<Item = &'static str>>(items: I) -> BTreeSet<PathBuf> {
        items.into_iter().map(PathBuf::from).collect()
    }

    #[test]
    fn nothing_absorbed_or_nothing_edited_is_trivially_safe() {
        let some = paths(["src/lib.rs"]);
        assert!(edits_in_the_way(&BTreeSet::new(), &some).is_empty());
        assert!(edits_in_the_way(&some, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn disjoint_paths_are_safe() {
        let ff = paths(["docs/README.md", "docs/HOWTO.md"]);
        let dirty = paths(["src/lib.rs", "src/main.rs"]);
        assert!(edits_in_the_way(&ff, &dirty).is_empty());
    }

    #[test]
    fn directory_file_prefix_collisions_are_in_the_way() {
        let ff = paths(["shape/file.txt", "other"]);
        let dirty = paths(["shape", "other/nested.txt", "free"]);
        assert_eq!(
            edits_in_the_way(&ff, &dirty),
            vec!["other/nested.txt".to_owned(), "shape".to_owned()]
        );
    }

    #[test]
    fn similar_component_names_do_not_conflict() {
        let ff = paths(["shape/file.txt"]);
        let dirty = paths(["shapely/file.txt", "shapes"]);
        assert!(edits_in_the_way(&ff, &dirty).is_empty());
    }

    #[test]
    fn a_target_that_cannot_be_inspected_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let branch = "a".repeat(40).parse().expect("oid");
        let error = target_edits_in_the_way(dir.path(), "default", &branch)
            .map(|edits| assert!(edits.is_empty()));
        // No v2 target there: nothing to write over.
        assert!(error.is_ok(), "{error:?}");
        std::fs::create_dir_all(dir.path().join("ws/default")).expect("mkdir");
        let error = target_edits_in_the_way(dir.path(), "default", &branch)
            .expect_err("must not read as clean");
        assert!(
            format!("{error:#}").contains("failed to open it"),
            "{error:#}"
        );
    }

    #[test]
    fn a_rename_source_is_in_the_way() {
        // The FF range deletes/renames a file that is edited under its
        // original (pre-rename) path.
        let ff = paths(["old/name.rs", "new/name.rs"]);
        let dirty = paths(["old/name.rs"]);
        assert_eq!(
            edits_in_the_way(&ff, &dirty),
            vec!["old/name.rs".to_owned()]
        );
    }
}
