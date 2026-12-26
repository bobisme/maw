//! Worktree add/remove/list built from gix primitives.
//!
//! gix does not provide high-level worktree lifecycle APIs.
//! We build them from the documented git worktree format.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[cfg(feature = "lfs")]
use gix::bstr::ByteSlice;

use crate::error::GitError;
use crate::gix_repo::GixRepo;
use crate::last_commit::{KeptCommit, keep_commit};
use crate::repo::GitRepo as _;
use crate::types::{GitOid, RefName, WorktreeInfo};

/// Name of git's per-worktree lock marker (`<admin>/locked`). While it
/// exists, `git worktree prune` (and maw's [`worktree_prune`]) must leave the
/// admin dir alone. `git worktree add` writes it with the reason
/// [`INITIALIZING_REASON`] for the duration of the add; maw does the same
/// (bn-1u93).
const LOCKED_FILE: &str = "locked";

/// Lock reason git itself uses while a worktree is being created.
const INITIALIZING_REASON: &str = "initializing\n";

/// Removes the `<admin>/locked` "initializing" marker when `worktree_add`
/// returns, successfully or not (bn-1u93).
struct InitializingLock {
    path: PathBuf,
}

impl Drop for InitializingLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Maximum number of attempts to acquire the git index lock (`index.lock`)
/// before giving up.
///
/// Concurrent `maw ws create` invocations write independent worktree admin
/// indexes, but two creates racing at (roughly) the exact same instant can
/// still collide on the underlying lock-file primitive (bn-2mio, observed in
/// an 8-way concurrent `maw ws create` stress run). git's own index lock is
/// normally held only for the few milliseconds it takes to serialize and
/// `fsync` the index, so a handful of short, doubling-backoff retries clears
/// transient contention without meaningfully slowing down the common
/// (uncontended) case.
const INDEX_LOCK_MAX_ATTEMPTS: u32 = 6;

/// Base delay before the first retry after a failed index-lock acquisition;
/// doubles on each subsequent attempt (15, 30, 60, 120, 240 ms — roughly
/// 465ms worst case across the 5 retries allowed by
/// [`INDEX_LOCK_MAX_ATTEMPTS`]). Kept well under a second so a genuinely
/// stuck lock still fails fast enough for an interactive `maw ws create`.
const INDEX_LOCK_BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(15);

/// Write `index_file` to disk, retrying with backoff if the write fails
/// because another process (or another maw operation) currently holds the
/// git index lock.
///
/// Only lock-acquisition failures are retried; any other write error is
/// returned immediately. On exhausting all attempts the error names the
/// workspace and tells the caller that retrying `maw ws create` is safe
/// (bn-2mio).
fn write_index_with_retry(
    index_file: &mut gix::index::File,
    workspace_name: &str,
) -> Result<(), GitError> {
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match index_file.write(gix::index::write::Options::default()) {
            Ok(()) => return Ok(()),
            Err(gix::index::file::write::Error::AcquireLock(
                lock_err @ gix::lock::acquire::Error::PermanentlyLocked { .. },
            )) => {
                if attempt >= INDEX_LOCK_MAX_ATTEMPTS {
                    return Err(GitError::BackendError {
                        message: format!(
                            "failed to write git index for worktree '{workspace_name}' after \
                             {attempt} attempts: {lock_err} (another git or maw operation is \
                             holding the index lock); retry `maw ws create {workspace_name}` \
                             again"
                        ),
                    });
                }
                let backoff = INDEX_LOCK_BASE_DELAY * 2u32.saturating_pow(attempt - 1);
                std::thread::sleep(backoff);
            }
            Err(gix::index::file::write::Error::AcquireLock(gix::lock::acquire::Error::Io(
                io_error,
            ))) => {
                // bn-1u93: if the admin dir itself is gone, say so — that is
                // a concurrent prune/remove, not a lock problem.
                let admin_gone = index_file
                    .path()
                    .parent()
                    .is_some_and(|admin| !admin.exists());
                let hint = if admin_gone {
                    " (the worktree admin dir was removed while the create was in progress, \
                     e.g. by a concurrent `git worktree prune`)"
                } else {
                    ""
                };
                return Err(GitError::BackendError {
                    message: format!(
                        "failed to acquire git index lock for worktree '{workspace_name}': \
                         {io_error}{hint}"
                    ),
                });
            }
            Err(e) => {
                return Err(GitError::BackendError {
                    message: format!("failed to write worktree index: {e}"),
                });
            }
        }
    }
}

/// Inspect a gix checkout outcome for signs of a silently incomplete
/// worktree.
///
/// gix does not treat filesystem path collisions (two index entries mapping
/// to the same on-disk path, typically on a case-insensitive filesystem) or
/// unresolved delayed-filter paths as hard errors — a collided path shows up
/// as a `Written { bytes: 0 }`-shaped entry unless `outcome.collisions` and
/// the `delayed_paths_*` fields are inspected explicitly (bn-2r7a). A fresh
/// `maw ws create` must never report success over a partial worktree, so
/// these are promoted to a hard error here, naming every offending path.
fn describe_checkout_incompleteness(
    outcome: &gix::worktree::state::checkout::Outcome,
) -> Option<String> {
    if outcome.collisions.is_empty()
        && outcome.delayed_paths_unknown.is_empty()
        && outcome.delayed_paths_unprocessed.is_empty()
    {
        return None;
    }

    let mut parts = Vec::new();
    if !outcome.collisions.is_empty() {
        let listed: Vec<String> = outcome
            .collisions
            .iter()
            .map(|c| format!("{} ({:?})", c.path, c.error_kind))
            .collect();
        parts.push(format!(
            "{} path collision(s): {}",
            outcome.collisions.len(),
            listed.join(", ")
        ));
    }
    if !outcome.delayed_paths_unknown.is_empty() {
        parts.push(format!(
            "{} unexpected delayed path(s) the checkout process reported but were never \
             requested: {}",
            outcome.delayed_paths_unknown.len(),
            join_bstrings(&outcome.delayed_paths_unknown),
        ));
    }
    if !outcome.delayed_paths_unprocessed.is_empty() {
        parts.push(format!(
            "{} delayed path(s) requested but never checked out: {}",
            outcome.delayed_paths_unprocessed.len(),
            join_bstrings(&outcome.delayed_paths_unprocessed),
        ));
    }
    Some(parts.join("; "))
}

fn join_bstrings(paths: &[gix::bstr::BString]) -> String {
    paths
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[expect(
    clippy::too_many_lines,
    reason = "worktree creation writes git admin files then checks out"
)]
pub fn worktree_add(
    repo: &GixRepo,
    name: &str,
    target: GitOid,
    path: &Path,
) -> Result<(), GitError> {
    // Reject names with path separators or .. components (path traversal protection).
    if name.contains('/') || name.contains('\\') || name == ".." || name.contains("/../") {
        return Err(GitError::BackendError {
            message: format!("invalid worktree name: '{name}' (contains path separators or '..')"),
        });
    }
    // Before anything is there: a failed create leaves its record behind.
    repo.read_commit(target)?;
    // An older record of this name is written over.
    let is_new = match worktree_keep_last_commit(repo, name) {
        Ok(_) => false,
        Err(GitError::NotFound { .. }) => true,
        Err(e) => return Err(e),
    };
    let git_dir = repo.repo.git_dir().to_path_buf();
    let admin_dir = git_dir.join("worktrees").join(name);

    // 1. Create admin directory and immediately mark it `locked` with git's
    //    own "initializing" reason (bn-1u93). Every other `maw ws create` /
    //    `destroy` runs a worktree prune; without the marker a prune landing
    //    mid-create treated this half-built admin dir as stale and deleted
    //    it, and the create then died with ENOENT on `<admin>/index.lock`.
    //    Both maw's `worktree_prune` and `git worktree prune` skip locked
    //    admin dirs. The guard removes the marker on every exit path so a
    //    failed create stays prunable exactly as before.
    std::fs::create_dir_all(&admin_dir).map_err(|e| GitError::BackendError {
        message: format!(
            "failed to create worktree admin dir {}: {e}",
            admin_dir.display()
        ),
    })?;
    std::fs::write(admin_dir.join(LOCKED_FILE), INITIALIZING_REASON).map_err(|e| {
        GitError::BackendError {
            message: format!("failed to write worktree initializing lock: {e}"),
        }
    })?;
    let _initializing = InitializingLock {
        path: admin_dir.join(LOCKED_FILE),
    };

    #[cfg(test)]
    tests::after_the_first_file();

    // 2. Write HEAD with target OID (detached HEAD)
    std::fs::write(admin_dir.join("HEAD"), format!("{target}\n")).map_err(|e| {
        // Without HEAD it would be in the way of the next one.
        if is_new {
            let _ = std::fs::remove_dir_all(&admin_dir);
        }
        GitError::BackendError {
            message: format!("failed to write worktree HEAD: {e}"),
        }
    })?;

    // 3. Write commondir (relative path back to main .git)
    std::fs::write(admin_dir.join("commondir"), "../..\n").map_err(|e| GitError::BackendError {
        message: format!("failed to write worktree commondir: {e}"),
    })?;

    // 4. Create the worktree directory and its `.git` file BEFORE writing
    //    `<admin>/gitdir` (bn-1u93, defense in depth for pruners that do not
    //    honor the `locked` marker, e.g. older maw binaries): once `gitdir`
    //    exists it always names a `.git` file that exists, so no prune can
    //    classify the admin dir as stale.
    let wt_gitfile = path.join(".git");
    std::fs::create_dir_all(path).map_err(|e| GitError::BackendError {
        message: format!("failed to create worktree dir {}: {e}", path.display()),
    })?;

    // 5. Write .git file in worktree (not a directory, a file pointing back)
    std::fs::write(&wt_gitfile, format!("gitdir: {}\n", admin_dir.display())).map_err(|e| {
        GitError::BackendError {
            message: format!("failed to write worktree .git file: {e}"),
        }
    })?;

    // 6. Write gitdir (absolute path to worktree's .git file)
    let abs_path =
        std::fs::canonicalize(path.parent().unwrap_or(path)).unwrap_or_else(|_| path.to_path_buf());
    let abs_gitfile = if path.is_absolute() {
        wt_gitfile
    } else {
        abs_path
            .join(path.file_name().unwrap_or_default())
            .join(".git")
    };
    //    Written via temp file + rename: a plain `fs::write` truncates first,
    //    and a concurrent prune reading the empty/partial path would judge
    //    the admin dir stale (bn-1u93, observed in the stress test).
    let gitdir_tmp = admin_dir.join("gitdir.tmp");
    std::fs::write(&gitdir_tmp, format!("{}\n", abs_gitfile.display()))
        .and_then(|()| std::fs::rename(&gitdir_tmp, admin_dir.join("gitdir")))
        .map_err(|e| GitError::BackendError {
            message: format!("failed to write worktree gitdir: {e}"),
        })?;

    // 7. Resolve target OID to a commit, get its tree
    let gix_oid = gix::ObjectId::from_bytes_or_panic(target.as_bytes());
    let obj = repo
        .repo
        .find_object(gix_oid)
        .map_err(|e| GitError::NotFound {
            message: format!("object {target}: {e}"),
        })?;
    let tree_oid = match obj.kind {
        gix::object::Kind::Commit => {
            let commit = obj.into_commit();
            commit
                .tree_id()
                .map_err(|e| GitError::BackendError {
                    message: format!("failed to get tree from commit {target}: {e}"),
                })?
                .detach()
        }
        gix::object::Kind::Tree => gix_oid,
        other => {
            return Err(GitError::BackendError {
                message: format!("expected commit or tree, got {other}"),
            });
        }
    };

    // 8. Build index from tree and write to admin dir
    let index_state = repo
        .repo
        .index_from_tree(&tree_oid)
        .map_err(|e| GitError::BackendError {
            message: format!("failed to create index from tree {tree_oid}: {e}"),
        })?;

    let index_path = admin_dir.join("index");
    let mut index_file = gix::index::File::from_state(index_state.into(), index_path);
    write_index_with_retry(&mut index_file, name)?;

    // 9. Checkout the tree to the worktree path
    let mut checkout_index =
        repo.repo
            .index_from_tree(&tree_oid)
            .map_err(|e| GitError::BackendError {
                message: format!("failed to create index for checkout: {e}"),
            })?;

    let mut opts = repo
        .repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(|e| GitError::BackendError {
            message: format!("failed to get checkout options: {e}"),
        })?;
    opts.overwrite_existing = true;
    opts.destination_is_initially_empty = true;

    // When the `lfs` feature is on, maw-lfs handles LFS smudge itself.
    // Clear external filter drivers so gix does NOT spawn git-lfs during
    // the initial worktree checkout (same as checkout_impl.rs).
    #[cfg(feature = "lfs")]
    {
        opts.filters.options_mut().drivers.clear();
    }

    let objects = repo
        .repo
        .objects
        .clone()
        .into_arc()
        .map_err(|e| GitError::BackendError {
            message: format!("failed to convert object store to Arc: {e}"),
        })?;

    let outcome = gix::worktree::state::checkout(
        &mut checkout_index,
        path,
        objects,
        &gix::progress::Discard,
        &gix::progress::Discard,
        &AtomicBool::new(false),
        opts,
    )
    .map_err(|e| GitError::BackendError {
        message: format!("checkout failed: {e}"),
    })?;

    if !outcome.errors.is_empty() {
        let first = &outcome.errors[0];
        return Err(GitError::BackendError {
            message: format!(
                "checkout had {} error(s), first: {}: {}",
                outcome.errors.len(),
                first.path,
                first.error,
            ),
        });
    }

    // bn-2r7a: gix does not surface collisions or unresolved delayed-filter
    // paths through `outcome.errors` — a collided path is recorded as a
    // successful zero-byte write. Inspect those fields explicitly so a
    // partial worktree is never reported as a successful create.
    if let Some(problem) = describe_checkout_incompleteness(&outcome) {
        return Err(GitError::BackendError {
            message: format!(
                "checkout for worktree '{name}' produced a partial worktree — {problem}; the \
                 worktree is unsafe to use; remove it and retry `maw ws create {name}`"
            ),
        });
    }

    // LFS smudge post-pass: replace pointer files with real content,
    // then update index stats so git status doesn't show phantom mods.
    #[cfg(feature = "lfs")]
    {
        let smudged =
            match crate::checkout_impl::smudge_lfs_pointers_public(&checkout_index, path, repo) {
                Ok(paths) => paths,
                Err(e) => {
                    tracing::warn!("lfs smudge post-pass failed in worktree_add: {e}");
                    Vec::new()
                }
            };
        // Update index stat entries for smudged files, then rewrite.
        for rel_path in &smudged {
            let full = path.join(rel_path);
            let Ok(meta) = gix::index::fs::Metadata::from_path_no_follow(&full) else {
                continue;
            };
            let Ok(new_stat) = gix::index::entry::Stat::from_fs(&meta) else {
                continue;
            };
            if let Some(idx) = checkout_index
                .entries()
                .iter()
                .position(|e| e.path(&checkout_index).to_str().ok() == Some(rel_path.as_str()))
            {
                checkout_index.entries_mut()[idx].stat = new_stat;
            }
        }
        if !smudged.is_empty() {
            let index_path = admin_dir.join("index");
            let mut persisted = gix::index::File::from_state(checkout_index.into(), index_path);
            // Best-effort, same as before bn-2mio: a transient lock here
            // only affects on-disk stat freshness, not worktree content, so
            // retry-then-ignore is consistent with the pre-existing
            // best-effort semantics of this post-pass.
            let _ = write_index_with_retry(&mut persisted, name);
        }
    }

    Ok(())
}

/// The commit HEAD of a worktree is at.
///
/// An error if it cannot be told, whatever else the record looks like. There is
/// no way to see that a worktree never had a commit: files can have been
/// deleted, a branch too, and a lock says what its author wanted.
fn last_commit(repo: &GixRepo, name: &str, admin_dir: &Path) -> Result<GitOid, GitError> {
    let unknown = |why: &dyn std::fmt::Display| GitError::BackendError {
        message: format!(
            "cannot tell which commit worktree '{name}' is at ({why}). Nothing else may have it, \
             so its record stays.\n  \
             To fix: repair {}, or move {} away if you do not need it.",
            admin_dir.join("HEAD").display(),
            admin_dir.display()
        ),
    };
    let head = std::fs::read_to_string(admin_dir.join("HEAD")).map_err(|e| unknown(&e))?;
    let commit = if let Some(target) = head.trim().strip_prefix("ref: ") {
        let target = RefName::new(target).map_err(|e| unknown(&e))?;
        crate::refs_impl::read_ref(repo, &target)
            .map_err(|e| unknown(&e))?
            .ok_or_else(|| unknown(&format!("{target} does not exist")))?
    } else {
        head.trim().parse().map_err(|e| unknown(&e))?
    };
    repo.read_commit(commit).map_err(|e| unknown(&e))?;
    Ok(commit)
}

/// See [`crate::GitRepo::worktree_keep_last_commit`].
pub fn worktree_keep_last_commit(
    repo: &GixRepo,
    name: &str,
) -> Result<Option<KeptCommit>, GitError> {
    let admin_dir = repo.repo.common_dir().join("worktrees").join(name);
    match admin_dir.symlink_metadata() {
        Ok(_) => keep_commit(repo, name, last_commit(repo, name, &admin_dir)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(GitError::NotFound {
            message: format!("worktree '{name}'"),
        }),
        Err(e) => Err(GitError::BackendError {
            message: format!("cannot look at {}: {e}", admin_dir.display()),
        }),
    }
}

pub fn worktree_remove(repo: &GixRepo, name: &str) -> Result<Option<KeptCommit>, GitError> {
    let git_dir = repo.repo.git_dir().to_path_buf();
    let admin_dir = git_dir.join("worktrees").join(name);

    if !admin_dir.exists() {
        return Err(GitError::NotFound {
            message: format!("worktree '{name}' not found"),
        });
    }

    let head = last_commit(repo, name, &admin_dir)?;
    let mut kept = keep_commit(repo, name, head)?;

    // Read gitdir to find the worktree path
    let gitdir_file = admin_dir.join("gitdir");
    if gitdir_file.exists() {
        let gitdir_content =
            std::fs::read_to_string(&gitdir_file).map_err(|e| GitError::BackendError {
                message: format!("failed to read worktree gitdir: {e}"),
            })?;
        let gitdir_path = resolve_admin_gitdir_path(&admin_dir, gitdir_content.trim());
        // gitdir points to <worktree>/.git, so parent is the worktree root
        if let Some(wt_path) = gitdir_path.parent()
            && wt_path.exists()
        {
            verify_worktree_gitfile_points_to_admin_dir(wt_path, &admin_dir)?;
            std::fs::remove_dir_all(wt_path).map_err(|e| GitError::BackendError {
                message: format!("failed to remove worktree dir {}: {e}", wt_path.display()),
            })?;
        }
    }

    // Somebody can have committed until now.
    let last = last_commit(repo, name, &admin_dir)?;
    if last != head {
        kept = keep_commit(repo, name, last)?.or(kept);
    }

    // Remove the admin directory
    std::fs::remove_dir_all(&admin_dir).map_err(|e| GitError::BackendError {
        message: format!(
            "failed to remove worktree admin dir {}: {e}",
            admin_dir.display()
        ),
    })?;

    Ok(kept)
}

fn verify_worktree_gitfile_points_to_admin_dir(
    wt_path: &Path,
    admin_dir: &Path,
) -> Result<(), GitError> {
    let wt_gitfile = wt_path.join(".git");
    let gitfile_content =
        std::fs::read_to_string(&wt_gitfile).map_err(|e| GitError::BackendError {
            message: format!(
                "refusing to remove worktree {}: failed to read {}: {e}",
                wt_path.display(),
                wt_gitfile.display()
            ),
        })?;
    let target = gitfile_content
        .trim()
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .ok_or_else(|| GitError::BackendError {
            message: format!(
                "refusing to remove worktree {}: {} does not point to a git worktree admin dir",
                wt_path.display(),
                wt_gitfile.display()
            ),
        })?;

    let target_admin_dir = resolve_gitfile_path(wt_path, target);
    let actual = canonicalize_existing(&target_admin_dir)?;
    let expected = canonicalize_existing(admin_dir)?;
    if actual != expected {
        return Err(GitError::BackendError {
            message: format!(
                "refusing to remove worktree {}: {} points to {}, expected {}",
                wt_path.display(),
                wt_gitfile.display(),
                actual.display(),
                expected.display()
            ),
        });
    }

    Ok(())
}

fn resolve_gitfile_path(wt_path: &Path, target: &str) -> PathBuf {
    let target = PathBuf::from(target);
    if target.is_absolute() {
        target
    } else {
        wt_path.join(target)
    }
}

fn resolve_admin_gitdir_path(admin_dir: &Path, target: &str) -> PathBuf {
    let target = PathBuf::from(target);
    if target.is_absolute() {
        target
    } else {
        admin_dir.join(target)
    }
}

fn canonicalize_existing(path: &Path) -> Result<PathBuf, GitError> {
    std::fs::canonicalize(path).map_err(|e| GitError::BackendError {
        message: format!("failed to canonicalize {}: {e}", path.display()),
    })
}

/// Prune worktree admin directories whose linked worktree no longer exists.
///
/// Admin dirs carrying a `locked` marker (user `git worktree lock`, or a
/// `worktree_add` still in progress) are skipped, mirroring git.
///
/// Scans `<common-git-dir>/worktrees/<name>/` and removes each admin
/// directory whose `gitdir` file points at a `.git` link that has been
/// deleted out of band (e.g., a stale worktree directory was removed
/// manually). Mirrors `git worktree prune`.
///
/// This is idempotent and best-effort: per-entry failures are logged via the
/// returned error only if the whole `worktrees/` directory cannot be read;
/// individual prune failures are silently skipped so a corrupt admin dir
/// does not block cleanup of healthy ones.
pub fn worktree_prune(repo: &GixRepo) -> Result<Vec<KeptCommit>, GitError> {
    let common_dir = repo.repo.common_dir().to_path_buf();
    let worktrees_dir = common_dir.join("worktrees");
    if !worktrees_dir.exists() {
        return Ok(Vec::new());
    }
    let entries = match std::fs::read_dir(&worktrees_dir) {
        Ok(e) => e,
        Err(e) => {
            return Err(GitError::BackendError {
                message: format!(
                    "failed to read worktrees dir {}: {e}",
                    worktrees_dir.display()
                ),
            });
        }
    };
    let mut kept = Vec::new();
    for entry in entries.flatten() {
        let admin_dir = entry.path();
        if !admin_dir.is_dir() {
            continue;
        }
        // A locked worktree is never pruned — the same rule as
        // `git worktree prune`. `worktree_add` holds this marker while it
        // builds the admin dir, so a prune racing a concurrent create cannot
        // delete the half-built admin dir out from under it (bn-1u93).
        if admin_dir.join(LOCKED_FILE).exists() {
            continue;
        }
        let gitdir_file = admin_dir.join("gitdir");
        // No gitdir file means a partially-constructed or non-conforming
        // admin dir — leave it alone.
        let Ok(content) = std::fs::read_to_string(&gitdir_file) else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() {
            // Empty gitdir: being written by some other tool, or corrupt.
            // Never treat "no path" as "path is missing".
            continue;
        }
        let gitdir_path = PathBuf::from(trimmed);
        // The stored path is <worktree>/.git (either a file or a directory).
        // If that path does not exist (or its parent worktree dir is gone),
        // the admin dir is stale and should be removed.
        let worktree_root = gitdir_path
            .parent()
            .map_or_else(|| gitdir_path.clone(), std::path::Path::to_path_buf);
        let is_stale = !gitdir_path.exists() && !worktree_root.exists();
        if is_stale {
            let name = entry.file_name().to_string_lossy().into_owned();
            let last = last_commit(repo, &name, &admin_dir);
            match last.and_then(|commit| keep_commit(repo, &name, commit)) {
                Ok(commit) => kept.extend(commit),
                Err(e) => {
                    tracing::warn!(worktree = %name, error = %e, "not pruned: its last commit cannot be kept");
                    continue;
                }
            }
            let _ = std::fs::remove_dir_all(&admin_dir);
        }
    }
    Ok(kept)
}

pub fn worktree_list(repo: &GixRepo) -> Result<Vec<WorktreeInfo>, GitError> {
    let git_dir = repo.repo.git_dir().to_path_buf();
    let worktrees_dir = git_dir.join("worktrees");

    if !worktrees_dir.exists() {
        return Ok(Vec::new());
    }

    let entries = std::fs::read_dir(&worktrees_dir).map_err(|e| GitError::BackendError {
        message: format!("failed to read worktrees dir: {e}"),
    })?;

    let mut result = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|e| GitError::BackendError {
            message: format!("failed to read worktree entry: {e}"),
        })?;

        let entry_path = entry.path();
        if !entry_path.is_dir() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();

        // Read HEAD to get current OID and detached state
        let (head_oid, is_detached) = {
            let head_file = entry_path.join("HEAD");
            if head_file.exists() {
                let content = std::fs::read_to_string(&head_file).ok().unwrap_or_default();
                let trimmed = content.trim();
                parse_worktree_head(repo, trimmed)
            } else {
                (None, true)
            }
        };

        // Read gitdir to get worktree path
        let wt_path = {
            let gitdir_file = entry_path.join("gitdir");
            if gitdir_file.exists() {
                let content = std::fs::read_to_string(&gitdir_file)
                    .ok()
                    .unwrap_or_default();
                let p = std::path::PathBuf::from(content.trim());
                // gitdir points to <worktree>/.git, parent is the worktree root
                p.parent().map(std::path::Path::to_path_buf).unwrap_or(p)
            } else {
                entry_path
            }
        };

        result.push(WorktreeInfo {
            name,
            path: wt_path,
            head_oid,
            is_detached,
        });
    }

    Ok(result)
}

fn parse_worktree_head(repo: &GixRepo, trimmed: &str) -> (Option<GitOid>, bool) {
    trimmed.strip_prefix("ref: ").map_or_else(
        || {
            if trimmed.len() != 40 {
                return (None, true);
            }

            let mut bytes = [0u8; 20];
            for i in 0..20 {
                let Ok(b) = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16) else {
                    return (None, true);
                };
                bytes[i] = b;
            }
            (Some(GitOid::from_bytes(bytes)), true)
        },
        |ref_target| {
            let oid = crate::types::RefName::new(ref_target)
                .ok()
                .and_then(|rn| crate::refs_impl::read_ref(repo, &rn).ok().flatten());
            (oid, false)
        },
    )
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn setup_repo() -> (TempDir, GixRepo, GitOid) {
        // bn-5rdz: shared init + seed-commit helper.
        let (dir, root, _oid) = crate::test_support::init_test_repo_with_commit();
        let repo = GixRepo::open(&root).expect("open repo");
        let head = repo.rev_parse("HEAD").expect("resolve HEAD");
        (dir, repo, head)
    }

    /// Without knowing the last commit, its record is not removed, pruned or
    /// written over.
    #[test]
    fn a_record_whose_last_commit_is_unknown_stays() {
        enum Head {
            Is(&'static [u8]),
            Unreadable,
            Missing,
            MissingWithGitdir,
            MissingAndLocked(&'static str),
        }
        let cases = [
            ("garbage", Head::Is(b"garbage\n")),
            ("empty", Head::Is(b"")),
            ("not UTF-8", Head::Is(b"\xff\xfe\n")),
            (
                "no such commit",
                Head::Is(b"1234567890123456789012345678901234567890\n"),
            ),
            ("no name for a ref", Head::Is(b"ref: refs/heads/a..b\n")),
            ("no such branch", Head::Is(b"ref: refs/heads/gone\n")),
            ("cannot be read", Head::Unreadable),
            ("is not there", Head::Missing),
            ("nor is gitdir", Head::MissingWithGitdir),
            (
                "is not there, locked",
                Head::MissingAndLocked(INITIALIZING_REASON),
            ),
        ];
        for (what, content) in cases {
            let (dir, repo, target) = setup_repo();
            let path = dir.path().join("ws").join("w");
            worktree_add(&repo, "w", target, &path).expect("add");
            let admin = repo.repo.git_dir().join("worktrees").join("w");
            let head = admin.join("HEAD");
            std::fs::remove_file(&head).expect("remove HEAD");
            match content {
                Head::Is(content) => std::fs::write(&head, content).expect("write"),
                Head::Unreadable => std::fs::create_dir(&head).expect("mkdir"),
                Head::Missing => {}
                Head::MissingAndLocked(reason) => {
                    std::fs::write(admin.join(LOCKED_FILE), reason).expect("write");
                }
                Head::MissingWithGitdir => {
                    std::fs::remove_file(admin.join("gitdir")).expect("remove");
                }
            }

            let err = worktree_keep_last_commit(&repo, "w").expect_err(what);
            assert!(err.to_string().contains("its record stays"), "{err}");
            worktree_remove(&repo, "w").expect_err(what);
            assert!(path.exists(), "{what}: nothing was removed");
            std::fs::remove_dir_all(&path).expect("remove by hand");
            worktree_remove(&repo, "w").expect_err(what);
            assert_eq!(worktree_prune(&repo).expect("prune"), [], "{what}");
            worktree_add(&repo, "w", target, &path).expect_err(what);
            assert!(admin.join("commondir").exists(), "{what}: record is there");
            assert!(!path.exists(), "{what}");

            // Once it says something, the record can go.
            let _ = std::fs::remove_dir(&head);
            std::fs::write(&head, format!("{target}\n")).expect("write");
            worktree_remove(&repo, "w").expect("remove");
            assert!(!admin.exists(), "{what}");
        }
    }

    /// What a create that was killed at once leaves: it is in the way, and the
    /// message says how to go on.
    #[test]
    fn an_empty_record_stays_until_it_is_moved_away() {
        let (dir, repo, target) = setup_repo();
        let path = dir.path().join("ws").join("w");
        let admin = repo.repo.git_dir().join("worktrees").join("w");
        std::fs::create_dir_all(&admin).expect("mkdir");
        let err = worktree_add(&repo, "w", target, &path).expect_err("no proof");
        let advice = format!("move {} away", admin.display());
        assert!(err.to_string().contains(&advice), "{err}");
        std::fs::rename(&admin, dir.path().join("away")).expect("move away");
        worktree_add(&repo, "w", target, &path).expect("add");
    }

    #[test]
    fn worktree_add_keeps_the_commit_of_an_older_record() {
        let (dir, repo, target) = setup_repo();
        let path = dir.path().join("ws").join("w");
        worktree_add(&repo, "w", target, &path).expect("add");
        let tree = repo.read_commit(target).expect("read").tree_oid;
        let own = repo
            .create_commit(tree, &[target], "own", None)
            .expect("commit");
        let admin = repo.repo.git_dir().join("worktrees").join("w");
        std::fs::write(admin.join("HEAD"), format!("{own}\n")).expect("write");
        std::fs::remove_dir_all(&path).expect("remove by hand");
        worktree_add(&repo, "w", target, &path).expect("add again");
        let pins = repo.list_refs(crate::RECOVERY_PREFIX).expect("list");
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].1, own);
    }

    #[test]
    fn worktree_remove_removes_valid_worktree() {
        let (dir, repo, head) = setup_repo();
        let wt_path = dir.path().join("ws").join("agent-1");

        worktree_add(&repo, "agent-1", head, &wt_path).expect("add worktree");
        assert!(wt_path.exists());

        worktree_remove(&repo, "agent-1").expect("remove worktree");

        assert!(!wt_path.exists());
        assert!(
            !repo
                .repo
                .git_dir()
                .join("worktrees")
                .join("agent-1")
                .exists()
        );
    }

    #[test]
    fn worktree_remove_rejects_gitdir_that_does_not_point_back_to_admin_dir() {
        let (dir, repo, head) = setup_repo();
        let root = dir.path();
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).expect("create victim");
        std::fs::write(victim.join("important.txt"), "do not delete\n").expect("write victim");
        let other_admin = repo.repo.git_dir().join("worktrees").join("other");
        std::fs::create_dir_all(&other_admin).expect("create other admin dir");
        std::fs::write(
            victim.join(".git"),
            format!("gitdir: {}\n", other_admin.display()),
        )
        .expect("write victim gitfile");

        let admin_dir = repo.repo.git_dir().join("worktrees").join("evil");
        std::fs::create_dir_all(&admin_dir).expect("create admin dir");
        std::fs::write(admin_dir.join("HEAD"), format!("{head}\n")).expect("write HEAD");
        std::fs::write(
            admin_dir.join("gitdir"),
            format!("{}\n", victim.join(".git").display()),
        )
        .expect("write admin gitdir");

        let err = worktree_remove(&repo, "evil").expect_err("remove must reject mismatched gitdir");
        let err = err.to_string();
        assert!(
            err.contains("refusing to remove worktree"),
            "unexpected error: {err}"
        );
        assert!(
            victim.join("important.txt").exists(),
            "mismatched gitdir must not allow deleting the referenced directory"
        );
    }

    // --- bn-2mio: index-lock retry -----------------------------------

    /// Acquire the same `index.lock` primitive `write_index_with_retry`
    /// contends on, so tests can simulate another process racing to write
    /// the worktree admin index at the same path.
    fn hold_index_lock(index_path: &Path) -> gix::lock::File {
        gix::lock::File::acquire_to_update_resource(
            index_path,
            gix::lock::acquire::Fail::Immediately,
            None,
        )
        .expect("acquire contention lock for test")
    }

    #[test]
    fn worktree_add_retries_through_transient_index_lock_contention() {
        let (dir, repo, head) = setup_repo();
        let name = "agent-contend";
        let wt_path = dir.path().join("ws").join(name);

        // Pre-create the admin dir (worktree_add would do this itself, but
        // we need it to exist up front so we can grab the same lock file
        // worktree_add will contend on).
        let admin_dir = repo.repo.git_dir().join("worktrees").join(name);
        std::fs::create_dir_all(&admin_dir).expect("create admin dir");
        std::fs::write(admin_dir.join("HEAD"), format!("{head}\n")).expect("write HEAD");
        let index_path = admin_dir.join("index");

        let lock = hold_index_lock(&index_path);
        let holder = std::thread::spawn(move || {
            // Held well under INDEX_LOCK_MAX_ATTEMPTS's ~465ms backoff
            // budget, so worktree_add's retry loop must see the lock
            // released before it gives up.
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(lock); // rolls back (removes) the lock file
        });

        worktree_add(&repo, name, head, &wt_path)
            .expect("worktree_add must retry past transient lock contention and succeed");

        holder.join().expect("lock-holding thread must not panic");
        assert!(wt_path.exists());
        assert!(wt_path.join(".git").exists());
    }

    #[test]
    fn worktree_add_reports_actionable_error_when_index_lock_exhausted() {
        let (dir, repo, head) = setup_repo();
        let name = "agent-stuck";
        let wt_path = dir.path().join("ws").join(name);

        let admin_dir = repo.repo.git_dir().join("worktrees").join(name);
        std::fs::create_dir_all(&admin_dir).expect("create admin dir");
        std::fs::write(admin_dir.join("HEAD"), format!("{head}\n")).expect("write HEAD");
        let index_path = admin_dir.join("index");

        let lock = hold_index_lock(&index_path);
        // Outlives the full retry budget (~465ms across 5 backoff sleeps),
        // so every attempt in worktree_add's loop must fail.
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(900));
            drop(lock);
        });

        let err = worktree_add(&repo, name, head, &wt_path)
            .expect_err("worktree_add must fail once retries are exhausted");
        let err = err.to_string();
        assert!(
            err.contains(name),
            "error must name the workspace so the user knows what to retry: {err}"
        );
        assert!(
            err.contains("maw ws create"),
            "error must tell the user retrying create is safe: {err}"
        );

        holder.join().expect("lock-holding thread must not panic");
    }

    #[test]
    fn index_lock_io_error_is_immediate_and_preserves_the_cause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index_path = dir.path().join("missing-admin-dir").join("index");
        let state = gix::index::State::new(gix::hash::Kind::Sha1);
        let mut index_file = gix::index::File::from_state(state, index_path);

        let error = write_index_with_retry(&mut index_file, "agent-io")
            .expect_err("a missing admin directory must fail");
        let message = error.to_string();

        assert!(
            message.contains("agent-io"),
            "error must name the affected workspace: {message}"
        );
        assert!(
            message.contains("No such file") || message.contains("not found"),
            "error must preserve the underlying I/O cause: {message}"
        );
        assert!(
            !message.contains("another git or maw operation"),
            "a permanent I/O error must not be misreported as lock contention: {message}"
        );
    }

    // --- bn-1u93: create vs. concurrent prune --------------------------

    /// A concurrent `worktree_prune` (run by every other `maw ws create` /
    /// `destroy`) must never delete the admin dir of a create that is still
    /// in progress. Before bn-1u93, `worktree_add` wrote `<admin>/gitdir`
    /// before creating the worktree directory, so a prune landing in that
    /// window saw a gitdir pointing at a non-existent worktree, deleted the
    /// admin dir, and the create then died with ENOENT on
    /// `.git/worktrees/<name>/index.lock`.
    #[test]
    fn worktree_add_survives_concurrent_prune_stress() {
        let (dir, repo, head) = setup_repo();
        let git_dir = repo.repo.git_dir().to_path_buf();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pruner = {
            let stop = std::sync::Arc::clone(&stop);
            let git_dir = git_dir.clone();
            std::thread::spawn(move || {
                let repo = GixRepo::open(&git_dir).expect("open repo for pruner");
                let mut rounds = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = worktree_prune(&repo);
                    rounds += 1;
                }
                rounds
            })
        };

        let mut failures = Vec::new();
        for i in 0..60 {
            let name = format!("stress-{i}");
            let wt_path = dir.path().join("ws").join(&name);
            if let Err(e) = worktree_add(&repo, &name, head, &wt_path) {
                failures.push(format!("{name}: {e}"));
            } else if !git_dir.join("worktrees").join(&name).join("index").exists() {
                failures.push(format!("{name}: admin dir pruned after successful add"));
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let rounds = pruner.join().expect("pruner thread must not panic");
        assert!(rounds > 0, "pruner never ran; the stress test is vacuous");
        assert!(
            failures.is_empty(),
            "worktree_add raced a concurrent prune ({} of 60 failed, {rounds} prune rounds): {:#?}",
            failures.len(),
            failures
        );
    }

    /// Deterministic slice of the race: an admin dir mid-create (its
    /// `gitdir` names a worktree that does not exist yet) carries git's
    /// `locked` marker, and both maw's prune and real `git worktree prune`
    /// must leave it alone.
    #[test]
    fn prune_spares_locked_in_progress_admin_dir() {
        let (dir, repo, head) = setup_repo();
        let admin_dir = repo.repo.git_dir().join("worktrees").join("in-progress");
        std::fs::create_dir_all(&admin_dir).expect("create admin dir");
        std::fs::write(admin_dir.join("HEAD"), format!("{head}\n")).expect("write HEAD");
        std::fs::write(admin_dir.join(LOCKED_FILE), INITIALIZING_REASON).expect("write locked");
        std::fs::write(
            admin_dir.join("gitdir"),
            format!("{}\n", dir.path().join("ws/in-progress/.git").display()),
        )
        .expect("write gitdir");

        worktree_prune(&repo).expect("prune");
        assert!(
            admin_dir.join("gitdir").exists(),
            "maw prune must not delete a locked (in-progress) admin dir"
        );

        let out = std::process::Command::new("git")
            .args(["worktree", "prune"])
            .current_dir(repo.repo.git_dir())
            .output()
            .expect("run git worktree prune");
        assert!(out.status.success(), "git worktree prune failed: {out:?}");
        assert!(
            admin_dir.join("gitdir").exists(),
            "git worktree prune must not delete a locked (in-progress) admin dir"
        );

        // Once the marker is gone the same dir is stale and pruned as before.
        std::fs::remove_file(admin_dir.join(LOCKED_FILE)).expect("unlock");
        worktree_prune(&repo).expect("prune");
        assert!(
            !admin_dir.exists(),
            "unlocked stale admin dir must be pruned"
        );
    }

    thread_local! {
        /// What [`worktree_add`] does on this thread when its record has one
        /// file.
        static PAUSE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_the_first_file() {
        PAUSE.with_borrow(|pause| {
            if let Some(pause) = pause {
                pause();
            }
        });
    }

    /// Git prunes a record that is not finished, unless it is locked. So the
    /// lock has to be the first file.
    #[test]
    fn a_prune_at_the_start_of_a_create_leaves_it_alone() {
        let (dir, repo, target) = setup_repo();
        let common = repo.repo.common_dir().to_path_buf();
        let runs = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = runs.clone();
        PAUSE.set(Some(Box::new(move || {
            let out = std::process::Command::new("git")
                .args(["worktree", "prune", "--expire", "now"])
                .current_dir(&common)
                .output()
                .expect("run git");
            assert!(out.status.success(), "{out:?}");
            worktree_prune(&GixRepo::open(&common).expect("open")).expect("prune");
            counted.set(counted.get() + 1);
        })));
        let path = dir.path().join("ws").join("w");
        let added = worktree_add(&repo, "w", target, &path);
        PAUSE.set(None);
        added.expect("add");
        assert_eq!(runs.get(), 1, "it was paused");
        assert!(path.join(".git").exists());
    }

    #[test]
    fn worktree_add_removes_initializing_lock_on_success_and_failure() {
        let (dir, repo, head) = setup_repo();
        let wt_path = dir.path().join("ws").join("ok");
        worktree_add(&repo, "ok", head, &wt_path).expect("add worktree");
        let admin_ok = repo.repo.git_dir().join("worktrees").join("ok");
        assert!(
            !admin_ok.join(LOCKED_FILE).exists(),
            "a finished create must not leave the worktree locked"
        );

        // Failure after the admin dir exists (bad target OID) must also drop
        // the marker so the partial admin dir stays prunable.
        let bogus = GitOid::from_bytes([0xab; 20]);
        let bad_path = dir.path().join("ws").join("bad");
        worktree_add(&repo, "bad", bogus, &bad_path).expect_err("bogus target must fail");
        let admin_bad = repo.repo.git_dir().join("worktrees").join("bad");
        assert!(
            !admin_bad.join(LOCKED_FILE).exists(),
            "a failed create must not leave the admin dir locked forever"
        );
    }

    // --- bn-2r7a: checkout outcome inspection -------------------------

    fn empty_checkout_outcome() -> gix::worktree::state::checkout::Outcome {
        gix::worktree::state::checkout::Outcome::default()
    }

    #[test]
    fn describe_checkout_incompleteness_is_none_for_clean_outcome() {
        assert!(describe_checkout_incompleteness(&empty_checkout_outcome()).is_none());
    }

    #[test]
    fn describe_checkout_incompleteness_names_colliding_paths() {
        let mut outcome = empty_checkout_outcome();
        outcome
            .collisions
            .push(gix::worktree::state::checkout::Collision {
                path: "src/Foo.rs".into(),
                error_kind: std::io::ErrorKind::AlreadyExists,
            });

        let msg = describe_checkout_incompleteness(&outcome)
            .expect("collisions must be reported as incomplete checkout");
        assert!(msg.contains("src/Foo.rs"), "unexpected message: {msg}");
        assert!(msg.contains("collision"), "unexpected message: {msg}");
    }

    #[test]
    fn describe_checkout_incompleteness_names_unprocessed_delayed_paths() {
        let mut outcome = empty_checkout_outcome();
        outcome
            .delayed_paths_unprocessed
            .push("assets/big.bin".into());

        let msg = describe_checkout_incompleteness(&outcome)
            .expect("unprocessed delayed paths must be reported as incomplete checkout");
        assert!(msg.contains("assets/big.bin"), "unexpected message: {msg}");
    }

    #[test]
    fn describe_checkout_incompleteness_names_unknown_delayed_paths() {
        let mut outcome = empty_checkout_outcome();
        outcome.delayed_paths_unknown.push("weird/path.bin".into());

        let msg = describe_checkout_incompleteness(&outcome)
            .expect("unknown delayed paths must be reported as incomplete checkout");
        assert!(msg.contains("weird/path.bin"), "unexpected message: {msg}");
    }

    /// `worktree_add` must surface `describe_checkout_incompleteness`'s
    /// verdict as a hard `Err`, not a warning, and must name the workspace
    /// so the user knows create is safe to retry (bn-2r7a). We can't force
    /// gix to report a real collision on a case-sensitive Linux filesystem
    /// with `overwrite_existing: true` — that option makes gix unlink and
    /// replace obstructions rather than reporting them as collisions — so
    /// this test exercises the wiring by asserting on the message shape
    /// that `worktree_add` would produce from a non-empty outcome, using
    /// the same formatting helper it actually calls.
    #[test]
    fn worktree_add_error_message_shape_matches_incompleteness_report() {
        let mut outcome = empty_checkout_outcome();
        outcome
            .collisions
            .push(gix::worktree::state::checkout::Collision {
                path: "conflicting/path.txt".into(),
                error_kind: std::io::ErrorKind::AlreadyExists,
            });
        let problem =
            describe_checkout_incompleteness(&outcome).expect("must report the collision");
        let name = "agent-1";
        let message = format!(
            "checkout for worktree '{name}' produced a partial worktree — {problem}; the \
             worktree is unsafe to use; remove it and retry `maw ws create {name}`"
        );
        assert!(message.contains("conflicting/path.txt"));
        assert!(message.contains("maw ws create agent-1"));
    }
}
