//! gix-backed revision-walk operations.
//!
//! Implements `walk_commits(from, to, reverse)` with `git rev-list from..to`
//! semantics: commits reachable from `to` that are not reachable from `from`.
//! `from` and any of its ancestors are excluded from the result.

use std::collections::HashSet;

use crate::error::GitError;
use crate::gix_repo::GixRepo;
use crate::types::GitOid;

/// Convert a `GitOid` to a `gix::ObjectId`.
fn to_gix_oid(oid: GitOid) -> gix::ObjectId {
    gix::ObjectId::from_bytes_or_panic(oid.as_bytes())
}

/// Convert a gix object id to our `GitOid`.
fn from_gix_oid(oid: &gix::oid) -> GitOid {
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(oid.as_bytes());
    GitOid::from_bytes(bytes)
}

/// Collect the set of commits reachable from `tip` (inclusive).
fn collect_reachable(
    repo: &GixRepo,
    tip: gix::ObjectId,
) -> Result<HashSet<gix::ObjectId>, GitError> {
    let walk = repo
        .repo
        .rev_walk([tip])
        .all()
        .map_err(|e| GitError::BackendError {
            message: format!("rev_walk from {tip}: {e}"),
        })?;

    let mut set = HashSet::new();
    for info in walk {
        let info = info.map_err(|e| GitError::BackendError {
            message: format!("rev_walk iteration: {e}"),
        })?;
        set.insert(info.id);
    }
    Ok(set)
}

impl GixRepo {
    /// Every commit reachable from `tip`, `tip` included, through all parents
    /// (as far as a shallow clone goes). In no order.
    ///
    /// # Errors
    /// Returns a `GitError` if the walk fails.
    pub fn commits_reachable_from(&self, tip: GitOid) -> Result<HashSet<GitOid>, GitError> {
        Ok(collect_reachable(self, to_gix_oid(tip))?
            .iter()
            .map(|id| from_gix_oid(id.as_ref()))
            .collect())
    }
}

/// Walk commits in range `from..to`.
///
/// Returns commits reachable from `to` that are NOT reachable from `from`,
/// matching `git rev-list from..to` semantics. When `from == to`, the range
/// is empty.
///
/// `reverse = true` returns oldest-first order (suitable for rebase replay).
/// `reverse = false` returns newest-first (gix's natural rev-walk order).
pub fn walk_commits(
    repo: &GixRepo,
    from: GitOid,
    to: GitOid,
    reverse: bool,
) -> Result<Vec<GitOid>, GitError> {
    if from == to {
        return Ok(Vec::new());
    }

    let from_gix = to_gix_oid(from);
    let to_gix = to_gix_oid(to);

    // Collect everything reachable from `from` so we can exclude it.
    let excluded = collect_reachable(repo, from_gix)?;

    // Walk from `to`, stopping traversal at any commit reachable from `from`.
    // Using `selected` with a filter lets us prune entire subtrees whose root
    // is in the excluded set — this mirrors `git rev-list ^from to` semantics.
    let walk = repo
        .repo
        .rev_walk([to_gix])
        .selected(move |id| !excluded.contains(&id.to_owned()))
        .map_err(|e| GitError::BackendError {
            message: format!("rev_walk from {to_gix}: {e}"),
        })?;

    let mut result: Vec<GitOid> = Vec::new();
    for info in walk {
        let info = info.map_err(|e| GitError::BackendError {
            message: format!("rev_walk iteration: {e}"),
        })?;
        result.push(from_gix_oid(info.id.as_ref()));
    }

    if reverse {
        result.reverse();
    }

    Ok(result)
}

/// Count commits reachable from `to` that are not reachable from `from`.
///
/// Mirrors `git rev-list --count from..to`. Returns `0` when `from == to`
/// or when neither is reachable from the other (no commits in the range).
///
/// Implemented on top of [`walk_commits`] for consistency.
pub fn count_commits_between(repo: &GixRepo, from: GitOid, to: GitOid) -> Result<u32, GitError> {
    let commits = walk_commits(repo, from, to, false)?;
    Ok(u32::try_from(commits.len()).unwrap_or(u32::MAX))
}
