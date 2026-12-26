//! Git worktree backend implementation.
//!
//! Implements [`WorkspaceBackend`] using `git worktree` for workspace
//! isolation. Each workspace is a detached worktree under `ws/<name>/`.

use std::fmt;
use std::path::{Path, PathBuf};
// `std::process::Command` is only used in test fixtures (#[cfg(test)] mod
// tests below); the production code now goes through the maw-git GitRepo
// trait. Keep the import test-gated so the production build stays free of
// process-spawning machinery (bn-p5z5).
#[cfg(test)]
use std::process::Command;

use super::{SnapshotResult, WorkspaceBackend, WorkspaceStatus};
use crate::config::ManifoldConfig;
use crate::model::types::{
    EpochId, GitOid, WorkspaceId, WorkspaceInfo, WorkspaceMode, WorkspaceState,
};
use crate::refs as manifold_refs;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors from the git worktree backend.
#[derive(Debug)]
pub enum GitBackendError {
    /// A git command failed.
    GitCommand {
        command: String,
        stderr: String,
        exit_code: Option<i32>,
    },
    /// An I/O error occurred.
    Io(std::io::Error),
    /// Workspace not found.
    NotFound { name: String },
    /// Feature not yet implemented.
    #[allow(dead_code)]
    NotImplemented(&'static str),
}

impl fmt::Display for GitBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitCommand {
                command,
                stderr,
                exit_code,
            } => {
                write!(f, "`{command}` failed")?;
                if let Some(code) = exit_code {
                    write!(f, " (exit code {code})")?;
                }
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::NotFound { name } => write!(f, "workspace '{name}' not found"),
            Self::NotImplemented(method) => write!(f, "{method} not yet implemented"),
        }
    }
}

impl std::error::Error for GitBackendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for GitBackendError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

// ---------------------------------------------------------------------------
// GitWorktreeBackend
// ---------------------------------------------------------------------------

/// A workspace backend implementation using `git worktree`.
pub struct GitWorktreeBackend {
    /// The root directory of the repository (where .git is).
    root: PathBuf,
    /// Git repository handle for structured git operations.
    repo: Box<dyn maw_git::GitRepo>,
}

// ---------------------------------------------------------------------------
// OID conversion helpers (maw-core GitOid ↔ maw-git GitOid)
// ---------------------------------------------------------------------------

/// Map a `maw_git::GitError` to a `GitBackendError`.
fn map_git_error(context: &str, err: &maw_git::GitError) -> GitBackendError {
    GitBackendError::GitCommand {
        command: context.to_owned(),
        stderr: err.to_string(),
        exit_code: None,
    }
}

/// Open a `GixRepo` at a given worktree path.
fn open_repo_at(path: &Path) -> Result<Box<dyn maw_git::GitRepo>, GitBackendError> {
    maw_git::GixRepo::open(path)
        .map(|r| Box::new(r) as Box<dyn maw_git::GitRepo>)
        .map_err(|e| GitBackendError::GitCommand {
            command: format!("open repo at {}", path.display()),
            stderr: e.to_string(),
            exit_code: None,
        })
}

impl GitWorktreeBackend {
    /// Create a new `GitWorktreeBackend`.
    ///
    /// Opens a `GixRepo` at the given root. Panics if the repo cannot be opened.
    ///
    /// # Panics
    ///
    /// Panics if `root` is not a git repository.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        let repo = open_repo_at(&root)
            .unwrap_or_else(|e| panic!("failed to open git repo at {}: {e}", root.display()));
        Self { root, repo }
    }

    /// Create a new `GitWorktreeBackend` with a provided `GitRepo` implementation.
    ///
    /// Useful for testing with mock implementations.
    #[cfg(test)]
    #[must_use]
    pub fn with_repo(root: PathBuf, repo: Box<dyn maw_git::GitRepo>) -> Self {
        Self { root, repo }
    }

    /// Get the directory where workspaces are stored.
    ///
    /// Layout-aware: v2 → `<root>/ws/`, consolidated → `<root>/.maw/workspaces/`
    /// (T3.2 / bn-2sw3).
    fn workspaces_dir(&self) -> PathBuf {
        let flavor = crate::model::layout::LayoutFlavor::detect_with_env(&self.root);
        flavor.workspaces_dir(&self.root)
    }

    /// Run a git command in a specific directory and return stdout.
    ///
    /// Test-only fixture helper: tests use this to invoke the real `git`
    /// binary to set up scenarios (e.g. advancing the epoch ref). Production
    /// code does not spawn `git` subprocesses (bn-p5z5).
    #[cfg(test)]
    fn git_stdout_in(dir: &std::path::Path, args: &[&str]) -> Result<String, GitBackendError> {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .map_err(GitBackendError::Io)?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(GitBackendError::GitCommand {
                command: format!("git {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
                exit_code: output.status.code(),
            })
        }
    }

    /// Get the current epoch from `refs/manifold/epoch/current`, if it exists.
    ///
    /// Returns `None` if the ref doesn't exist (e.g., Manifold not yet initialized).
    fn current_epoch_opt(&self) -> Option<EpochId> {
        let ref_name = maw_git::RefName::new(manifold_refs::EPOCH_CURRENT).ok()?;
        let git_oid = self.repo.read_ref(&ref_name).ok()??;
        let oid_str = git_oid.to_string();
        EpochId::new(&oid_str).ok()
    }

    /// Get the workspace's per-workspace baseline OID from
    /// `refs/manifold/epoch/ws/<name>`, if the ref exists.
    ///
    /// This is the commit the workspace was created from (or advanced to by
    /// sync / auto-rebase); used as the diff base for `snapshot()` so that
    /// branch-attached-target work flows correctly diff against their actual
    /// starting tree rather than the lagging global epoch (bn-3bl2).
    fn workspace_baseline_opt(&self, name: &WorkspaceId) -> Option<String> {
        let ref_str = manifold_refs::workspace_epoch_ref(name.as_str());
        let ref_name = maw_git::RefName::new(&ref_str).ok()?;
        let git_oid = self.repo.read_ref(&ref_name).ok()??;
        Some(git_oid.to_string())
    }

    /// Returns true if `ancestor` is an ancestor of (or equal to) `descendant`.
    ///
    /// Returns `false` on any error (e.g., unparseable OID).
    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        let Ok(a) = ancestor.parse::<maw_git::GitOid>() else {
            return false;
        };
        let Ok(d) = descendant.parse::<maw_git::GitOid>() else {
            return false;
        };
        self.repo.is_ancestor(a, d).unwrap_or(false)
    }

    /// Count how many commits are reachable from `to_oid` but not from `from_oid`.
    ///
    /// Used to determine how many epoch advancements a workspace is behind.
    /// Returns `None` on error (e.g., either OID is not parseable or
    /// unreachable).
    fn count_commits_between(&self, from_oid: &str, to_oid: &str) -> Option<u32> {
        let from = from_oid.parse::<maw_git::GitOid>().ok()?;
        let to = to_oid.parse::<maw_git::GitOid>().ok()?;
        self.repo.count_commits_between(from, to).ok()
    }

    /// Whether Level 1 workspace refs are enabled in `.manifold/config.toml`.
    ///
    /// Missing config or parse/load failures fall back to enabled.
    fn git_compat_refs_enabled(&self) -> bool {
        ManifoldConfig::load_for_root(&self.root)
            .map_or(true, |resolved| resolved.config.workspace.git_compat_refs)
    }

    /// Refresh `refs/manifold/ws/<name>` to point at a commit representing the
    /// current workspace state.
    ///
    /// Uses [`maw_git::GitRepo::worktree_state_commit`] to lazily materialize
    /// a commit that captures both index and working-tree changes (including
    /// untracked files) — the same semantics as `git stash create`. When the
    /// workspace is clean, the ref is set to `HEAD`.
    fn refresh_workspace_state_ref(
        &self,
        name: &WorkspaceId,
        ws_path: &Path,
    ) -> Result<(), GitBackendError> {
        if !self.git_compat_refs_enabled() {
            return Ok(());
        }

        let ref_name = manifold_refs::workspace_state_ref(name.as_str());

        // Materialize the worktree state via the gix-backed primitive.
        // Returns None for a clean worktree; in that case fall back to HEAD
        // so the ref always exists once we've gotten this far.
        let ws_repo = open_repo_at(ws_path)?;
        let materialized = if let Some(oid) = ws_repo
            .worktree_state_commit("workspace state")
            .map_err(|e| map_git_error("worktree state commit", &e))?
        {
            oid.to_string()
        } else {
            let head_oid = ws_repo
                .rev_parse("HEAD")
                .map_err(|e| map_git_error("rev-parse HEAD", &e))?;
            head_oid.to_string()
        };

        let oid = GitOid::new(&materialized).map_err(|e| GitBackendError::GitCommand {
            command: "worktree-state-commit / rev-parse HEAD".to_owned(),
            stderr: format!("invalid OID while materializing workspace ref: {e}"),
            exit_code: None,
        })?;

        manifold_refs::write_ref(&self.root, &ref_name, &oid).map_err(|e| {
            GitBackendError::GitCommand {
                command: format!("update-ref {ref_name} {}", oid.as_str()),
                stderr: e.to_string(),
                exit_code: None,
            }
        })
    }

    /// See [`manifold_refs::keep_last_commit`].
    fn keep_last_commit(&self, name: &WorkspaceId) -> Result<(), GitBackendError> {
        manifold_refs::keep_last_commit(&self.root, name.as_str())
            .map(|_| ())
            .map_err(|e| GitBackendError::GitCommand {
                command: format!("keep the last commit of '{name}'"),
                stderr: e.to_string(),
                exit_code: None,
            })
    }
}

impl WorkspaceBackend for GitWorktreeBackend {
    type Error = GitBackendError;

    fn create(&self, name: &WorkspaceId, epoch: &EpochId) -> Result<WorkspaceInfo, Self::Error> {
        let path = self.workspace_path(name);

        // Idempotency: if valid workspace exists, return it
        if self.exists(name) {
            return Ok(WorkspaceInfo {
                id: name.clone(),
                path,
                epoch: epoch.clone(),
                state: WorkspaceState::Active,
                mode: WorkspaceMode::default(),
                commits_ahead: 0,
            });
        }

        // An earlier workspace of this name can have left something.
        self.keep_last_commit(name)?;

        // Cleanup: if directory exists but not a valid workspace, remove it
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }

        // Cleanup: if git thinks it exists but directory is gone (prune).
        // Best-effort: ignore errors so a healthy create flow is not blocked
        // by an unrelated prune failure.
        let _ = self.repo.worktree_prune();

        // Ensure parent directory exists
        let ws_dir = self.workspaces_dir();
        std::fs::create_dir_all(&ws_dir)?;

        // Create the worktree via GitRepo trait
        let target_oid =
            epoch
                .as_str()
                .parse::<maw_git::GitOid>()
                .map_err(|e| GitBackendError::GitCommand {
                    command: "worktree add (parse epoch OID)".to_owned(),
                    stderr: e.to_string(),
                    exit_code: None,
                })?;

        if let Err(e) = self.repo.worktree_add(name.as_str(), target_oid, &path) {
            // Clean up partial state
            if path.exists() {
                let _ = std::fs::remove_dir_all(&path);
            }
            return Err(map_git_error("worktree add", &e));
        }

        // Record the creation epoch so status() can distinguish
        // "HEAD advanced because the agent committed" from "HEAD is the epoch".
        let epoch_ref = manifold_refs::workspace_epoch_ref(name.as_str());
        let epoch_oid = GitOid::new(epoch.as_str()).map_err(|e| GitBackendError::GitCommand {
            command: "record workspace epoch".to_owned(),
            stderr: format!("invalid epoch OID: {e}"),
            exit_code: None,
        })?;
        manifold_refs::write_ref(&self.root, &epoch_ref, &epoch_oid).map_err(|e| {
            GitBackendError::GitCommand {
                command: format!("git update-ref {epoch_ref}"),
                stderr: e.to_string(),
                exit_code: None,
            }
        })?;

        Ok(WorkspaceInfo {
            id: name.clone(),
            path,
            epoch: epoch.clone(),
            state: WorkspaceState::Active,
            mode: WorkspaceMode::default(),
            commits_ahead: 0,
        })
    }

    /// Destroy a workspace by removing its git worktree.
    ///
    /// This is atomic and idempotent:
    /// - If the workspace doesn't exist (already destroyed), returns Ok(()).
    /// - Step 1: `git worktree remove --force <path>` (handles dirty worktrees)
    /// - Step 2: If that fails, remove the directory manually and prune.
    /// - Step 3: `git worktree prune` to clean up stale references.
    ///
    /// Each step is individually idempotent, so a crash at any point can be
    /// retried safely.
    fn destroy(&self, name: &WorkspaceId) -> Result<(), Self::Error> {
        let path = self.workspace_path(name);

        // Step 0 (bn-2rwzt): the last commit stays on a ref, or nothing goes.
        // The steps below carry on whatever fails.
        self.keep_last_commit(name)?;

        // Step 1: Try to remove via GitRepo trait
        if path.exists()
            && let Err(_e) = self.repo.worktree_remove(name.as_str())
        {
            // Step 2: If worktree_remove fails, fall back to manual cleanup.
            // This handles cases where the worktree is in a broken state.
            if path.exists() {
                std::fs::remove_dir_all(&path)?;
            }
        }

        // Step 3: Prune stale worktree entries. This cleans up the
        // .git/worktrees/<name> administrative directory even if
        // the worktree directory was removed out of band.
        let _ = self.repo.worktree_prune();

        // Prune every ref owned by this workspace. Iterates the single
        // source of truth in `manifold_refs::workspace_owned_refs` so that
        // adding a new ref kind is a one-line change there — not a hunt
        // through every lifecycle callsite (bn-3kcp).
        //
        // What this covers today:
        //   - Level 1 materialized workspace state ref (`refs/manifold/ws/<name>`)
        //   - Per-workspace creation epoch ref (`refs/manifold/epoch/ws/<name>`)
        //   - Oplog head ref (`refs/manifold/head/<name>`) — bn-3h90. Leaving
        //     this behind causes a recreate with the same name to inherit the
        //     destroyed workspace's op-log chain, including checkpoint
        //     annotations that reference patch-set blobs from the now-dead
        //     snapshot. Subsequent merges then spam "op log read error: not
        //     found: blob <oid>" warnings.
        //
        // Recovery is unaffected — destroy records and snapshots live under
        // the separate `refs/manifold/recovery/<name>/` namespace
        // (`workspace_recovery_refs_prefix`), which is intentionally
        // excluded from `workspace_owned_refs`.
        for ref_name in manifold_refs::workspace_owned_refs(name.as_str()) {
            let _ = manifold_refs::delete_ref(&self.root, &ref_name);
        }

        Ok(())
    }

    /// List all workspaces managed by this backend.
    ///
    /// Parses `git worktree list --porcelain` and filters to worktrees directly
    /// under the `ws/` directory. The main worktree (repo root) and any
    /// non-`ws/` worktrees are excluded.
    ///
    /// Staleness is determined by comparing each workspace's HEAD against
    /// `refs/manifold/epoch/current`. If the epoch ref doesn't exist
    /// (Manifold not yet initialized), all workspaces are reported as Active.
    fn list(&self) -> Result<Vec<WorkspaceInfo>, Self::Error> {
        let worktrees = self
            .repo
            .worktree_list()
            .map_err(|e| map_git_error("worktree list", &e))?;
        let current_epoch = self.current_epoch_opt();
        let ws_dir = self.workspaces_dir();

        let mut infos = Vec::new();

        for wt in worktrees {
            let path = wt.path;

            // Skip worktrees without a HEAD (broken state).
            let Some(head_git_oid) = wt.head_oid else {
                continue;
            };

            // Only include workspaces directly under ws/ (e.g., ws/agent-1).
            let Ok(rel) = path.strip_prefix(&ws_dir) else {
                continue;
            };

            // Exactly one path component (ws/<name>, not ws/<a>/<b>).
            let components: Vec<_> = rel.components().collect();
            if components.len() != 1 {
                continue;
            }
            let Some(name_str) = components[0].as_os_str().to_str() else {
                continue;
            };

            let Ok(id) = WorkspaceId::new(name_str) else {
                // Non-conforming directory name (e.g., uppercase); skip.
                continue;
            };

            let head_str = head_git_oid.to_string();
            let Ok(head_epoch) = EpochId::new(&head_str) else {
                // Invalid OID (e.g., detached with no commits); skip.
                continue;
            };

            // Resolve the base epoch: prefer the recorded per-workspace epoch
            // ref (set at creation time), falling back to HEAD for backward
            // compat with workspaces created before the ref was introduced.
            let epoch_ref = manifold_refs::workspace_epoch_ref(name_str);
            let epoch = match manifold_refs::read_ref(&self.root, &epoch_ref) {
                Ok(Some(oid)) => EpochId::new(oid.as_str()).unwrap_or_else(|_| head_epoch.clone()),
                _ => head_epoch.clone(),
            };

            // Use ancestry to distinguish cases:
            //   1. Workspace HEAD == epoch                  → Active, 0 commits ahead
            //   2. Epoch IS ancestor of HEAD (ahead)        → Active, N commits ahead (has work)
            //   3. Epoch NOT ancestor of HEAD (behind/diverged) → Stale, M commits behind
            //
            // The old equality check treated case 2 as Stale {behind_epochs: 0},
            // causing maw ws sync --all to wipe committed work.
            //
            // Note: staleness is checked against `epoch` (creation epoch), not
            // HEAD, because HEAD may have advanced via agent commits.
            //
            // bn-1qtj: before the normal stale/active decision, look for a
            // lagging epoch ref. The ref can be stale (pointing to an older OID
            // than `current`) while HEAD is already AT or PAST the current epoch
            // — this happens when a previous `sync_worktree_to_epoch_inner`
            // successfully checked out HEAD but then failed to write the epoch
            // ref. In that state ALL THREE conditions hold:
            //   (1) epoch (from the ref) is an ancestor of current (ref LAGS)
            //   (2) head_epoch == current OR is_ancestor(current, head_epoch)
            //       (HEAD is already at/past the current epoch)
            //   (3) epoch != current (so there's something to repair)
            //
            // Condition (1) is the critical gate. Without it the self-heal would
            // also fire for the legitimate "workspace baseline is ahead of the
            // global epoch" case (e.g. branch-attached workspaces created from a
            // commit beyond the current epoch), silently rewriting that forward
            // baseline back to `current` and breaking committed-deletion capture.
            //
            // Do NOT self-heal when HEAD is genuinely below the current epoch
            // (the normal stale+ahead case) — that requires a real sync.
            let epoch = if let Some(current) = &current_epoch {
                if epoch != *current
                    // (1) Epoch ref points to an ancestor of current → ref lags.
                    && self.is_ancestor(epoch.as_str(), current.as_str())
                    // (2) HEAD is already at or past the current epoch.
                    && (head_epoch == *current
                        || self.is_ancestor(current.as_str(), head_epoch.as_str()))
                {
                    // Epoch ref lags but HEAD is at/past the current epoch:
                    // `current` is the base. The ref itself is repaired by
                    // `status()`, i.e. by a command about this workspace. A
                    // merge lists every workspace and must not write to one
                    // that is not part of it (bn-1gy5s).
                    current.clone()
                } else {
                    epoch
                }
            } else {
                epoch
            };

            let (state, commits_ahead) = match &current_epoch {
                Some(current) if epoch == *current => {
                    // Workspace is at the current epoch; count agent commits.
                    let ahead = if head_epoch == epoch {
                        0
                    } else {
                        self.count_commits_between(epoch.as_str(), head_epoch.as_str())
                            .unwrap_or(1)
                    };
                    (WorkspaceState::Active, ahead)
                }
                Some(current) => {
                    if self.is_ancestor(current.as_str(), epoch.as_str()) {
                        let ahead = self
                            .count_commits_between(current.as_str(), head_epoch.as_str())
                            .unwrap_or(1);
                        (WorkspaceState::Active, ahead)
                    } else {
                        let behind = self
                            .count_commits_between(epoch.as_str(), current.as_str())
                            .unwrap_or(1);
                        (
                            WorkspaceState::Stale {
                                behind_epochs: behind,
                            },
                            0,
                        )
                    }
                }
                None => (WorkspaceState::Active, 0),
            };

            infos.push(WorkspaceInfo {
                id,
                path,
                epoch,
                state,
                mode: WorkspaceMode::default(),
                commits_ahead,
            });
        }

        Ok(infos)
    }

    /// Get the current status of a workspace.
    ///
    /// Reports dirty files (modified, added, deleted, untracked) by running
    /// `git status --porcelain` inside the worktree directory.
    ///
    /// Staleness is determined by comparing the workspace's HEAD (the epoch
    /// it was created at) against `refs/manifold/epoch/current`.
    fn status(&self, name: &WorkspaceId) -> Result<WorkspaceStatus, Self::Error> {
        let ws_path = self.workspace_path(name);

        if !ws_path.exists() {
            return Err(GitBackendError::NotFound {
                name: name.as_str().to_owned(),
            });
        }

        // Resolve the base epoch: prefer the recorded per-workspace epoch ref
        // (set at creation time), falling back to HEAD for backward compat
        // with workspaces created before this ref was introduced.
        //
        // The per-workspace epoch ref is critical because agents may commit
        // inside a workspace, advancing HEAD beyond the creation epoch. Using
        // HEAD as base_epoch would hide those committed changes from both the
        // patchset guard and the pre-destroy capture.
        //
        // bn-1qtj: also read HEAD here so the self-heal path can repair a
        // lagging epoch ref when the workspace already sits at/past the
        // current epoch.
        let ws_repo_for_head = open_repo_at(&ws_path)?;
        let head_oid = ws_repo_for_head
            .rev_parse("HEAD")
            .map_err(|e| map_git_error("rev-parse HEAD", &e))?;
        let head_str = head_oid.to_string();

        let epoch_ref = manifold_refs::workspace_epoch_ref(name.as_str());
        let recorded = manifold_refs::read_ref(&self.root, &epoch_ref)
            .ok()
            .flatten()
            .and_then(|oid| EpochId::new(oid.as_str()).ok());

        let base_epoch = if let Some(rec) = recorded {
            rec
        } else {
            // Fallback: use HEAD (correct for workspaces without commits).
            EpochId::new(&head_str).map_err(|e| GitBackendError::GitCommand {
                command: "rev-parse HEAD".to_owned(),
                stderr: format!("invalid OID from HEAD: {e}"),
                exit_code: None,
            })?
        };

        // Collect dirty files: staged + tracked modifications + untracked.
        // Must be HEAD→worktree (not index→worktree): the plain `status()`
        // omits staged-but-not-re-edited files, so `maw ws status`/`list`
        // would under-report dirtiness and a sync/destroy safety gate could
        // miss staged work. `status_head_to_worktree` is the true
        // `git status --porcelain` set the legacy implementation parsed.
        let ws_repo_for_status = open_repo_at(&ws_path)?;
        let dirty_files: Vec<PathBuf> = ws_repo_for_status
            .status_head_to_worktree()
            .map_err(|e| map_git_error("status", &e))?
            .into_iter()
            .map(|entry| PathBuf::from(entry.path))
            .collect();

        // Stale = the workspace's recorded base epoch is behind/diverged from
        // the current epoch.
        //
        // IMPORTANT: compare against `base_epoch` (workspace creation/sync epoch),
        // not HEAD. HEAD may have moved to a target branch tip (e.g. explicit
        // merge target updates) while the workspace base epoch ref still lags.
        // Using HEAD here can disagree with `list()` state computation and
        // produce contradictory UX (`status` says stale but `sync` says up to date,
        // or vice versa).
        //
        // bn-1qtj: self-heal a lagging epoch ref. If the recorded base epoch
        // differs from the current epoch BUT HEAD is already at or past the
        // current epoch (i.e., the ref failed to be written during a previous
        // sync), repair the ref and report the workspace as NOT stale.
        //
        // Three conditions must ALL hold (same logic as `list()`):
        //   (1) base_epoch is an ancestor of current → the ref LAGS (not ahead)
        //   (2) HEAD is at or past the current epoch
        //   (3) base_epoch != current (there's something to repair)
        //
        // Without (1), the heal would also fire for workspaces whose baseline
        // is legitimately ahead of the global epoch (branch-attached targets),
        // corrupting their per-workspace baseline ref.
        let current_opt = self.current_epoch_opt();
        let base_epoch = if let Some(ref current) = current_opt {
            if base_epoch != *current
                // (1) base_epoch is strictly older than current.
                && self.is_ancestor(base_epoch.as_str(), current.as_str())
                // (2) HEAD is already at or past current.
                && (head_str == current.as_str() || self.is_ancestor(current.as_str(), &head_str))
            {
                // Ref lags but workspace HEAD is at/past current epoch — self-heal.
                tracing::debug!(
                    workspace = %name.as_str(),
                    stale_ref = %base_epoch,
                    current = %current,
                    head = %head_str,
                    "status: self-healing lagging epoch ref"
                );
                if let Ok(repair_oid) = GitOid::new(current.as_str()) {
                    let _ = manifold_refs::write_ref(&self.root, &epoch_ref, &repair_oid);
                }
                current.clone()
            } else {
                base_epoch
            }
        } else {
            base_epoch
        };

        let is_stale = current_opt.is_some_and(|current| {
            if base_epoch == current {
                return false;
            }
            // Not stale only when current epoch is ancestor of the workspace base.
            !self.is_ancestor(current.as_str(), base_epoch.as_str())
        });

        Ok(WorkspaceStatus::new(
            base_epoch.into(),
            dirty_files,
            is_stale,
        ))
    }

    /// Scan a workspace's working directory for changes relative to the base epoch.
    ///
    /// Detects added, modified, and deleted files by comparing the workspace's
    /// working tree against the epoch commit. Also picks up untracked files
    /// as additions.
    ///
    /// # Implementation
    ///
    /// The diff base is the **workspace's per-workspace baseline**
    /// (`refs/manifold/epoch/ws/<name>`), NOT the workspace's HEAD. Agents may
    /// commit changes inside a workspace, which advances HEAD beyond the
    /// baseline. If we diffed against HEAD, those committed changes would be
    /// invisible and the merge engine would see an empty workspace.
    ///
    /// bn-3bl2: prior versions diffed against the **global** epoch ref
    /// (`refs/manifold/epoch/current`), which is fine when the workspace's
    /// baseline equals the global epoch but silently loses changes when they
    /// diverge — the canonical shape being a cleanup workspace created from a
    /// branch-attached merge target. There, files were introduced into the
    /// target (and the workspace's baseline) without advancing the global
    /// epoch; when the cleanup workspace committed `git rm <file>`, the diff
    /// against the global epoch (which never had the file) showed no change,
    /// and the deletion was silently dropped at merge time.
    ///
    /// Resolution order: per-workspace baseline → global epoch → HEAD.
    ///
    /// 1. `git diff --name-status <baseline>` — all changes (committed + uncommitted)
    /// 2. `git ls-files --others --exclude-standard` — untracked files
    fn snapshot(&self, name: &WorkspaceId) -> Result<SnapshotResult, Self::Error> {
        let ws_path = self.workspace_path(name);
        if !ws_path.exists() {
            return Err(GitBackendError::NotFound {
                name: name.as_str().to_owned(),
            });
        }

        // Prefer the workspace's per-workspace baseline ref (set at creation,
        // advanced by sync / auto-rebase); fall back to the global epoch for
        // legacy workspaces created before the per-workspace ref existed; and
        // finally to HEAD if neither ref is set (pre-Manifold compat).
        let ws_repo = open_repo_at(&ws_path)?;
        let base_oid = if let Some(ws_baseline) = self.workspace_baseline_opt(name) {
            ws_baseline
        } else if let Some(epoch) = self.current_epoch_opt() {
            epoch.as_str().to_owned()
        } else {
            let head = ws_repo
                .rev_parse("HEAD")
                .map_err(|e| map_git_error("rev-parse HEAD", &e))?;
            head.to_string()
        };

        // 1+2. All changes (committed + working tree) relative to the base,
        // plus untracked files. Replaces the legacy
        //   git diff --name-status <base>
        //   git ls-files --others --exclude-standard
        // pipeline with a single gix-backed primitive that unions tree-diff
        // (base→HEAD) with status (HEAD→worktree, incl. untracked).
        let base_git_oid =
            base_oid
                .parse::<maw_git::GitOid>()
                .map_err(|e| GitBackendError::GitCommand {
                    command: "diff base parse".to_owned(),
                    stderr: format!("invalid base OID '{base_oid}': {e}"),
                    exit_code: None,
                })?;
        let pairs = ws_repo
            .diff_name_status_pairs(base_git_oid)
            .map_err(|e| map_git_error("diff_name_status_pairs", &e))?;

        let mut added: Vec<PathBuf> = pairs.added.into_iter().map(PathBuf::from).collect();
        let mut modified: Vec<PathBuf> = pairs.modified.into_iter().map(PathBuf::from).collect();
        let mut deleted: Vec<PathBuf> = pairs.deleted.into_iter().map(PathBuf::from).collect();

        // Deduplicate (BTreeSet inside the primitive already sorts/dedups,
        // but keep the explicit guard for the conversion boundary).
        added.sort();
        added.dedup();
        modified.sort();
        modified.dedup();
        deleted.sort();
        deleted.dedup();

        // Lazily materialize Level 1 workspace state ref for git inspection.
        self.refresh_workspace_state_ref(name, &ws_path)?;

        Ok(SnapshotResult::new(added, modified, deleted))
    }

    fn workspace_path(&self, name: &WorkspaceId) -> PathBuf {
        self.workspaces_dir().join(name.as_str())
    }

    fn exists(&self, name: &WorkspaceId) -> bool {
        let path = self.workspace_path(name);
        if !path.exists() {
            return false;
        }

        // Check if git worktree list knows about it
        if let Ok(worktrees) = self.repo.worktree_list() {
            for wt in worktrees {
                if wt.path == path {
                    return true;
                }
            }
        }

        false
    }
}

// ---------------------------------------------------------------------------
// Porcelain parsers
// ---------------------------------------------------------------------------

/// A single entry from `git worktree list --porcelain`.
#[cfg(test)]
#[derive(Debug, Default)]
struct WorktreeEntry {
    /// Absolute path to the worktree.
    path: String,
    /// HEAD commit OID (40 hex chars), or `None` if the worktree has no commits.
    head: Option<String>,
    /// Branch name (e.g., `"refs/heads/main"`), or `None` if detached.
    #[allow(dead_code)]
    branch: Option<String>,
}

/// Parse the `--porcelain` output of `git worktree list`.
///
/// Format (one blank line between entries):
/// ```text
/// worktree /absolute/path
/// HEAD <40-char-oid>
/// branch refs/heads/main      ← or "detached"
///
/// worktree /other/path
/// ...
/// ```
#[cfg(test)]
fn parse_worktree_porcelain(raw: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current = WorktreeEntry::default();
    let mut in_entry = false;

    for line in raw.lines() {
        if line.is_empty() {
            if in_entry && !current.path.is_empty() {
                entries.push(current);
                current = WorktreeEntry::default();
                in_entry = false;
            }
            continue;
        }

        if let Some(path) = line.strip_prefix("worktree ") {
            current.path = path.trim().to_owned();
            in_entry = true;
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            current.head = Some(head.trim().to_owned());
        } else if let Some(branch) = line.strip_prefix("branch ") {
            current.branch = Some(branch.trim().to_owned());
        }
        // "detached" line: no branch, already handled by leaving branch as None
    }

    // Flush the last entry (no trailing blank line).
    if in_entry && !current.path.is_empty() {
        entries.push(current);
    }

    entries
}

/// Parse `git status --porcelain` v1 output to extract dirty file paths.
///
/// Each non-empty line has the format `XY path` where `X` is the index
/// status, `Y` is the working-tree status, and the path starts at position 3.
/// All lines are included (modified, added, deleted, untracked `??`).
///
/// Paths containing spaces are returned verbatim; quoted paths (git uses
/// quoting for special characters) are returned with the quotes stripped.
///
/// Retained only for test coverage of the legacy parser. Production code
/// now uses [`maw_git::GitRepo::status`] (bn-p5z5).
#[cfg(test)]
fn parse_porcelain_status(output: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in output.lines() {
        // Minimum valid line: "XY p" (4 chars: 2 status + space + 1 path char)
        if line.len() < 4 {
            continue;
        }
        // Path starts at byte offset 3 (after "XY ").
        let path_str = &line[3..];
        if !path_str.is_empty() {
            // Handle renames/copies: "old -> new". We want the 'new' part.
            // Git status porcelain v1 format: R  ORIG -> NEW
            let path_part = if line.starts_with('R') || line.starts_with('C') {
                path_str.split(" -> ").last().unwrap_or(path_str)
            } else {
                path_str
            };

            // Strip quotes if present (git quotes paths with special chars).
            let path_part = path_part
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(path_part);
            paths.push(PathBuf::from(path_part));
        }
    }
    paths
}
/// Parse `git diff --name-status` output into add/modify/delete lists.
///
/// Retained only for test coverage of the legacy parser. Production code now
/// uses [`maw_git::GitRepo::diff_name_status_pairs`] (bn-p5z5).
#[cfg(test)]
fn parse_name_status(
    output: &str,
    added: &mut Vec<PathBuf>,
    modified: &mut Vec<PathBuf>,
    deleted: &mut Vec<PathBuf>,
) {
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Format: "X\tpath" or "X path"
        let (status, path) = if let Some(rest) =
            line.strip_prefix("A\t").or_else(|| line.strip_prefix("A "))
        {
            ('A', rest.trim())
        } else if let Some(rest) = line.strip_prefix("M\t").or_else(|| line.strip_prefix("M ")) {
            ('M', rest.trim())
        } else if let Some(rest) = line.strip_prefix("D\t").or_else(|| line.strip_prefix("D ")) {
            ('D', rest.trim())
        } else if line.starts_with('R') {
            // Rename: "R100\told\tnew" — treat old as deleted, new as added
            // Split into [status, old, new]
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 {
                deleted.push(PathBuf::from(parts[1].trim()));
                added.push(PathBuf::from(parts[2].trim()));
            }
            continue;
        } else {
            // Unknown status letter, skip
            continue;
        };

        let p = PathBuf::from(path);
        match status {
            'A' => added.push(p),
            'M' => modified.push(p),
            'D' => deleted.push(p),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::redundant_clone)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Helper: set up a fresh git repo with one commit.
    fn setup_git_repo() -> (TempDir, EpochId) {
        // bn-5rdz: use shared init_test_repo_with_commit helper.
        let (temp_dir, _root, oid_str) = maw_git::test_support::init_test_repo_with_commit();
        let epoch = EpochId::new(&oid_str).expect("operation should succeed");
        (temp_dir, epoch)
    }

    fn read_ws_ref(root: &std::path::Path, ws: &str) -> Option<String> {
        let ref_name = manifold_refs::workspace_state_ref(ws);
        let out = Command::new("git")
            .args(["rev-parse", &ref_name])
            .current_dir(root)
            .output()
            .expect("operation should succeed");
        if !out.status.success() {
            return None;
        }
        Some(
            String::from_utf8(out.stdout)
                .expect("operation should succeed")
                .trim()
                .to_owned(),
        )
    }

    // -- create tests --

    #[test]
    fn test_create_workspace() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("test-ws").expect("operation should succeed");

        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        assert_eq!(info.id, ws_name);
        assert_eq!(info.path, root.join("ws").join("test-ws"));
        assert!(info.path.exists());
        assert!(info.path.join(".git").exists());

        // Idempotency
        let info2 = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        assert_eq!(info2.path, info.path);
    }

    #[test]
    fn test_create_cleanup_stale_directory() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("fail-ws").expect("operation should succeed");

        let ws_path = root.join("ws").join("fail-ws");
        fs::create_dir_all(&ws_path).expect("operation should succeed");
        fs::write(ws_path.join("garbage.txt"), "garbage").expect("operation should succeed");

        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        assert!(info.path.exists());
        assert!(!ws_path.join("garbage.txt").exists());
    }

    // -- exists tests --

    #[test]
    fn test_exists_false_for_nonexistent() {
        let (temp_dir, _epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        assert!(!backend.exists(&WorkspaceId::new("nope").expect("operation should succeed")));
    }

    #[test]
    fn test_exists_true_after_create() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("exists-ws").expect("operation should succeed");

        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        assert!(backend.exists(&ws_name));
    }

    // -- workspace_path tests --

    #[test]
    fn test_workspace_path() {
        let (temp_dir, _epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("path-test").expect("operation should succeed");

        assert_eq!(backend.workspace_path(&ws_name), root.join("ws/path-test"));
    }

    // -- snapshot tests --

    #[test]
    fn test_snapshot_empty() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("snap-empty").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        let snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        assert!(snap.is_empty(), "no changes expected: {snap:?}");
    }

    #[test]
    fn test_snapshot_added_file() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("snap-add").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Add a new file (untracked)
        fs::write(info.path.join("newfile.txt"), "hello").expect("operation should succeed");

        let snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        assert_eq!(snap.added.len(), 1, "expected 1 added: {snap:?}");
        assert_eq!(snap.added[0], PathBuf::from("newfile.txt"));
        assert!(snap.modified.is_empty());
        assert!(snap.deleted.is_empty());
    }

    #[test]
    fn test_snapshot_modified_file() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("snap-mod").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Modify existing tracked file
        fs::write(info.path.join("README.md"), "# Modified").expect("operation should succeed");

        let snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        assert!(snap.added.is_empty(), "no adds: {snap:?}");
        assert_eq!(snap.modified.len(), 1, "expected 1 modified: {snap:?}");
        assert_eq!(snap.modified[0], PathBuf::from("README.md"));
        assert!(snap.deleted.is_empty());
    }

    #[test]
    fn test_snapshot_deleted_file() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("snap-del").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Delete tracked file
        fs::remove_file(info.path.join("README.md")).expect("operation should succeed");

        let snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        assert!(snap.added.is_empty());
        assert!(snap.modified.is_empty());
        assert_eq!(snap.deleted.len(), 1, "expected 1 deleted: {snap:?}");
        assert_eq!(snap.deleted[0], PathBuf::from("README.md"));
    }

    #[test]
    fn test_snapshot_mixed_changes() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("snap-mix").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Add, modify, delete
        fs::write(info.path.join("new.rs"), "fn main() {}").expect("operation should succeed");
        fs::write(info.path.join("README.md"), "# Changed").expect("operation should succeed");
        // Can't delete and add in same snapshot cleanly without more files,
        // so just check add + modify
        let snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        assert_eq!(snap.added.len(), 1);
        assert_eq!(snap.modified.len(), 1);
        assert_eq!(snap.change_count(), 2);
    }

    #[test]
    fn test_snapshot_ignores_gitignored() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("snap-ignore").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Create .gitignore and an ignored file
        fs::write(info.path.join(".gitignore"), "*.log\n").expect("operation should succeed");
        fs::write(info.path.join("debug.log"), "log data").expect("operation should succeed");

        let snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        // .gitignore itself should show up as added, but debug.log should not
        let has_log = snap.added.iter().any(|p| p.to_str() == Some("debug.log"));
        assert!(!has_log, "gitignored file should not appear: {snap:?}");
        let has_gitignore = snap.added.iter().any(|p| p.to_str() == Some(".gitignore"));
        assert!(has_gitignore, ".gitignore should appear: {snap:?}");
    }

    #[test]
    fn test_snapshot_nonexistent_workspace() {
        let (temp_dir, _epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("nope").expect("operation should succeed");

        let err = backend
            .snapshot(&ws_name)
            .expect_err("operation should fail");
        assert!(
            matches!(err, GitBackendError::NotFound { .. }),
            "should be NotFound: {err}"
        );
    }

    #[test]
    fn test_snapshot_materializes_workspace_state_ref() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("snap-ref").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        fs::write(info.path.join("README.md"), "# changed from workspace")
            .expect("operation should succeed");
        let _snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");

        let ref_oid = read_ws_ref(&root, ws_name.as_str()).expect("workspace ref should exist");
        let head_oid = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let head_oid = String::from_utf8(head_oid.stdout)
            .expect("operation should succeed")
            .trim()
            .to_owned();
        assert_ne!(
            ref_oid, head_oid,
            "dirty workspace should materialize non-HEAD commit"
        );

        let ref_name = manifold_refs::workspace_state_ref(ws_name.as_str());
        let diff_out = Command::new("git")
            .args(["diff", "--name-only", &format!("HEAD..{ref_name}")])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let diff = String::from_utf8(diff_out.stdout).expect("operation should succeed");
        assert!(
            diff.lines().any(|l| l.trim() == "README.md"),
            "diff should include README.md: {diff}"
        );
    }

    #[test]
    fn test_status_does_not_materialize_workspace_state_ref() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("status-ref").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        fs::write(info.path.join("README.md"), "# changed from workspace")
            .expect("operation should succeed");
        let status = backend.status(&ws_name).expect("operation should succeed");

        assert_eq!(status.dirty_files.len(), 1);
        assert!(
            read_ws_ref(&root, ws_name.as_str()).is_none(),
            "status should not materialize a workspace ref"
        );
    }

    #[test]
    fn test_snapshot_skips_workspace_state_ref_when_disabled_in_config() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".manifold")).expect("operation should succeed");
        std::fs::write(
            root.join(".manifold").join("config.toml"),
            "[workspace]\ngit_compat_refs = false\n",
        )
        .expect("operation should succeed");

        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("snap-no-ref").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        fs::write(
            info.path.join("README.md"),
            "# changed with compat disabled",
        )
        .expect("operation should succeed");
        let _snap = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");

        assert!(
            read_ws_ref(&root, ws_name.as_str()).is_none(),
            "workspace ref should not be created when disabled"
        );
    }

    // -- destroy tests --

    #[test]
    fn test_destroy_workspace() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("destroy-ws").expect("operation should succeed");

        // Create then destroy
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        assert!(info.path.exists());

        // Materialize Level 1 ref, then ensure destroy prunes it.
        fs::write(info.path.join("README.md"), "# dirty before destroy")
            .expect("operation should succeed");
        let _ = backend
            .snapshot(&ws_name)
            .expect("operation should succeed");
        assert!(read_ws_ref(&root, ws_name.as_str()).is_some());

        backend.destroy(&ws_name).expect("operation should succeed");
        assert!(!info.path.exists(), "directory should be gone");
        assert!(!backend.exists(&ws_name), "should not exist in git");
        assert!(
            read_ws_ref(&root, ws_name.as_str()).is_none(),
            "workspace ref should be pruned on destroy"
        );
    }

    #[test]
    fn test_destroy_idempotent() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("destroy-idem").expect("operation should succeed");

        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Destroy twice: both should succeed
        backend.destroy(&ws_name).expect("operation should succeed");
        backend.destroy(&ws_name).expect("operation should succeed");
    }

    #[test]
    fn test_destroy_never_existed() {
        let (temp_dir, _epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("no-such-ws").expect("operation should succeed");

        // Destroying a workspace that never existed should succeed (idempotent)
        backend.destroy(&ws_name).expect("operation should succeed");
    }

    #[test]
    fn test_destroy_with_dirty_files() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("dirty-destroy").expect("operation should succeed");

        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Make dirty changes
        fs::write(info.path.join("dirty.txt"), "uncommitted").expect("operation should succeed");
        fs::write(info.path.join("README.md"), "modified").expect("operation should succeed");

        // Should still destroy successfully (--force handles dirty state)
        backend.destroy(&ws_name).expect("operation should succeed");
        assert!(!info.path.exists());
        assert!(!backend.exists(&ws_name));
    }

    #[test]
    fn test_destroy_manual_dir_removal() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("manual-rm").expect("operation should succeed");

        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Simulate out-of-band directory removal (e.g., crash during previous destroy)
        fs::remove_dir_all(&info.path).expect("operation should succeed");
        assert!(!info.path.exists());

        // Destroy should still succeed and prune stale git worktree entry
        backend.destroy(&ws_name).expect("operation should succeed");
        assert!(!backend.exists(&ws_name));
    }

    #[test]
    fn test_create_after_destroy() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("recreate-ws").expect("operation should succeed");

        // Create, destroy, then create again
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        backend.destroy(&ws_name).expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        assert!(info.path.exists());
        assert!(backend.exists(&ws_name));
    }

    // -- parse_name_status tests --

    #[test]
    fn test_parse_name_status() {
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        let output = "A\tsrc/new.rs\nM\tsrc/main.rs\nD\told.rs\n";
        parse_name_status(output, &mut added, &mut modified, &mut deleted);

        assert_eq!(added, vec![PathBuf::from("src/new.rs")]);
        assert_eq!(modified, vec![PathBuf::from("src/main.rs")]);
        assert_eq!(deleted, vec![PathBuf::from("old.rs")]);
    }

    #[test]
    fn test_parse_name_status_rename() {
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        // git diff --name-status output for rename: R100\told\tnew
        let output = "R100\told_name.rs\tnew_name.rs\n";
        parse_name_status(output, &mut added, &mut modified, &mut deleted);

        // Should interpret as: added "new_name.rs"
        assert_eq!(added, vec![PathBuf::from("new_name.rs")]);
    }

    #[test]
    fn test_parse_porcelain_status_rename() {
        // git status --porcelain v1 output for rename: R  old -> new
        let output = "R  old.rs -> new.rs\n";
        let paths = parse_porcelain_status(output);

        // Should return only the new path "new.rs"
        assert_eq!(paths, vec![PathBuf::from("new.rs")]);
    }

    #[test]
    fn test_parse_name_status_empty() {
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        parse_name_status("", &mut added, &mut modified, &mut deleted);
        assert!(added.is_empty());
        assert!(modified.is_empty());
        assert!(deleted.is_empty());
    }

    // -- parse_porcelain_status tests --

    #[test]
    fn test_parse_porcelain_status_empty() {
        let paths = parse_porcelain_status("");
        assert!(paths.is_empty());
    }

    #[test]
    fn test_parse_porcelain_status_modified() {
        let output = " M src/main.rs\n";
        let paths = parse_porcelain_status(output);
        assert_eq!(paths, vec![PathBuf::from("src/main.rs")]);
    }

    #[test]
    fn test_parse_porcelain_status_staged() {
        let output = "M  src/lib.rs\n";
        let paths = parse_porcelain_status(output);
        assert_eq!(paths, vec![PathBuf::from("src/lib.rs")]);
    }

    #[test]
    fn test_parse_porcelain_status_untracked() {
        let output = "?? new_file.txt\n";
        let paths = parse_porcelain_status(output);
        assert_eq!(paths, vec![PathBuf::from("new_file.txt")]);
    }

    #[test]
    fn test_parse_porcelain_status_deleted() {
        let output = " D old_file.rs\n";
        let paths = parse_porcelain_status(output);
        assert_eq!(paths, vec![PathBuf::from("old_file.rs")]);
    }

    #[test]
    fn test_parse_porcelain_status_mixed() {
        let output = " M src/main.rs\n?? untracked.txt\n D gone.rs\n";
        let paths = parse_porcelain_status(output);
        assert_eq!(paths.len(), 3);
        assert!(paths.contains(&PathBuf::from("src/main.rs")));
        assert!(paths.contains(&PathBuf::from("untracked.txt")));
        assert!(paths.contains(&PathBuf::from("gone.rs")));
    }

    #[test]
    fn test_parse_porcelain_status_quoted_path() {
        // git quotes paths with special characters
        let output = "?? \"path with spaces.txt\"\n";
        let paths = parse_porcelain_status(output);
        assert_eq!(paths, vec![PathBuf::from("path with spaces.txt")]);
    }

    // -- list tests --

    #[test]
    fn test_list_empty_no_workspaces() {
        let (temp_dir, _epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());

        let infos = backend.list().expect("operation should succeed");
        assert!(infos.is_empty(), "no workspaces under ws/ yet: {infos:?}");
    }

    #[test]
    fn test_list_single_workspace() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("list-ws").expect("operation should succeed");

        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        let infos = backend.list().expect("operation should succeed");
        assert_eq!(infos.len(), 1, "expected 1 workspace: {infos:?}");
        assert_eq!(infos[0].id, ws_name);
        assert_eq!(infos[0].path, root.join("ws/list-ws"));
        assert_eq!(infos[0].epoch, epoch);
        assert!(infos[0].state.is_active(), "no epoch ref → active");
    }

    #[test]
    fn test_list_multiple_workspaces() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());

        let a = WorkspaceId::new("alpha").expect("operation should succeed");
        let b = WorkspaceId::new("beta").expect("operation should succeed");
        backend
            .create(&a, &epoch)
            .expect("operation should succeed");
        backend
            .create(&b, &epoch)
            .expect("operation should succeed");

        let mut infos = backend.list().expect("operation should succeed");
        assert_eq!(infos.len(), 2, "expected 2 workspaces: {infos:?}");

        // Sort by name for stable comparison
        infos.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        assert_eq!(infos[0].id.as_str(), "alpha");
        assert_eq!(infos[1].id.as_str(), "beta");
    }

    #[test]
    fn test_list_excludes_repo_root() {
        // The main git worktree (the repo root) should never appear in list().
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("my-ws").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        let infos = backend.list().expect("operation should succeed");
        for info in &infos {
            assert_ne!(
                info.path,
                temp_dir.path(),
                "repo root should not appear in list"
            );
        }
    }

    #[test]
    fn test_list_excludes_destroyed_workspace() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());

        let ws_name = WorkspaceId::new("gone-ws").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");
        backend.destroy(&ws_name).expect("operation should succeed");

        let infos = backend.list().expect("operation should succeed");
        assert!(
            infos.is_empty(),
            "destroyed workspace should not appear: {infos:?}"
        );
    }

    #[test]
    fn test_list_active_when_epoch_matches() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("current-ws").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Set refs/manifold/epoch/current to the same epoch as the workspace
        Command::new("git")
            .args(["update-ref", "refs/manifold/epoch/current", epoch.as_str()])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");

        let infos = backend.list().expect("operation should succeed");
        assert_eq!(infos.len(), 1);
        assert!(
            infos[0].state.is_active(),
            "workspace at current epoch should be active: {:?}",
            infos[0].state
        );
    }

    #[test]
    fn test_list_stale_when_epoch_advanced() {
        let (temp_dir, epoch0) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("stale-ws").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch0)
            .expect("operation should succeed");

        // Advance the epoch: make a new commit on the main branch
        let new_file = root.join("advance.md");
        fs::write(&new_file, "epoch 1").expect("operation should succeed");
        Command::new("git")
            .args(["add", "advance.md"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "Advance epoch"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let head_out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let epoch1_str = String::from_utf8(head_out.stdout)
            .expect("operation should succeed")
            .trim()
            .to_string();

        // Update epoch ref to epoch1
        Command::new("git")
            .args(["update-ref", "refs/manifold/epoch/current", &epoch1_str])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");

        let infos = backend.list().expect("operation should succeed");
        assert_eq!(infos.len(), 1);
        assert!(
            infos[0].state.is_stale(),
            "workspace at old epoch should be stale: {:?}",
            infos[0].state
        );
        // Should be 1 epoch behind (one commit separates them)
        if let WorkspaceState::Stale { behind_epochs } = infos[0].state {
            assert_eq!(behind_epochs, 1, "should be 1 epoch behind");
        }
    }

    #[test]
    fn test_list_active_when_workspace_has_commits_ahead_of_epoch() {
        // Regression: workspace with committed work ahead of epoch was previously
        // shown as "stale (behind by 0 epoch(s))", causing maw ws sync --all to
        // wipe those commits.
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("ahead-ws").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Set epoch ref to the creation epoch
        Command::new("git")
            .args(["update-ref", "refs/manifold/epoch/current", epoch.as_str()])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");

        // Simulate a worker committing inside the workspace
        fs::write(info.path.join("work.rs"), "fn worker() {}").expect("operation should succeed");
        Command::new("git")
            .args(["add", "work.rs"])
            .current_dir(&info.path)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "worker commit"])
            .current_dir(&info.path)
            .output()
            .expect("operation should succeed");

        // Workspace HEAD is now ahead of epoch — must not be shown as stale
        let infos = backend.list().expect("operation should succeed");
        assert_eq!(infos.len(), 1);
        assert!(
            !infos[0].state.is_stale(),
            "workspace with committed work ahead of epoch should be Active, not stale: {:?}",
            infos[0].state
        );
    }

    #[test]
    fn test_list_stale_when_epoch_advanced_past_workspace_with_committed_work() {
        // Workspace has committed work, then epoch advances laterally (another workspace merged).
        // Workspace is genuinely stale (epoch not ancestor of HEAD), but the commit count
        // between workspace HEAD and new epoch should reflect the divergence correctly.
        let (temp_dir, epoch0) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("diverged-ws").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch0)
            .expect("operation should succeed");

        // Worker commits inside the workspace
        fs::write(info.path.join("work.rs"), "fn worker() {}").expect("operation should succeed");
        Command::new("git")
            .args(["add", "work.rs"])
            .current_dir(&info.path)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "worker commit"])
            .current_dir(&info.path)
            .output()
            .expect("operation should succeed");

        // Epoch advances on the main repo (simulating another workspace merging)
        fs::write(root.join("other.md"), "other workspace work").expect("operation should succeed");
        Command::new("git")
            .args(["add", "other.md"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "other workspace merged"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let head_out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let epoch1_str = String::from_utf8(head_out.stdout)
            .expect("operation should succeed")
            .trim()
            .to_string();
        Command::new("git")
            .args(["update-ref", "refs/manifold/epoch/current", &epoch1_str])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");

        // Now the workspace has diverged from epoch1: both have commits the other doesn't.
        // list() should show it as Stale (epoch is NOT ancestor of workspace HEAD).
        let infos = backend.list().expect("operation should succeed");
        assert_eq!(infos.len(), 1);
        assert!(
            infos[0].state.is_stale(),
            "workspace diverged from epoch should be stale: {:?}",
            infos[0].state
        );
    }

    // -- status tests --

    #[test]
    fn test_status_nonexistent_workspace() {
        let (temp_dir, _epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("no-such").expect("operation should succeed");

        let err = backend.status(&ws_name).expect_err("operation should fail");
        assert!(
            matches!(err, GitBackendError::NotFound { .. }),
            "expected NotFound: {err}"
        );
    }

    #[test]
    fn test_status_clean_workspace() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("clean-ws").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        let status = backend.status(&ws_name).expect("operation should succeed");
        assert_eq!(
            status.base_epoch.as_str(),
            epoch.as_str(),
            "base epoch should match creation epoch"
        );
        assert!(
            status.is_clean(),
            "no changes expected: {:?}",
            status.dirty_files
        );
        assert!(!status.is_stale, "no epoch ref yet → not stale");
    }

    #[test]
    fn test_status_modified_file() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("mod-ws").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        fs::write(info.path.join("README.md"), "# Changed").expect("operation should succeed");

        let status = backend.status(&ws_name).expect("operation should succeed");
        assert_eq!(
            status.dirty_count(),
            1,
            "expected 1 dirty file: {:?}",
            status.dirty_files
        );
        assert!(
            status
                .dirty_files
                .iter()
                .any(|p| p == &PathBuf::from("README.md")),
            "README.md should be dirty: {:?}",
            status.dirty_files
        );
    }

    #[test]
    fn test_status_untracked_file() {
        let (temp_dir, epoch) = setup_git_repo();
        let backend = GitWorktreeBackend::new(temp_dir.path().to_path_buf());
        let ws_name = WorkspaceId::new("untracked-ws").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        fs::write(info.path.join("new_file.txt"), "new").expect("operation should succeed");

        let status = backend.status(&ws_name).expect("operation should succeed");
        assert_eq!(status.dirty_count(), 1);
        assert!(
            status
                .dirty_files
                .iter()
                .any(|p| p == &PathBuf::from("new_file.txt")),
            "new_file.txt should be dirty: {:?}",
            status.dirty_files
        );
    }

    #[test]
    fn test_status_not_stale_when_epoch_matches() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("not-stale").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Set epoch ref to the workspace's epoch
        Command::new("git")
            .args(["update-ref", "refs/manifold/epoch/current", epoch.as_str()])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");

        let status = backend.status(&ws_name).expect("operation should succeed");
        assert!(
            !status.is_stale,
            "workspace should not be stale when epoch matches"
        );
    }

    #[test]
    fn test_status_stale_when_epoch_advanced() {
        let (temp_dir, epoch0) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("stale-status").expect("operation should succeed");
        backend
            .create(&ws_name, &epoch0)
            .expect("operation should succeed");

        // Advance the epoch
        fs::write(root.join("advance.md"), "epoch 1").expect("operation should succeed");
        Command::new("git")
            .args(["add", "advance.md"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "Advance"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let head_out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let epoch1_str = String::from_utf8(head_out.stdout)
            .expect("operation should succeed")
            .trim()
            .to_string();

        Command::new("git")
            .args(["update-ref", "refs/manifold/epoch/current", &epoch1_str])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");

        let status = backend.status(&ws_name).expect("operation should succeed");
        assert!(
            status.is_stale,
            "workspace should be stale after epoch advance"
        );
        assert_eq!(
            status.base_epoch.as_str(),
            epoch0.as_str(),
            "base epoch unchanged"
        );
    }

    // -- parse_worktree_porcelain tests --

    #[test]
    fn test_parse_worktree_porcelain_single() {
        let raw = "worktree /tmp/repo\nHEAD aabbccdd00112233aabbccdd00112233aabbccdd\nbranch refs/heads/main\n\n";
        let entries = parse_worktree_porcelain(raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/tmp/repo");
        assert_eq!(
            entries[0].head.as_deref(),
            Some("aabbccdd00112233aabbccdd00112233aabbccdd")
        );
        assert_eq!(entries[0].branch.as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn test_parse_worktree_porcelain_multiple() {
        let raw = "worktree /repo\nHEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nbranch refs/heads/main\n\nworktree /repo/ws/agent-1\nHEAD bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\ndetached\n\n";
        let entries = parse_worktree_porcelain(raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, "/repo");
        assert_eq!(entries[1].path, "/repo/ws/agent-1");
        assert!(
            entries[1].branch.is_none(),
            "detached worktree should have no branch"
        );
    }
    // -- error display tests --

    #[test]
    fn test_error_display() {
        let err = GitBackendError::GitCommand {
            command: "git worktree add".to_owned(),
            stderr: "fatal: bad ref".to_owned(),
            exit_code: Some(128),
        };
        let msg = format!("{err}");
        assert!(msg.contains("git worktree add"));
        assert!(msg.contains("128"));
        assert!(msg.contains("fatal: bad ref"));

        let err = GitBackendError::NotFound {
            name: "missing".to_owned(),
        };
        assert!(format!("{err}").contains("missing"));

        let err = GitBackendError::NotImplemented("destroy");
        assert!(format!("{err}").contains("destroy"));
    }

    // -- workspace epoch ref tests --

    #[test]
    fn test_create_records_workspace_epoch_ref() {
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("epoch-ref-ws").expect("operation should succeed");

        backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // The per-workspace epoch ref should exist and match the creation epoch
        let epoch_ref = manifold_refs::workspace_epoch_ref("epoch-ref-ws");
        let stored = manifold_refs::read_ref(&root, &epoch_ref).expect("operation should succeed");
        assert_eq!(
            stored,
            Some(epoch.oid().clone()),
            "workspace epoch ref should be set to creation epoch"
        );

        // After destroy, the ref should be cleaned up
        backend.destroy(&ws_name).expect("operation should succeed");
        let stored = manifold_refs::read_ref(&root, &epoch_ref).expect("operation should succeed");
        assert!(
            stored.is_none(),
            "workspace epoch ref should be pruned on destroy"
        );
    }

    #[test]
    fn test_status_base_epoch_stable_after_agent_commit() {
        // Regression: status().base_epoch was derived from HEAD, so when an
        // agent committed work (advancing HEAD), base_epoch would advance too.
        // This caused capture_before_destroy to see HEAD == base_epoch and
        // skip the capture, losing committed work on destroy.
        let (temp_dir, epoch) = setup_git_repo();
        let root = temp_dir.path().to_path_buf();
        let backend = GitWorktreeBackend::new(root.clone());
        let ws_name = WorkspaceId::new("commit-ws").expect("operation should succeed");
        let info = backend
            .create(&ws_name, &epoch)
            .expect("operation should succeed");

        // Simulate an agent committing inside the workspace
        fs::write(info.path.join("work.rs"), "fn work() {}").expect("operation should succeed");
        Command::new("git")
            .args(["add", "work.rs"])
            .current_dir(&info.path)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "agent work"])
            .current_dir(&info.path)
            .output()
            .expect("operation should succeed");

        // HEAD has advanced, but status().base_epoch must still be the
        // original creation epoch
        let status = backend.status(&ws_name).expect("operation should succeed");
        assert_eq!(
            status.base_epoch.as_str(),
            epoch.as_str(),
            "base_epoch should be the creation epoch, not HEAD"
        );

        // The workspace HEAD should differ from base_epoch
        let head_str = GitWorktreeBackend::git_stdout_in(&info.path, &["rev-parse", "HEAD"])
            .expect("operation should succeed");
        let head_epoch = EpochId::new(head_str.trim()).expect("operation should succeed");
        assert_ne!(
            head_epoch, epoch,
            "HEAD should have advanced beyond creation epoch"
        );
    }
}
