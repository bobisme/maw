//! Manifold greenfield initialization — git-native.
//!
//! Creates a new Manifold-managed repository from scratch when no `.git`
//! exists. The default (consolidated) layout is a **normal non-bare repo**
//! (bn-34ve): the root is the live checkout, `.git/` is an ordinary git
//! directory, agent workspaces are linked worktrees under
//! `.maw/workspaces/<name>/`. The legacy v2 layout (`--legacy-ws`) instead
//! uses a bare `repo.git` common-dir + `.git` gitfile with `ws/default/`.
//!
//! # Architecture
//!
//! ```text
//! Consolidated (default):           Legacy v2 (--legacy-ws):
//! repo-root/                        repo-root/
//! ├── .git/        ← normal git dir ├── .git          ← gitfile: gitdir: repo.git
//! ├── .maw/        ← admin tree     ├── repo.git/     ← bare common-dir
//! │   ├── manifold/                 ├── .manifold/
//! │   └── workspaces/<name>/        └── ws/
//! └── <source files at root>            └── default/  ← main worktree
//! ```

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr as _;

use maw_git::GitRepo as _;

use crate::workspace::MawConfig;
use maw_core::model::layout;
use maw_core::model::types::EpochId;
use maw_core::refs as manifold_refs;

const REPO_GIT_DIR: &str = "repo.git";

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during greenfield initialization.
#[derive(Debug)]
pub enum InitError {
    /// A `.git/` directory already exists at the target path.
    AlreadyExists { path: PathBuf },
    /// A git command failed.
    GitCommand {
        command: String,
        stderr: String,
        exit_code: Option<i32>,
    },
    /// Failed to create the `.manifold/` directory structure.
    Layout(io::Error),
    /// Failed to set a git ref.
    RefSet { ref_name: String, message: String },
    /// An I/O error occurred.
    Io(io::Error),
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists { path } => {
                write!(
                    f,
                    "git repository already exists at {}\n  \
                     To init from an existing repo, use `maw init` (brownfield mode)",
                    path.display()
                )
            }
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
            Self::Layout(e) => write!(f, "failed to create manifold metadata directory: {e}"),
            Self::RefSet { ref_name, message } => {
                write!(f, "failed to set ref {ref_name}: {message}")
            }
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for InitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Layout(e) | Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for InitError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

// ---------------------------------------------------------------------------
// Result type
// ---------------------------------------------------------------------------

/// Successful result of a greenfield init.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitResult {
    /// Absolute path to the repository root.
    pub repo_root: PathBuf,
    /// Absolute path to the default workspace (`ws/default/`).
    pub default_workspace: PathBuf,
    /// The epoch₀ commit OID (initial empty commit).
    pub epoch0: EpochId,
    /// The branch name (e.g., `"main"`).
    pub branch: String,
}

impl fmt::Display for InitResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flavor = layout::LayoutFlavor::detect(&self.repo_root);
        let layout_label = match flavor {
            layout::LayoutFlavor::ConsolidatedMawDir => "consolidated (.maw/)",
            layout::LayoutFlavor::V2WsRoot => "legacy v2 (ws/)",
        };

        writeln!(f, "Manifold repository initialized!")?;
        writeln!(f)?;
        writeln!(f, "  Root:      {}", self.repo_root.display())?;
        writeln!(f, "  Layout:    {layout_label}")?;
        writeln!(f, "  Workspace: {}/", self.default_workspace.display())?;
        writeln!(f, "  Branch:    {}", self.branch)?;
        writeln!(f, "  Epoch₀:    {}", &self.epoch0.as_str()[..12])?;
        writeln!(f)?;
        writeln!(f, "Next steps:")?;
        match flavor {
            layout::LayoutFlavor::ConsolidatedMawDir => {
                writeln!(
                    f,
                    "  Workspaces directory: {}/.maw/workspaces/",
                    self.repo_root.display()
                )?;
                writeln!(
                    f,
                    "  maw ws create <agent-name> --from {}      # create agent workspace",
                    self.branch
                )?;
                writeln!(
                    f,
                    "  maw exec <agent-name> -- <cmd>            # run cmd in workspace"
                )?;
            }
            layout::LayoutFlavor::V2WsRoot => {
                writeln!(f, "  Workspace path: {}/", self.default_workspace.display())?;
                writeln!(
                    f,
                    "  maw ws create --from {} <agent-name>    # create agent workspace",
                    self.branch
                )?;
            }
        }
        writeln!(
            f,
            "  maw ws status                             # check workspace status"
        )
    }
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// Options for greenfield initialization.
#[derive(Clone, Debug)]
pub struct InitOptions {
    /// The main branch name (default: `"main"`).
    pub branch: String,
    /// Which on-disk layout flavor to create (default: consolidated `.maw/`).
    pub layout: layout::LayoutFlavor,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            branch: "main".to_owned(),
            layout: layout::LayoutFlavor::ConsolidatedMawDir,
        }
    }
}

impl InitOptions {
    /// Construct a v2-flavored options set (legacy `ws/` layout).
    #[must_use]
    pub fn v2_legacy() -> Self {
        Self {
            branch: "main".to_owned(),
            layout: layout::LayoutFlavor::V2WsRoot,
        }
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Initialize a new Manifold repository from scratch (greenfield).
///
/// This is the entry point for `maw init` when no `.git/` exists.
///
/// # Steps
/// 1. Verify no `.git` exists
/// 2. `git init` — creates a standard git repo
/// 3. Create an initial empty commit on the configured branch
/// 4. Move common-dir to `repo.git` and make root `.git` a gitfile
/// 5. Set `core.bare = true` — root becomes metadata-only
/// 6. Remove common-dir index file
/// 7. Create `.manifold/` directory structure
/// 8. Set `refs/manifold/epoch/current` and `refs/manifold/ws/default`
/// 9. `git worktree add ws/default <branch>` — default workspace (attached to branch)
///
/// # Errors
/// Returns [`InitError`] if any step fails. Partial state may remain
/// on disk — callers should clean up on error if desired.
///
/// # Idempotency
/// This function is NOT idempotent — it errors if `.git` already exists.
/// Use brownfield init for existing repos.
pub fn greenfield_init(root: &Path, opts: &InitOptions) -> Result<InitResult, InitError> {
    let root = std::fs::canonicalize(root).map_err(InitError::Io)?;

    // 1. Verify no .git exists
    let git_dir = root.join(".git");
    if git_dir.exists() {
        return Err(InitError::AlreadyExists { path: git_dir });
    }

    // Ensure root directory exists
    std::fs::create_dir_all(&root)?;

    // 2. git init
    git_init(&root)?;

    // 3. Create initial empty commit
    let epoch0_oid = create_initial_commit(&root, &opts.branch)?;

    match opts.layout {
        layout::LayoutFlavor::V2WsRoot => {
            // 4. Normalize to repo.git common-dir topology (bare v2 model:
            //    `.git` gitfile -> bare `repo.git/`, with ws/default + ws/<name>
            //    as worktrees). The consolidated layout skips this and keeps a
            //    normal `.git/` directory (bn-34ve).
            normalize_common_dir_to_repo_git(&root)?;

            // 5. Set core.bare = true
            set_bare_mode(&root)?;

            // 6. Clean up common-dir working tree artifacts
            clean_root_worktree(&root)?;

            // 7. Create .manifold/ directory structure
            layout::init_manifold_layout(&root, layout::LayoutFlavor::V2WsRoot)
                .map_err(InitError::Layout)?;

            // 8. Set refs/manifold/epoch/current → epoch₀
            set_epoch_ref(&root, &epoch0_oid)?;
            set_default_workspace_ref(&root, &epoch0_oid)?;

            // 9. Create ws/default/ workspace (attached to the configured branch)
            let ws_default = create_default_workspace(&root, &opts.branch)?;

            Ok(InitResult {
                repo_root: root,
                default_workspace: ws_default,
                epoch0: epoch0_oid,
                branch: opts.branch.clone(),
            })
        }
        layout::LayoutFlavor::ConsolidatedMawDir => {
            // Consolidated layout: root IS the live checkout and IS the
            // privileged merge target. No `core.bare`, no ws/default/.
            //
            // 5. Create .maw/ admin tree (manifold/, workspaces/, cache/,
            //    .gitignore, config.toml).
            layout::init_manifold_layout(&root, layout::LayoutFlavor::ConsolidatedMawDir)
                .map_err(InitError::Layout)?;

            // 5b. Ensure the root has a tracked `.gitignore` that ignores
            //     `/.maw/`, `/.manifold/`, and `/repo.git/` (per
            //     sg3-layout-design §5.1). Without this, the root checkout
            //     reports the admin tree as untracked AND a merge engine
            //     `checkout_tree` could delete admin dirs (because git
            //     considers them "stale" relative to the merged tree).
            ensure_consolidated_root_gitignore(&root)?;

            // 5c. Replace epoch₀ with a commit that includes the .gitignore
            //     so the merge engine (and `git checkout`) know the admin
            //     dirs are intentionally ignored — otherwise the first
            //     merge that runs `checkout_tree(merged_tree, root)` would
            //     wipe `.maw/` and `repo.git/` (they aren't in the merged
            //     tree, so they look "stale" to a force-checkout). See
            //     bn-2sw3 manual-verification log.
            let epoch0_with_ignore = commit_gitignore_into_epoch0(&root, &opts.branch)
                .unwrap_or_else(|| epoch0_oid.clone());

            // 6. Set refs/manifold/epoch/current → epoch₀ (paths still
            //    derived from manifold metadata which now lives under .maw/).
            set_epoch_ref(&root, &epoch0_with_ignore)?;
            set_default_workspace_ref(&root, &epoch0_with_ignore)?;

            Ok(InitResult {
                repo_root: root.clone(),
                // In the consolidated layout the "default workspace" IS the
                // root checkout itself.
                default_workspace: root,
                epoch0: epoch0_with_ignore,
                branch: opts.branch.clone(),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Internal steps
// ---------------------------------------------------------------------------

/// Run `git init` in the target directory.
fn git_init(root: &Path) -> Result<(), InitError> {
    maw_git::GixRepo::init_repo(root).map_err(|e| InitError::GitCommand {
        command: "git init".to_owned(),
        stderr: e.to_string(),
        exit_code: None,
    })?;
    Ok(())
}

/// Create an initial empty commit on the given branch.
///
/// Writes an empty-tree commit via gix that serves as epoch₀, points HEAD
/// symbolically at the configured branch, and returns the commit OID as
/// an `EpochId`.
fn create_initial_commit(root: &Path, branch: &str) -> Result<EpochId, InitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| InitError::GitCommand {
        command: "open repo".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;

    // Point HEAD at refs/heads/<branch>. gix::init defaults to refs/heads/main,
    // but the caller may have configured a different branch. This is the gix
    // equivalent of `git checkout -B <branch>` *before* the first commit — it
    // never has to touch the index/worktree because there is no prior commit.
    repo.init_set_head_to_branch(branch)
        .map_err(|e| InitError::GitCommand {
            command: format!("git symbolic-ref HEAD refs/heads/{branch}"),
            stderr: e.to_string(),
            exit_code: None,
        })?;

    // Configure a committer identity for the initial commit if not set.
    // The commit fails without user.name/email. Use repo-local config
    // so we don't pollute the user's global config.
    ensure_git_identity(root)?;

    // Disable GPG signing for this repo — the initial commit must not
    // require user interaction (e.g., pinentry). Users can re-enable it
    // after init if desired.
    repo.write_config("commit.gpgsign", "false")
        .map_err(|e| InitError::GitCommand {
            command: "git config commit.gpgsign false".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?;

    // Re-open the repo so the new config is picked up by the gix author
    // resolver (gix snapshots config at open time).
    let repo = maw_git::GixRepo::open(root).map_err(|e| InitError::GitCommand {
        command: "open repo".to_owned(),
        stderr: format!("failed to re-open repo: {e}"),
        exit_code: None,
    })?;

    // Create the empty-tree commit and update refs/heads/<branch> to point at it.
    let oid = repo
        .init_create_empty_commit("manifold: epoch₀ (initial empty commit)", Some(branch))
        .map_err(|e| InitError::GitCommand {
            command: "git commit --allow-empty".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?;

    EpochId::new(&oid.to_string()).map_err(|e| InitError::GitCommand {
        command: "create_commit".to_owned(),
        stderr: format!("invalid OID from gix: {e}"),
        exit_code: None,
    })
}

/// Ensure git user.name and user.email are set (repo-local).
fn ensure_git_identity(root: &Path) -> Result<(), InitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| InitError::GitCommand {
        command: "open repo".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;

    // Check if user.name is set
    let name = repo
        .read_config("user.name")
        .map_err(|e| InitError::GitCommand {
            command: "git config user.name".to_owned(),
            stderr: format!("{e}"),
            exit_code: None,
        })?;

    if name.as_deref().is_none_or(|v| v.trim().is_empty()) {
        repo.write_config("user.name", "Manifold")
            .map_err(|e| InitError::GitCommand {
                command: "git config user.name Manifold".to_owned(),
                stderr: format!("{e}"),
                exit_code: None,
            })?;
    }

    let email = repo
        .read_config("user.email")
        .map_err(|e| InitError::GitCommand {
            command: "git config user.email".to_owned(),
            stderr: format!("{e}"),
            exit_code: None,
        })?;

    if email.as_deref().is_none_or(|v| v.trim().is_empty()) {
        repo.write_config("user.email", "manifold@localhost")
            .map_err(|e| InitError::GitCommand {
                command: "git config user.email manifold@localhost".to_owned(),
                stderr: format!("{e}"),
                exit_code: None,
            })?;
    }

    Ok(())
}

fn normalize_common_dir_to_repo_git(root: &Path) -> Result<(), InitError> {
    let dot_git = root.join(".git");
    let repo_git = root.join(REPO_GIT_DIR);

    if dot_git.is_dir() && !repo_git.exists() {
        std::fs::rename(&dot_git, &repo_git)?;
        std::fs::write(&dot_git, format!("gitdir: {REPO_GIT_DIR}\n"))?;
    }

    Ok(())
}

/// Set `core.bare = true` so git treats the root as a bare repo.
fn set_bare_mode(root: &Path) -> Result<(), InitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| InitError::GitCommand {
        command: "open repo".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;
    repo.write_config("core.bare", "true")
        .map_err(|e| InitError::GitCommand {
            command: "git config core.bare true".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })
}

/// Clean up root working tree artifacts after setting bare mode.
///
/// After `core.bare = true`, the index file and any checkout artifacts
/// at root are no longer needed. The working tree lives in `ws/default/`.
fn clean_root_worktree(root: &Path) -> Result<(), InitError> {
    let common_dir = git_common_dir(root)?;
    // Remove index file (not needed in bare mode)
    let index = common_dir.join("index");
    if index.exists() {
        std::fs::remove_file(&index)?;
    }
    Ok(())
}

fn git_common_dir(root: &Path) -> Result<PathBuf, InitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| InitError::GitCommand {
        command: "open repo".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;
    Ok(repo.common_dir().to_path_buf())
}

/// Set `refs/manifold/epoch/current` to the given epoch commit.
///
/// Delegates to the shared [`maw_core::refs`] module.
fn set_epoch_ref(root: &Path, epoch: &EpochId) -> Result<(), InitError> {
    let ref_name = manifold_refs::EPOCH_CURRENT;
    manifold_refs::write_ref(root, ref_name, epoch.oid()).map_err(|e| InitError::RefSet {
        ref_name: ref_name.to_owned(),
        message: e.to_string(),
    })
}

/// For the consolidated layout, ensure the root has a `.gitignore` that
/// excludes the maw admin tree from the working tree status.
///
/// If `.gitignore` doesn't exist, create it with the consolidated rules.
/// If it already exists, append any missing rules (and preserve any
/// other rules the user has). Per sg3-layout-design §5.1.
///
/// Canonical writer for the consolidated-layout admin ignores — shared with
/// `maw migrate` (bn-3bkn: migrate previously wrote only `/.maw/`, leaving
/// `/repo.git/` unignored, so the first `ws merge`'s `git add -A` staged the
/// git dir and `git reset --hard` deleted it).
pub(crate) fn ensure_consolidated_root_gitignore(root: &Path) -> Result<(), InitError> {
    let path = root.join(".gitignore");
    let header = "# maw admin tree (consolidated layout) — runtime/admin only";
    let rules = ["/.maw/", "/.manifold/", "/repo.git/"];
    if path.exists() {
        let existing = std::fs::read_to_string(&path).map_err(InitError::Io)?;
        let missing: Vec<&str> = rules
            .iter()
            .copied()
            .filter(|r| !existing.lines().any(|l| l.trim() == *r))
            .collect();
        if !missing.is_empty() {
            let mut buf = existing;
            if !buf.ends_with('\n') {
                buf.push('\n');
            }
            buf.push_str(header);
            buf.push('\n');
            for r in missing {
                buf.push_str(r);
                buf.push('\n');
            }
            std::fs::write(&path, buf).map_err(InitError::Io)?;
        }
    } else {
        let body: String = std::iter::once(header.to_owned())
            .chain(rules.iter().map(|r| (*r).to_owned()))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, body).map_err(InitError::Io)?;
    }
    Ok(())
}

/// Commit the newly-written root `.gitignore` into epoch₀ so the merge
/// engine and `git checkout` know the admin dirs are intentionally ignored.
///
/// Returns the new epoch OID. If the commit fails for any reason (e.g.
/// the `.gitignore` was never written, or git identity is missing), the
/// caller falls back to the original empty `epoch0_oid`.
fn commit_gitignore_into_epoch0(root: &Path, branch: &str) -> Option<EpochId> {
    let gitignore = root.join(".gitignore");
    if !gitignore.is_file() {
        return None;
    }
    // Use git CLI for `add` + `commit --amend` (gix lacks an --amend
    // equivalent at the trait level; this is a one-time init step).
    let add = Command::new("git")
        .args(["add", ".gitignore"])
        .current_dir(root)
        .output()
        .ok()?;
    if !add.status.success() {
        return None;
    }
    let commit = Command::new("git")
        .args([
            "-c",
            "user.name=Manifold",
            "-c",
            "user.email=manifold@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--amend",
            "--no-edit",
        ])
        .current_dir(root)
        .output()
        .ok()?;
    if !commit.status.success() {
        return None;
    }
    let head = Command::new("git")
        .args(["rev-parse", &format!("refs/heads/{branch}")])
        .current_dir(root)
        .output()
        .ok()?;
    if !head.status.success() {
        return None;
    }
    let oid_str = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    EpochId::new(&oid_str).ok()
}

fn set_default_workspace_ref(root: &Path, epoch: &EpochId) -> Result<(), InitError> {
    let ref_name = manifold_refs::workspace_state_ref("default");
    manifold_refs::write_ref(root, &ref_name, epoch.oid()).map_err(|e| InitError::RefSet {
        ref_name,
        message: e.to_string(),
    })
}

/// Create the default workspace at `ws/default/` using `git worktree`.
fn create_default_workspace(root: &Path, branch: &str) -> Result<PathBuf, InitError> {
    let ws_dir = root.join("ws");
    std::fs::create_dir_all(&ws_dir)?;

    let ws_path = ws_dir.join("default");

    // TODO(gix): `git worktree add <path> <branch>` creates an attached-HEAD
    // worktree. maw_git::worktree_add only supports detached HEAD (target is
    // an OID, not a ref). Until an attached variant lands, keep CLI here so
    // the default workspace stays on the configured branch — required for
    // `update-ref refs/heads/{branch}` during merge to keep the worktree in
    // sync.
    let output = Command::new("git")
        .args([
            "worktree",
            "add",
            ws_path.to_str().unwrap_or("ws/default"),
            branch,
        ])
        .current_dir(root)
        .output()
        .map_err(|e| InitError::GitCommand {
            command: format!("git worktree add {} {branch}", ws_path.display()),
            stderr: format!("failed to spawn: {e}"),
            exit_code: None,
        })?;
    if !output.status.success() {
        return Err(InitError::GitCommand {
            command: format!("git worktree add {} {branch}", ws_path.display()),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            exit_code: output.status.code(),
        });
    }

    Ok(ws_path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Helper: verify a git ref exists and points to expected OID.
    fn read_ref(root: &Path, ref_name: &str) -> String {
        let output = Command::new("git")
            .args(["rev-parse", ref_name])
            .current_dir(root)
            .output()
            .expect("git rev-parse should succeed");
        assert!(output.status.success(), "ref {ref_name} should exist");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Helper: check if a path is a git worktree.
    fn is_worktree(root: &Path, ws_path: &Path) -> bool {
        let output = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(root)
            .output()
            .expect("git worktree list should succeed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.contains(&ws_path.to_string_lossy().to_string())
    }

    fn git_common_dir(root: &Path) -> PathBuf {
        let output = Command::new("git")
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(root)
            .output()
            .expect("git rev-parse --git-common-dir should succeed");
        assert!(output.status.success());
        PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
    }

    #[test]
    fn greenfield_creates_valid_repo() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        // .git/ exists
        assert!(root.join(".git").exists(), ".git/ should exist");

        // Repo root is absolute
        assert!(result.repo_root.is_absolute());

        // Branch is "main"
        assert_eq!(result.branch, "main");
    }

    #[test]
    fn greenfield_creates_manifold_dir() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        assert!(root.join(".manifold").is_dir());
        assert!(root.join(".manifold/epochs").is_dir());
        assert!(root.join(".manifold/artifacts").is_dir());
        assert!(root.join(".manifold/artifacts/ws").is_dir());
        assert!(root.join(".manifold/artifacts/merge").is_dir());
        assert!(root.join(".manifold/config.toml").is_file());
    }

    #[test]
    fn greenfield_sets_epoch0() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        // refs/manifold/epoch/current exists and matches epoch0
        let ref_oid = read_ref(&result.repo_root, "refs/manifold/epoch/current");
        assert_eq!(ref_oid, result.epoch0.as_str());

        // HEAD also points to epoch0 (the initial commit)
        let head_oid = read_ref(&result.repo_root, "HEAD");
        assert_eq!(head_oid, result.epoch0.as_str());
    }

    #[test]
    fn greenfield_creates_default_workspace() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        // ws/default/ exists
        assert!(result.default_workspace.is_dir());
        assert!(result.default_workspace.ends_with("ws/default"));

        // It's a git worktree
        assert!(is_worktree(&result.repo_root, &result.default_workspace));
    }

    #[test]
    fn greenfield_rejects_existing_git() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();

        // Create a .git dir manually
        std::fs::create_dir_all(root.join(".git")).expect("operation should succeed");

        let err =
            greenfield_init(root, &InitOptions::v2_legacy()).expect_err("operation should fail");
        assert!(
            matches!(err, InitError::AlreadyExists { .. }),
            "should reject existing .git/: {err}"
        );
    }

    #[test]
    fn greenfield_sets_bare_mode() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        let output = Command::new("git")
            .args(["config", "core.bare"])
            .current_dir(&result.repo_root)
            .output()
            .expect("operation should succeed");
        let val = String::from_utf8_lossy(&output.stdout);
        assert_eq!(val.trim(), "true", "core.bare should be true");
    }

    #[test]
    fn greenfield_uses_repo_git_common_dir() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        assert!(result.repo_root.join(".git").is_file());
        assert!(result.repo_root.join(REPO_GIT_DIR).is_dir());
        assert_eq!(
            git_common_dir(&result.repo_root),
            result.repo_root.join(REPO_GIT_DIR)
        );
    }

    /// bn-34ve: the consolidated layout is a NORMAL non-bare repo — `.git/` is
    /// the real git directory, no `repo.git/`, no gitfile. (The v2 bare model
    /// keeps `repo.git` + gitfile; consolidated does not.)
    #[test]
    fn greenfield_consolidated_uses_normal_dot_git() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        // Default layout is consolidated.
        let result =
            greenfield_init(&root, &InitOptions::default()).expect("operation should succeed");

        assert!(
            result.repo_root.join(".git").is_dir(),
            ".git must be a real directory"
        );
        assert!(
            !result.repo_root.join(REPO_GIT_DIR).exists(),
            "no repo.git/ in consolidated"
        );
        let bare = Command::new("git")
            .args(["config", "core.bare"])
            .current_dir(&result.repo_root)
            .output()
            .expect("operation should succeed");
        assert_eq!(
            String::from_utf8_lossy(&bare.stdout).trim(),
            "false",
            "consolidated layout is non-bare"
        );
    }

    #[test]
    fn greenfield_custom_branch() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let opts = InitOptions {
            branch: "develop".to_owned(),
            layout: layout::LayoutFlavor::V2WsRoot,
        };
        let result = greenfield_init(&root, &opts).expect("operation should succeed");

        assert_eq!(result.branch, "develop");

        // Branch ref exists
        let branch_oid = read_ref(&result.repo_root, "refs/heads/develop");
        assert_eq!(branch_oid, result.epoch0.as_str());
    }

    #[test]
    fn greenfield_epoch0_is_valid_oid() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        // EpochId validates as a proper 40-char hex OID
        assert_eq!(result.epoch0.as_str().len(), 40);
        assert!(
            result
                .epoch0
                .as_str()
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
    }

    #[test]
    fn greenfield_no_index_in_root() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        // Index file should be removed from common-dir (bare mode)
        let common_dir = git_common_dir(&result.repo_root);
        assert!(
            !common_dir.join("index").exists(),
            "index should be removed in bare mode"
        );
    }

    #[test]
    fn greenfield_workspace_at_correct_commit() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::v2_legacy()).expect("operation should succeed");

        // The workspace HEAD should be at epoch₀
        let ws_head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&result.default_workspace)
            .output()
            .expect("operation should succeed");
        let ws_oid = String::from_utf8_lossy(&ws_head.stdout).trim().to_owned();
        assert_eq!(ws_oid, result.epoch0.as_str());
    }

    #[test]
    fn greenfield_display_result_v2() {
        let result = InitResult {
            repo_root: PathBuf::from("/tmp/myrepo"),
            default_workspace: PathBuf::from("/tmp/myrepo/ws/default"),
            epoch0: EpochId::new(&"a".repeat(40)).expect("operation should succeed"),
            branch: "main".to_owned(),
        };
        // Detection requires a real fs root; just check the v2-shape parts
        // of the Display (path strings, branch, OID prefix).
        let display = format!("{result}");
        assert!(display.contains("Manifold repository initialized"));
        assert!(display.contains("/tmp/myrepo"));
        assert!(display.contains("main"));
        assert!(display.contains("aaaaaaaaaaaa")); // first 12 chars
    }

    // ---------- Consolidated `.maw/` layout tests ----------

    #[test]
    fn greenfield_consolidated_default_creates_maw_dir() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::default()).expect("operation should succeed");

        // .maw/ tree
        assert!(result.repo_root.join(".maw").is_dir());
        assert!(result.repo_root.join(".maw/manifold").is_dir());
        assert!(result.repo_root.join(".maw/manifold/epochs").is_dir());
        assert!(result.repo_root.join(".maw/manifold/artifacts").is_dir());
        assert!(result.repo_root.join(".maw/manifold/config.toml").is_file());
        assert!(result.repo_root.join(".maw/workspaces").is_dir());
        assert!(result.repo_root.join(".maw/cache").is_dir());
        assert!(result.repo_root.join(".maw/.gitignore").is_file());
        assert!(result.repo_root.join(".maw/config.toml").is_file());
        // No legacy .manifold/ at repo root.
        assert!(!result.repo_root.join(".manifold").exists());
        // No ws/ at repo root.
        assert!(!result.repo_root.join("ws").exists());
        // Layout detection sees consolidated.
        assert_eq!(
            layout::LayoutFlavor::detect(&result.repo_root),
            layout::LayoutFlavor::ConsolidatedMawDir
        );
    }

    #[test]
    fn greenfield_consolidated_root_is_live_checkout() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        greenfield_init(&root, &InitOptions::default()).expect("operation should succeed");

        // Root is NOT bare (consolidated layout).
        let output = Command::new("git")
            .args(["config", "core.bare"])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        let val = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            val.trim(),
            "false",
            "core.bare should be false in consolidated layout"
        );
    }

    #[test]
    fn greenfield_consolidated_default_workspace_is_root() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::default()).expect("operation should succeed");
        assert_eq!(
            result.default_workspace, result.repo_root,
            "consolidated layout: default workspace IS the repo root"
        );
    }

    #[test]
    fn greenfield_consolidated_sets_epoch0() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path().join("myrepo");
        std::fs::create_dir_all(&root).expect("operation should succeed");

        let result =
            greenfield_init(&root, &InitOptions::default()).expect("operation should succeed");
        let ref_oid = read_ref(&result.repo_root, "refs/manifold/epoch/current");
        assert_eq!(ref_oid, result.epoch0.as_str());
    }

    #[test]
    fn init_error_display() {
        let err = InitError::AlreadyExists {
            path: PathBuf::from("/repo/.git"),
        };
        let msg = format!("{err}");
        assert!(msg.contains("/repo/.git"));
        assert!(msg.contains("already exists"));

        let err = InitError::GitCommand {
            command: "git init".to_owned(),
            stderr: "fatal: something".to_owned(),
            exit_code: Some(128),
        };
        let msg = format!("{err}");
        assert!(msg.contains("git init"));
        assert!(msg.contains("128"));
        assert!(msg.contains("fatal: something"));
    }
}

// ============================================================================
// BROWNFIELD INIT
// ============================================================================

/// Errors that can occur during brownfield initialization.
#[derive(Debug)]
pub enum BrownfieldInitError {
    /// No `.git/` directory found — use greenfield init for new repos.
    NotAGitRepo { path: PathBuf },
    /// The repository has no commits yet. Commit something first.
    EmptyRepo,
    /// A git command failed.
    GitCommand {
        command: String,
        stderr: String,
        exit_code: Option<i32>,
    },
    /// Failed to create the `.manifold/` directory structure.
    Layout(io::Error),
    /// Failed to set a git ref.
    RefSet { ref_name: String, message: String },
    /// An I/O error occurred.
    Io(io::Error),
    /// `.maw.toml` is invalid (bn-qi5br); the message names file, line, fix.
    Config(String),
}

impl fmt::Display for BrownfieldInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAGitRepo { path } => {
                write!(
                    f,
                    "no git repository found at {}\n  \
                     To create a new Manifold repo, use `maw init --new` (greenfield mode)",
                    path.display()
                )
            }
            Self::EmptyRepo => {
                write!(
                    f,
                    "repository has no commits\n  \
                     Make an initial commit first: git add . && git commit -m 'initial commit'"
                )
            }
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
            Self::Layout(e) => write!(f, "failed to create manifold metadata directory: {e}"),
            Self::RefSet { ref_name, message } => {
                write!(f, "failed to set ref {ref_name}: {message}")
            }
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Config(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for BrownfieldInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Layout(e) | Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for BrownfieldInitError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

// ---------------------------------------------------------------------------
// Result and options for brownfield
// ---------------------------------------------------------------------------

/// Successful result of a brownfield init.
#[derive(Clone, Debug)]
pub struct BrownfieldInitResult {
    /// Absolute path to the repository root.
    pub repo_root: PathBuf,
    /// Absolute path to the default workspace (`ws/default/`).
    pub default_workspace: PathBuf,
    /// The epoch₀ OID (the HEAD commit at time of init).
    pub epoch0: EpochId,
    /// Previous epoch ref value when `maw init` auto-resynced it to branch HEAD.
    pub epoch_resynced_from: Option<EpochId>,
    /// The branch name, or `None` if HEAD was detached.
    pub head_branch: Option<String>,
    /// `true` if Manifold was already initialized (idempotent no-op).
    pub already_initialized: bool,
    /// Files with uncommitted changes moved into the default workspace.
    pub dirty_files_at_root: Vec<PathBuf>,
    /// Count of root project entries moved into `ws/default/`.
    pub cleaned_root_files: usize,
    /// `true` if the repo was initialized into (or already is) the consolidated
    /// `.maw/` layout — root stays the live checkout, no bare conversion, no
    /// file move. `false` for the legacy v2 `ws/` bare layout.
    pub consolidated: bool,
}

impl fmt::Display for BrownfieldInitResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let layout_label = if self.consolidated {
            "consolidated (.maw/)"
        } else {
            "legacy v2 (ws/)"
        };

        if self.already_initialized {
            writeln!(f, "Manifold already initialized.")?;
            writeln!(f)?;
            writeln!(f, "  Root:      {}", self.repo_root.display())?;
            writeln!(f, "  Layout:    {layout_label}")?;
            writeln!(f, "  Workspace: {}/", self.default_workspace.display())?;
            writeln!(f, "  Epoch₀:    {}", &self.epoch0.as_str()[..12])?;
            if let Some(prev) = &self.epoch_resynced_from {
                writeln!(
                    f,
                    "  Resynced:  refs/manifold/epoch/current {} -> {}",
                    &prev.as_str()[..12],
                    &self.epoch0.as_str()[..12]
                )?;
            }
            return Ok(());
        }

        writeln!(f, "Manifold initialized for existing repository!")?;
        writeln!(f)?;
        writeln!(f, "  Root:      {}", self.repo_root.display())?;
        writeln!(f, "  Layout:    {layout_label}")?;
        if self.consolidated {
            writeln!(
                f,
                "  Checkout:  root (files stay in place — no restructure)"
            )?;
        } else {
            writeln!(f, "  Workspace: {}/", self.default_workspace.display())?;
        }
        if let Some(branch) = &self.head_branch {
            writeln!(f, "  Branch:    {branch}")?;
        } else {
            writeln!(f, "  Branch:    (detached HEAD)")?;
        }
        writeln!(f, "  Epoch₀:    {}", &self.epoch0.as_str()[..12])?;
        if self.cleaned_root_files > 0 {
            writeln!(
                f,
                "  Cleaned:   {} root item(s) moved into ws/default/",
                self.cleaned_root_files
            )?;
        }
        if !self.dirty_files_at_root.is_empty() {
            writeln!(
                f,
                "  Dirty:     {} modified file(s) moved into ws/default/",
                self.dirty_files_at_root.len()
            )?;
        }
        writeln!(f)?;
        writeln!(f, "Next steps:")?;
        if self.consolidated {
            writeln!(
                f,
                "  Edit files at the repo root (it is the default workspace)."
            )?;
            writeln!(
                f,
                "  A `.gitignore` entry for /.maw/ was written — commit it: git add .gitignore && git commit"
            )?;
        } else {
            writeln!(f, "  Workspace path: {}/", self.default_workspace.display())?;
        }
        writeln!(
            f,
            "  maw ws create --from {} <agent-name>    # create agent workspace",
            self.head_branch.as_deref().unwrap_or("main")
        )?;
        writeln!(
            f,
            "  maw ws status                 # check workspace status"
        )
    }
}

/// Options for brownfield initialization.
#[derive(Clone, Debug)]
pub struct BrownfieldInitOptions {
    /// Move project files from repo root after creating `ws/default/`.
    ///
    /// When enabled (default), non-structural root entries are moved out of
    /// the root metadata directory and into `ws/default/`.
    pub clean_root_tracked_files: bool,
}

impl Default for BrownfieldInitOptions {
    fn default() -> Self {
        Self {
            clean_root_tracked_files: true,
        }
    }
}

/// # Errors
///
/// Returns an error if repository initialization fails.
pub fn run() -> anyhow::Result<()> {
    run_with(&InitRunOptions::default())
}

/// Options for `maw init` runtime control.
#[derive(Clone, Debug, Default)]
pub struct InitRunOptions {
    /// Use the legacy v2 `ws/` layout instead of the consolidated `.maw/`
    /// layout. Triggered by `--legacy-ws` on the CLI or `MAW_LAYOUT=v2`.
    pub legacy_ws_layout: bool,
}

/// Entry point for `maw init` with explicit options.
///
/// # Errors
///
/// Returns an error if repository initialization fails.
pub fn run_with(opts: &InitRunOptions) -> anyhow::Result<()> {
    // Warn (but don't block) if git is below the minimum supported version.
    crate::doctor::warn_git_version_if_old();

    // If we're inside an existing git repo (including inside a workspace
    // worktree), resolve the actual repo root rather than using CWD directly.
    // Running `maw init` from inside ws/alice/ should initialize the repo at
    // its real root, not the workspace directory.
    let root = crate::workspace::repo_root().unwrap_or_else(|_| {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    });

    let git_dir = root.join(".git");

    // Honour env override on top of CLI flag.
    let legacy_env = std::env::var("MAW_LAYOUT")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "v2" | "ws" | "legacy"));
    let want_legacy = opts.legacy_ws_layout || legacy_env;

    if git_dir.exists() {
        // Brownfield. The repo may already be a maw repo (re-run / `edict init`),
        // an existing v2 maw repo, or a plain git repo not yet under maw.
        // Detect which BEFORE doing anything destructive (bn-2itc).
        let is_consolidated = root
            .join(layout::MAW_DIR)
            .join(layout::MAW_MANIFOLD_SUBDIR)
            .is_dir();
        let is_v2_maw = root.join(layout::MANIFOLD_DIR).is_dir()
            || root
                .join(layout::V2_WORKSPACES_DIR)
                .join("default")
                .is_dir()
            || root.join(REPO_GIT_DIR).is_dir();

        // bn-k8848: a re-run moves the epoch to the trunk.
        if is_consolidated {
            crate::workspace::kept::refuse_trunk_dropping_kept(&root, "HEAD")?;
        } else if is_v2_maw {
            let config = crate::workspace::MawConfig::load_or_warn(&root);
            let branch_ref = format!("refs/heads/{}", config.branch());
            if maw_core::refs::read_ref(&root, &branch_ref)?.is_some() {
                crate::workspace::kept::refuse_trunk_dropping_kept(&root, &branch_ref)?;
            }
        }

        if is_consolidated {
            // Already consolidated → idempotent no-op. A second `maw init` must
            // NEVER re-restructure a consolidated repo back to v2 (the bn-2itc
            // bug: brownfield idempotency used to key only on `ws/default/`,
            // which a consolidated repo lacks, so it re-ran the full v2
            // restructure and clobbered the layout).
            let result = brownfield_consolidated_init(&root).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{result}");
            if want_legacy {
                eprintln!(
                    "NOTE: --legacy-ws / MAW_LAYOUT=v2 ignored — this repo is already \
                     initialized as the consolidated (.maw/) layout. maw does not \
                     downgrade an existing repo to the legacy v2 layout."
                );
            }
        } else if is_v2_maw {
            // Existing legacy v2 maw repo → keep it on v2 (repair / no-op via
            // brownfield_init's own idempotency). Use `maw migrate` to move to
            // consolidated.
            let result = brownfield_init(&root, &BrownfieldInitOptions::default())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{result}");
        } else if want_legacy {
            // Fresh existing git repo, user explicitly opted into legacy v2
            // (bare root + ws/default/ + file move).
            let result = brownfield_init(&root, &BrownfieldInitOptions::default())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{result}");
        } else {
            // Fresh existing git repo, default → consolidated. Non-destructive:
            // root stays the live checkout, nothing is moved, .git stays normal
            // (bn-2itc issue B — the old default produced the *invasive* v2
            // layout, which moved every file into ws/default/).
            let result = brownfield_consolidated_init(&root).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{result}");
        }
    } else {
        let init_opts = if want_legacy {
            InitOptions::v2_legacy()
        } else {
            InitOptions::default()
        };
        let result = greenfield_init(&root, &init_opts).map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("{result}");
    }
    crate::git_hook::register_and_say(&root);

    Ok(())
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Initialize Manifold in an existing git repository (brownfield).
///
/// Unlike [`greenfield_init`], this function expects a `.git` to already
/// exist. It preserves all existing history and sets `epoch₀ = HEAD`.
///
/// # Steps
/// 1. Verify `.git` exists and is a valid repository
/// 2. Idempotency check — if already initialized, return early
/// 3. Detect dirty working tree — warn but continue
/// 4. Read current HEAD as epoch₀
/// 5. Detect detached HEAD — warn but continue
/// 6. Normalize to `repo.git` common-dir topology
/// 7. Set `core.bare = true`
/// 8. Remove common-dir index file (bare mode cleanup)
/// 9. Create `.manifold/` directory structure
/// 10. Set `refs/manifold/epoch/current` and `refs/manifold/ws/default`
/// 11. Create `ws/default/` via `git worktree add` (attached to configured branch)
/// 12. Move project files from root into `ws/default/`
///
/// # Errors
/// Returns [`BrownfieldInitError`] if any step fails. Partial state may remain
/// on disk — callers should display the error clearly and advise the user.
///
/// # Idempotency
/// Running this function twice is safe. If `ws/default/` already exists,
/// it returns early with `already_initialized = true`.
#[expect(
    clippy::too_many_lines,
    reason = "brownfield init performs ordered filesystem and git migration checks"
)]
pub fn brownfield_init(
    root: &Path,
    opts: &BrownfieldInitOptions,
) -> Result<BrownfieldInitResult, BrownfieldInitError> {
    let root = std::fs::canonicalize(root)?;

    // 1. Verify .git exists
    let git_dir = root.join(".git");
    if !git_dir.exists() {
        return Err(BrownfieldInitError::NotAGitRepo { path: git_dir });
    }

    // 2. Verify it is a valid git repo
    bf_verify_git_repo(&root)?;

    // 2b. Migrate legacy v2 common-dir layout (.git directory) to
    // canonical repo.git topology before further checks.
    let _migrated_common_dir = bf_maybe_migrate_legacy_common_dir(&root)?;

    // 3. Idempotency/repair: ws/default/ already exists.
    let ws_default = root.join("ws").join("default");
    if ws_default.exists() {
        layout::init_manifold_dir(&root).map_err(BrownfieldInitError::Layout)?;
        // Clean up stale worktree registrations so list/status don't report
        // ghost workspaces from deleted directories.
        let _ = bf_prune_worktrees(&root);

        let mut epoch_resynced_from = None;
        let mut epoch0 = match manifold_refs::read_epoch_current(&root) {
            Ok(Some(oid)) => {
                EpochId::new(oid.as_str()).map_err(|e| BrownfieldInitError::GitCommand {
                    command: format!("git rev-parse {}", manifold_refs::EPOCH_CURRENT),
                    stderr: format!("invalid OID: {e}"),
                    exit_code: None,
                })?
            }
            Ok(None) => {
                // Freshly initialize epoch ref in already-initialized repos
                // that predate manifold refs.
                let head = bf_get_head_oid(&root)?;
                bf_set_epoch_ref(&root, &head)?;
                head
            }
            Err(e) => {
                return Err(BrownfieldInitError::GitCommand {
                    command: format!("git rev-parse {}", manifold_refs::EPOCH_CURRENT),
                    stderr: e.to_string(),
                    exit_code: None,
                });
            }
        };

        // If the configured branch tip has moved ahead of epoch/current
        // (for example via direct commits outside maw), resync epoch/current
        // so merge COMMIT preflight does not fail with stale expected epoch.
        let configured_branch = bf_configured_branch(&root)?;
        let branch_ref = format!("refs/heads/{configured_branch}");
        if let Some(branch_head) = bf_get_ref_oid(&root, &branch_ref)?
            && epoch0 != branch_head
            && bf_is_ancestor(&root, &epoch0, &branch_head)?
        {
            bf_set_epoch_ref(&root, &branch_head)?;
            epoch_resynced_from = Some(epoch0);
            epoch0 = branch_head;
        }

        // Self-heal legacy/broken states where ws/default exists but is no
        // longer a registered git worktree (missing .git link/admin record).
        bf_ensure_default_workspace_registered(&root, &ws_default, &epoch0)?;

        // Keep default branch workspace attached to configured branch, even if
        // epoch refs are stale and the worktree was detached.
        bf_align_default_workspace_to_configured_branch(&root, &ws_default)?;

        // Keep workspace state ref aligned with current ws/default HEAD.
        bf_set_default_workspace_ref(&root, &bf_get_workspace_head_oid(&ws_default)?)?;

        let cleaned_count = if opts.clean_root_tracked_files {
            bf_move_root_project_entries(&root, &ws_default, RootMoveMode::PreserveExisting)?
        } else {
            0
        };

        let head_branch = bf_detect_head_branch(&root);
        return Ok(BrownfieldInitResult {
            repo_root: root,
            default_workspace: ws_default,
            epoch0,
            epoch_resynced_from,
            head_branch,
            already_initialized: true,
            dirty_files_at_root: Vec::new(),
            cleaned_root_files: cleaned_count,
            consolidated: false,
        });
    }

    // 4. Check dirty working tree (warn but proceed)
    let dirty_files = bf_get_dirty_files(&root)?;
    if !dirty_files.is_empty() {
        eprintln!(
            "WARNING: dirty working tree — {} modified file(s):",
            dirty_files.len()
        );
        for f in &dirty_files {
            eprintln!("  M  {}", f.display());
        }
        eprintln!("  Uncommitted changes will be moved into ws/default/.");
        eprintln!("  Commit them there if you want to include them in a later epoch.");
    }

    // 5. Get current HEAD as epoch₀
    let epoch0 = bf_get_head_oid(&root)?;

    // 6. Detect detached HEAD (warn but proceed)
    let head_branch = bf_detect_head_branch(&root);
    if head_branch.is_none() {
        eprintln!(
            "WARNING: HEAD is detached. Epoch₀ set to the current detached HEAD ({}).",
            &epoch0.as_str()[..12]
        );
        eprintln!("  To attach HEAD to a branch after init, run inside ws/default/:");
        eprintln!("    git checkout -b <branch-name>");
    }

    // 6. Normalize to repo.git topology
    bf_normalize_common_dir_to_repo_git(&root)?;

    // 7. Set core.bare = true
    bf_set_bare_mode(&root)?;

    // 8. Remove common-dir index file (bare mode cleanup)
    bf_clean_root_index(&root)?;

    // 9. Create .manifold/ directory structure
    layout::init_manifold_dir(&root).map_err(BrownfieldInitError::Layout)?;

    // 10. Set refs/manifold/epoch/current and refs/manifold/ws/default → HEAD
    bf_set_epoch_ref(&root, &epoch0)?;
    bf_set_default_workspace_ref(&root, &epoch0)?;

    // 11. Create ws/default/ worktree attached to the configured branch
    let ws_dir = root.join("ws");
    std::fs::create_dir_all(&ws_dir)?;
    bf_create_default_workspace(&root, &ws_default)?;

    // 12. Move all non-structural root project entries into ws/default/.
    let cleaned_count = if opts.clean_root_tracked_files {
        bf_move_root_project_entries(&root, &ws_default, RootMoveMode::ReplaceExisting)?
    } else {
        0
    };

    Ok(BrownfieldInitResult {
        repo_root: root,
        default_workspace: ws_default,
        epoch0,
        epoch_resynced_from: None,
        head_branch,
        already_initialized: false,
        dirty_files_at_root: dirty_files,
        cleaned_root_files: cleaned_count,
        consolidated: false,
    })
}

/// Initialize Manifold into an existing git repository **without restructuring
/// it** — the consolidated `.maw/` layout (bn-2itc).
///
/// Unlike [`brownfield_init`] (which converts the repo to a bare `repo.git`
/// topology and moves every project file into `ws/default/`), this keeps the
/// existing normal `.git/` and leaves every file where it is. The repo root
/// *is* the default workspace. The only on-disk additions are the `.maw/`
/// admin tree and a `/.maw/` entry appended to the root `.gitignore`.
///
/// This is the gentle path used for:
/// - a fresh existing repo where the user did not ask for the legacy layout, and
/// - an **idempotent re-run** of `maw init` on a repo that is already
///   consolidated (the bug behind bn-2itc: a second `maw init` — e.g. via
///   `edict init` — must NOT re-restructure a consolidated repo into v2).
///
/// # Errors
/// Returns [`BrownfieldInitError`] if `.git` is missing/invalid, HEAD is unborn,
/// or admin-tree / ref setup fails.
pub fn brownfield_consolidated_init(
    root: &Path,
) -> Result<BrownfieldInitResult, BrownfieldInitError> {
    let root = std::fs::canonicalize(root)?;

    // 1. Verify it is a real git repo.
    let git_dir = root.join(".git");
    if !git_dir.exists() {
        return Err(BrownfieldInitError::NotAGitRepo { path: git_dir });
    }
    bf_verify_git_repo(&root)?;

    // Already consolidated? Then this whole call is an idempotent repair/no-op
    // and we must not touch the user's files or layout.
    let already_initialized =
        layout::LayoutFlavor::detect(&root) == layout::LayoutFlavor::ConsolidatedMawDir;

    // 2. epoch₀ = current HEAD (preserves all existing history).
    let epoch0 = bf_get_head_oid(&root)?;
    let head_branch = bf_detect_head_branch(&root);
    if head_branch.is_none() && !already_initialized {
        eprintln!(
            "WARNING: HEAD is detached. Epoch₀ set to the current detached HEAD ({}).",
            &epoch0.as_str()[..12]
        );
        eprintln!("  To attach HEAD to a branch after init, run: git checkout -b <branch-name>");
    }

    // 3. Create/repair the `.maw/` admin tree (manifold/, workspaces/, cache/,
    //    .maw/.gitignore, config.toml). Idempotent.
    layout::init_manifold_layout(&root, layout::LayoutFlavor::ConsolidatedMawDir)
        .map_err(BrownfieldInitError::Layout)?;

    // 4. Ensure the root `.gitignore` ignores `/.maw/` (and siblings) so the
    //    admin tree is not reported as untracked and the merge engine's
    //    checkout never deletes it. Working-tree change only — not committed,
    //    matching `maw migrate`'s finalize step.
    ensure_consolidated_root_gitignore(&root).map_err(|e| match e {
        InitError::Io(io) => BrownfieldInitError::Io(io),
        other => BrownfieldInitError::GitCommand {
            command: "write consolidated .gitignore".to_owned(),
            stderr: other.to_string(),
            exit_code: None,
        },
    })?;

    // 5. Point the manifold refs at HEAD (idempotent: a re-run just re-asserts
    //    the same OID; if the epoch ref drifted behind the branch we resync it).
    let epoch_resynced_from = match manifold_refs::read_epoch_current(&root) {
        Ok(Some(prev)) if prev.as_str() != epoch0.as_str() => EpochId::new(prev.as_str()).ok(),
        _ => None,
    };
    bf_set_epoch_ref(&root, &epoch0)?;
    bf_set_default_workspace_ref(&root, &epoch0)?;

    Ok(BrownfieldInitResult {
        repo_root: root.clone(),
        // Consolidated: the root checkout IS the default workspace.
        default_workspace: root,
        epoch0,
        epoch_resynced_from,
        head_branch,
        already_initialized,
        dirty_files_at_root: Vec::new(),
        cleaned_root_files: 0,
        consolidated: true,
    })
}

// ---------------------------------------------------------------------------
// Brownfield internal helpers
// ---------------------------------------------------------------------------

/// Verify that the directory is a valid git repository.
fn bf_verify_git_repo(root: &Path) -> Result<(), BrownfieldInitError> {
    maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git rev-parse --git-dir".to_owned(),
        stderr: format!("not a git repository at {}: {e}", root.display()),
        exit_code: None,
    })?;
    Ok(())
}

/// Detect the current branch name. Returns `None` if HEAD is detached.
fn bf_detect_head_branch(root: &Path) -> Option<String> {
    let repo = maw_git::GixRepo::open(root).ok()?;
    repo.init_head_branch().ok().flatten()
}

/// List files with uncommitted changes (modified, added, or deleted in working tree).
fn bf_get_dirty_files(root: &Path) -> Result<Vec<PathBuf>, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git status --porcelain".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;
    // HEAD→worktree incl. staged: the legacy `git status --porcelain`
    // parser kept staged-index entries and only excluded untracked (`??`)
    // lines. `status_tracked_only()` is index→worktree only and silently
    // drops staged-but-not-re-edited paths; use the true porcelain set
    // here (bn-pfh7).
    let entries = repo
        .status_head_to_worktree()
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git status --porcelain".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?;

    // Exclude untracked paths (the legacy `??` exclusion). We can NOT do
    // this by filtering on `FileStatus::Untracked`: `status_head_to_worktree`
    // maps every untracked file to `FileStatus::Added` (gix `Summary::Added`
    // covers untracked dirwalk entries) and never yields
    // `FileStatus::Untracked`, so that predicate is dead — every untracked
    // file would leak into `dirty_files_at_root`. Brownfield step 2b has
    // already renamed `.git` → `repo.git`, and gix's dirwalk does not
    // auto-exclude a non-`.git`-named common dir, so the leak would drag the
    // entire `repo.git/` object store into `ws/default/`. Subtract the
    // explicit `list_untracked()` set instead — a staged-added file is in
    // the index and therefore never appears there, so staged adds are kept
    // exactly as the legacy parser did (bn-oas3).
    let untracked: std::collections::HashSet<String> = repo
        .list_untracked()
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git ls-files --others --exclude-standard".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?
        .into_iter()
        .collect();

    let mut dirty: Vec<PathBuf> = entries
        .into_iter()
        .filter(|e| !untracked.contains(&e.path))
        .map(|e| PathBuf::from(e.path))
        .collect();
    dirty.sort();
    dirty.dedup();
    Ok(dirty)
}

/// Get current HEAD OID. Returns `EmptyRepo` error if there are no commits.
fn bf_get_head_oid(root: &Path) -> Result<EpochId, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git rev-parse HEAD".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;

    // rev_parse_opt returns Ok(None) for unresolvable specs (including unborn
    // HEAD / empty repo). Map that to EmptyRepo so brownfield init can give a
    // helpful "no commits yet" error.
    let oid = repo
        .rev_parse_opt("HEAD")
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git rev-parse HEAD".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?
        .ok_or(BrownfieldInitError::EmptyRepo)?;

    EpochId::new(&oid.to_string()).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git rev-parse HEAD".to_owned(),
        stderr: format!("invalid OID from gix: {e}"),
        exit_code: None,
    })
}

/// Set `core.bare = true`.
fn bf_set_bare_mode(root: &Path) -> Result<(), BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "open repo".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;
    repo.write_config("core.bare", "true")
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git config core.bare true".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })
}

fn bf_normalize_common_dir_to_repo_git(root: &Path) -> Result<(), BrownfieldInitError> {
    let dot_git = root.join(".git");
    let repo_git = root.join(REPO_GIT_DIR);

    if dot_git.is_dir() && !repo_git.exists() {
        std::fs::rename(&dot_git, &repo_git)?;
        std::fs::write(&dot_git, format!("gitdir: {REPO_GIT_DIR}\n"))?;
    }

    Ok(())
}

fn bf_maybe_migrate_legacy_common_dir(root: &Path) -> Result<bool, BrownfieldInitError> {
    let dot_git = root.join(".git");
    let repo_git = root.join(REPO_GIT_DIR);

    if !dot_git.is_dir() || repo_git.exists() {
        return Ok(false);
    }

    let workspace_admin_paths = bf_collect_workspace_admin_paths(root, &dot_git)?;

    bf_normalize_common_dir_to_repo_git(root)?;

    for (ws_path, old_admin_path) in workspace_admin_paths {
        let new_admin_path = old_admin_path
            .strip_prefix(&dot_git)
            .map_or_else(|_| old_admin_path.clone(), |suffix| repo_git.join(suffix));

        std::fs::write(
            ws_path.join(".git"),
            format!("gitdir: {}\n", new_admin_path.display()),
        )?;
    }

    Ok(true)
}

fn bf_prune_worktrees(root: &Path) -> Result<(), BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git worktree prune".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;
    let kept = repo
        .worktree_prune()
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git worktree prune".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?;
    crate::workspace::note_kept_commits(&kept);
    Ok(())
}

fn bf_is_registered_worktree(root: &Path, ws_path: &Path) -> Result<bool, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git worktree list --porcelain".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;

    // worktree_list() does NOT include the main worktree — only linked ones.
    // The brownfield default workspace is always a linked worktree (created
    // via `git worktree add`), so this matches the legacy CLI behavior for
    // the only caller (`bf_ensure_default_workspace_registered`).
    let worktrees = repo
        .worktree_list()
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git worktree list --porcelain".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?;

    let target = std::fs::canonicalize(ws_path).unwrap_or_else(|_| ws_path.to_path_buf());
    for wt in worktrees {
        let listed = std::fs::canonicalize(&wt.path).unwrap_or(wt.path);
        if listed == target {
            return Ok(true);
        }
    }
    Ok(false)
}

fn bf_workspace_git_usable(ws_path: &Path) -> bool {
    // gix opens both linked-worktree .git files and full .git directories.
    // A successful open with a workdir is the gix equivalent of
    // `git rev-parse --is-inside-work-tree` printing `true`.
    maw_git::GixRepo::open(ws_path)
        .ok()
        .and_then(|r| r.workdir().map(std::path::Path::to_path_buf))
        .is_some()
}

/// The configured branch; an invalid `.maw.toml` refuses (bn-qi5br) rather
/// than silently initializing against `main`.
fn bf_configured_branch(root: &Path) -> Result<String, BrownfieldInitError> {
    MawConfig::require(root, "maw init")
        .map(|cfg| cfg.branch().to_string())
        .map_err(|e| BrownfieldInitError::Config(e.to_string()))
}

fn bf_ref_exists(root: &Path, ref_name: &str) -> bool {
    let Ok(repo) = maw_git::GixRepo::open(root) else {
        return false;
    };
    matches!(repo.rev_parse_opt(ref_name), Ok(Some(_)))
}

fn bf_get_ref_oid(root: &Path, ref_name: &str) -> Result<Option<EpochId>, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: format!("git rev-parse --verify {ref_name}"),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;

    let Some(oid) = repo
        .rev_parse_opt(ref_name)
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: format!("git rev-parse --verify {ref_name}"),
            stderr: e.to_string(),
            exit_code: None,
        })?
    else {
        return Ok(None);
    };

    let epoch = EpochId::new(&oid.to_string()).map_err(|e| BrownfieldInitError::GitCommand {
        command: format!("git rev-parse --verify {ref_name}"),
        stderr: format!("invalid OID from gix: {e}"),
        exit_code: None,
    })?;
    Ok(Some(epoch))
}

fn bf_is_ancestor(
    root: &Path,
    ancestor: &EpochId,
    descendant: &EpochId,
) -> Result<bool, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: format!(
            "git merge-base --is-ancestor {} {}",
            ancestor.as_str(),
            descendant.as_str()
        ),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;

    let cmd = format!(
        "git merge-base --is-ancestor {} {}",
        ancestor.as_str(),
        descendant.as_str()
    );
    let ancestor_oid = maw_git::GitOid::from_str(ancestor.as_str()).map_err(|e| {
        BrownfieldInitError::GitCommand {
            command: cmd.clone(),
            stderr: format!("invalid ancestor OID: {e}"),
            exit_code: None,
        }
    })?;
    let descendant_oid = maw_git::GitOid::from_str(descendant.as_str()).map_err(|e| {
        BrownfieldInitError::GitCommand {
            command: cmd.clone(),
            stderr: format!("invalid descendant OID: {e}"),
            exit_code: None,
        }
    })?;

    repo.is_ancestor(ancestor_oid, descendant_oid)
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: cmd,
            stderr: e.to_string(),
            exit_code: None,
        })
}

fn bf_workspace_branch(ws_path: &Path) -> Option<String> {
    let repo = maw_git::GixRepo::open(ws_path).ok()?;
    repo.init_head_branch().ok().flatten()
}

fn bf_align_default_workspace_to_configured_branch(
    root: &Path,
    ws_path: &Path,
) -> Result<(), BrownfieldInitError> {
    let branch = bf_configured_branch(root)?;
    let branch_ref = format!("refs/heads/{branch}");
    if !bf_ref_exists(root, &branch_ref) {
        return Ok(());
    }

    if bf_workspace_branch(ws_path).as_deref() == Some(branch.as_str()) {
        return Ok(());
    }

    if let Some(tip) = bf_get_ref_oid(root, &branch_ref)? {
        crate::workspace::off_branch::refuse(ws_path, "default", &branch, tip.as_str())
            .map_err(|e| BrownfieldInitError::Config(format!("{e:#}")))?;
    }

    if bf_workspace_branch(ws_path).is_none() {
        // Detached default workspace: move detached HEAD/index to the
        // configured branch tip without touching worktree files, then attach.
        // TODO(gix): `git reset --mixed` and `git switch` (detached-HEAD →
        // attached-branch conversion) have no GitRepo trait equivalents; keep
        // CLI until attached-HEAD worktree primitives land.
        bf_run_git(ws_path, &["reset", "--mixed", &branch_ref])?;
    }

    // TODO(gix): see reset comment above. `git switch <branch>` requires
    // attaching HEAD to a branch ref with worktree/index sync; not yet in
    // GitRepo. Keep CLI.
    bf_run_git(ws_path, &["switch", &branch])
}

fn bf_ensure_default_workspace_registered(
    root: &Path,
    ws_path: &Path,
    epoch: &EpochId,
) -> Result<(), BrownfieldInitError> {
    if bf_workspace_git_usable(ws_path) && bf_is_registered_worktree(root, ws_path)? {
        return Ok(());
    }

    bf_repair_default_workspace_registration(root, ws_path, epoch)
}

fn bf_repair_default_workspace_registration(
    root: &Path,
    ws_path: &Path,
    _epoch: &EpochId,
) -> Result<(), BrownfieldInitError> {
    let ws_parent = ws_path.parent().ok_or_else(|| {
        BrownfieldInitError::Io(io::Error::other(
            "default workspace path has no parent directory",
        ))
    })?;
    let backup_path = ws_parent.join(".default-init-repair-backup");

    if backup_path.exists() {
        return Err(BrownfieldInitError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "cannot repair default workspace: backup path already exists at {}",
                backup_path.display()
            ),
        )));
    }

    std::fs::rename(ws_path, &backup_path)?;

    // Prune stale registration from the moved workspace before re-attaching.
    let _ = bf_prune_worktrees(root);

    let branch = bf_configured_branch(root)?;
    // TODO(gix): `git worktree add <path> <branch>` is an attached-HEAD
    // operation. maw_git::worktree_add only supports detached HEAD; keep
    // CLI until an attached variant lands.
    let add_result = bf_run_git(
        root,
        &[
            "worktree",
            "add",
            ws_path.to_str().unwrap_or("ws/default"),
            &branch,
        ],
    );

    if let Err(err) = add_result {
        // Best effort rollback: restore the original directory.
        let _ = std::fs::rename(&backup_path, ws_path);
        return Err(err);
    }

    if let Err(err) = bf_restore_workspace_backup_overwrite(&backup_path, ws_path) {
        return Err(BrownfieldInitError::Io(io::Error::other(format!(
            "default workspace was reattached but restoring files failed: {err}; backup retained at {}",
            backup_path.display()
        ))));
    }

    std::fs::remove_dir_all(&backup_path)?;
    Ok(())
}

fn bf_restore_workspace_backup_overwrite(
    backup: &Path,
    workspace: &Path,
) -> Result<(), BrownfieldInitError> {
    for entry in std::fs::read_dir(backup)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }

        let src = entry.path();
        let dst = workspace.join(&name);
        if dst.exists() {
            if dst.is_dir() {
                std::fs::remove_dir_all(&dst)?;
            } else {
                std::fs::remove_file(&dst)?;
            }
        }
        std::fs::rename(src, dst)?;
    }

    Ok(())
}

fn bf_collect_workspace_admin_paths(
    root: &Path,
    dot_git: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, BrownfieldInitError> {
    let ws_root = root.join("ws");
    if !ws_root.exists() {
        return Ok(Vec::new());
    }

    let mut mappings = Vec::new();
    for entry in std::fs::read_dir(&ws_root)? {
        let entry = entry?;
        let ws_path = entry.path();
        if !ws_path.is_dir() {
            continue;
        }

        let ws_git = ws_path.join(".git");
        if !ws_git.is_file() {
            continue;
        }

        let content = std::fs::read_to_string(&ws_git)?;
        let Some(raw_gitdir) = content.trim().strip_prefix("gitdir:") else {
            continue;
        };
        let raw_gitdir = raw_gitdir.trim();

        let candidate = PathBuf::from(raw_gitdir);
        let admin_path = if candidate.is_absolute() {
            candidate
        } else {
            ws_path.join(candidate)
        };

        // Only rewrite admin paths that still point at the legacy .git dir.
        if admin_path.starts_with(dot_git) {
            mappings.push((ws_path, admin_path));
        }
    }

    Ok(mappings)
}

/// Remove common-dir `index` (bare mode cleanup — no working tree at root).
fn bf_clean_root_index(root: &Path) -> Result<(), BrownfieldInitError> {
    let common_dir = bf_git_common_dir(root)?;
    let index = common_dir.join("index");
    if index.exists() {
        std::fs::remove_file(&index)?;
    }
    Ok(())
}

fn bf_git_common_dir(root: &Path) -> Result<PathBuf, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(root).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git rev-parse --path-format=absolute --git-common-dir".to_owned(),
        stderr: format!("failed to open repo: {e}"),
        exit_code: None,
    })?;
    Ok(repo.common_dir().to_path_buf())
}

/// Set `refs/manifold/epoch/current` to the given epoch commit.
///
/// Delegates to the shared [`maw_core::refs`] module.
fn bf_set_epoch_ref(root: &Path, epoch: &EpochId) -> Result<(), BrownfieldInitError> {
    let ref_name = manifold_refs::EPOCH_CURRENT;
    manifold_refs::write_ref(root, ref_name, epoch.oid()).map_err(|e| BrownfieldInitError::RefSet {
        ref_name: ref_name.to_owned(),
        message: e.to_string(),
    })
}

fn bf_set_default_workspace_ref(root: &Path, epoch: &EpochId) -> Result<(), BrownfieldInitError> {
    let ref_name = manifold_refs::workspace_state_ref("default");
    manifold_refs::write_ref(root, &ref_name, epoch.oid()).map_err(|e| {
        BrownfieldInitError::RefSet {
            ref_name,
            message: e.to_string(),
        }
    })
}

fn bf_get_workspace_head_oid(ws_path: &Path) -> Result<EpochId, BrownfieldInitError> {
    let repo = maw_git::GixRepo::open(ws_path).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git rev-parse HEAD".to_owned(),
        stderr: format!("failed to open workspace repo: {e}"),
        exit_code: None,
    })?;

    let oid = repo
        .rev_parse_opt("HEAD")
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: "git rev-parse HEAD".to_owned(),
            stderr: e.to_string(),
            exit_code: None,
        })?
        .ok_or_else(|| BrownfieldInitError::GitCommand {
            command: "git rev-parse HEAD".to_owned(),
            stderr: "workspace HEAD is unborn".to_owned(),
            exit_code: None,
        })?;

    EpochId::new(&oid.to_string()).map_err(|e| BrownfieldInitError::GitCommand {
        command: "git rev-parse HEAD".to_owned(),
        stderr: format!("invalid OID from gix: {e}"),
        exit_code: None,
    })
}

/// Create the default workspace at `ws/default/` using `git worktree add`.
fn bf_create_default_workspace(root: &Path, ws_path: &Path) -> Result<(), BrownfieldInitError> {
    let branch = bf_configured_branch(root)?;
    // TODO(gix): `git worktree add <path> <branch>` is an attached-HEAD
    // operation. maw_git::worktree_add only supports detached HEAD; keep
    // CLI until an attached variant lands.
    bf_run_git(
        root,
        &[
            "worktree",
            "add",
            ws_path.to_str().unwrap_or("ws/default"),
            &branch,
        ],
    )
}

/// Move every non-structural root entry into `ws/default/`.
///
/// This intentionally uses a small allowlist. Dot-prefixed project files such
/// as `.bones/`, `.github/`, `.gitignore`, and `.maw.toml` are workspace
/// content, not root metadata.
fn bf_move_root_project_entries(
    root: &Path,
    ws_default: &Path,
    mode: RootMoveMode,
) -> Result<usize, BrownfieldInitError> {
    let mut moved = 0usize;

    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if bf_is_structural_root_entry(&name) {
            continue;
        }

        let src = entry.path();
        let dst = ws_default.join(name.as_ref());
        bf_move_entry_into_workspace(&src, &dst, mode)?;
        moved += 1;
    }

    Ok(moved)
}

#[derive(Clone, Copy)]
enum RootMoveMode {
    ReplaceExisting,
    PreserveExisting,
}

fn bf_is_structural_root_entry(name: &str) -> bool {
    matches!(name, ".git" | ".manifold" | REPO_GIT_DIR | "ws")
}

fn bf_move_entry_into_workspace(
    src: &Path,
    dst: &Path,
    mode: RootMoveMode,
) -> Result<(), BrownfieldInitError> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        bf_move_dir_into_workspace(src, dst, mode)
    } else {
        bf_move_file_into_workspace(src, dst, mode)
    }
}

fn bf_move_dir_into_workspace(
    src: &Path,
    dst: &Path,
    mode: RootMoveMode,
) -> Result<(), BrownfieldInitError> {
    if dst.exists() {
        if !dst.is_dir() {
            if matches!(mode, RootMoveMode::PreserveExisting) {
                let conflict_dst = bf_next_root_cleanup_path(dst);
                return bf_move_dir_into_workspace(src, &conflict_dst, mode);
            }
            return Err(BrownfieldInitError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "cannot move directory {} over non-directory {}",
                    src.display(),
                    dst.display()
                ),
            )));
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(src, dst)?;
        return Ok(());
    }

    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        bf_move_entry_into_workspace(&child_src, &child_dst, mode)?;
    }

    std::fs::remove_dir(src)?;
    Ok(())
}

fn bf_move_file_into_workspace(
    src: &Path,
    dst: &Path,
    mode: RootMoveMode,
) -> Result<(), BrownfieldInitError> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if dst.exists() || std::fs::symlink_metadata(dst).is_ok() {
        if matches!(mode, RootMoveMode::PreserveExisting) {
            if bf_regular_files_match(src, dst)? {
                std::fs::remove_file(src)?;
                return Ok(());
            }
            let conflict_dst = bf_next_root_cleanup_path(dst);
            return bf_move_file_into_workspace(src, &conflict_dst, RootMoveMode::PreserveExisting);
        }

        let dst_meta = std::fs::symlink_metadata(dst)?;
        if dst_meta.is_dir() {
            return Err(BrownfieldInitError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "cannot move file {} over directory {}",
                    src.display(),
                    dst.display()
                ),
            )));
        }
        std::fs::remove_file(dst)?;
    }

    std::fs::rename(src, dst)?;
    Ok(())
}

fn bf_regular_files_match(src: &Path, dst: &Path) -> Result<bool, BrownfieldInitError> {
    let src_meta = std::fs::symlink_metadata(src)?;
    let dst_meta = std::fs::symlink_metadata(dst)?;
    if !src_meta.is_file() || !dst_meta.is_file() {
        return Ok(false);
    }
    if src_meta.len() != dst_meta.len() {
        return Ok(false);
    }
    Ok(std::fs::read(src)? == std::fs::read(dst)?)
}

fn bf_next_root_cleanup_path(dst: &Path) -> PathBuf {
    for suffix in ["root", "root-1", "root-2", "root-3", "root-4"] {
        let candidate = PathBuf::from(format!("{}.{}", dst.display(), suffix));
        if !candidate.exists() && std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    PathBuf::from(format!("{}.root-extra", dst.display()))
}

/// Run a git command and check for success.
///
/// Used only by attached-HEAD worktree operations (`worktree add <path>
/// <branch>`, `reset --mixed <branch>`, `switch <branch>`) that have no
/// `GitRepo` trait equivalent yet — see TODO(gix) markers at call sites.
fn bf_run_git(root: &Path, args: &[&str]) -> Result<(), BrownfieldInitError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| BrownfieldInitError::GitCommand {
            command: format!("git {}", args.join(" ")),
            stderr: format!("failed to spawn: {e}"),
            exit_code: None,
        })?;

    if output.status.success() {
        Ok(())
    } else {
        Err(BrownfieldInitError::GitCommand {
            command: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            exit_code: output.status.code(),
        })
    }
}

// ---------------------------------------------------------------------------
// Brownfield tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod brownfield_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Set up a real git repo with an initial commit and some tracked files.
    fn setup_existing_repo(dir: &Path) -> EpochId {
        use maw_git::test_support::{commit_all, init_test_repo_at};

        // bn-5rdz: use shared helpers — `init_test_repo_at` runs `git init`
        // + identity config + disables gpgsign in one call; `commit_all`
        // stages all changes and returns the new HEAD oid.
        init_test_repo_at(dir);

        // Seed files
        fs::write(dir.join("README.md"), "# My Project\n").expect("operation should succeed");
        fs::write(dir.join("main.rs"), "fn main() {}\n").expect("operation should succeed");
        fs::create_dir_all(dir.join("src")).expect("operation should succeed");
        fs::write(dir.join("src/lib.rs"), "// lib\n").expect("operation should succeed");

        let oid = commit_all(dir, "initial commit");
        EpochId::new(&oid).expect("operation should succeed")
    }

    fn setup_legacy_initialized_repo(dir: &Path) -> EpochId {
        let head = setup_existing_repo(dir);

        Command::new("git")
            .args(["config", "core.bare", "true"])
            .current_dir(dir)
            .output()
            .expect("operation should succeed");

        layout::init_manifold_dir(dir).expect("operation should succeed");
        manifold_refs::write_ref(dir, manifold_refs::EPOCH_CURRENT, head.oid())
            .expect("operation should succeed");
        manifold_refs::write_ref(
            dir,
            &manifold_refs::workspace_state_ref("default"),
            head.oid(),
        )
        .expect("operation should succeed");

        fs::create_dir_all(dir.join("ws")).expect("operation should succeed");
        Command::new("git")
            .args(["worktree", "add", "--detach", "ws/default", head.as_str()])
            .current_dir(dir)
            .output()
            .expect("operation should succeed");

        head
    }

    /// Read a git ref from a directory.
    fn read_ref(root: &Path, ref_name: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["rev-parse", ref_name])
            .current_dir(root)
            .output()
            .ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            None
        }
    }

    fn git_common_dir(root: &Path) -> PathBuf {
        let output = Command::new("git")
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(root)
            .output()
            .expect("git rev-parse --git-common-dir should succeed");
        assert!(output.status.success());
        PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
    }

    fn worktree_paths(root: &Path) -> Vec<String> {
        let output = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(root)
            .output()
            .expect("git worktree list --porcelain should succeed");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                line.strip_prefix("worktree ")
                    .map(std::borrow::ToOwned::to_owned)
            })
            .collect()
    }

    fn root_entries(root: &Path) -> Vec<String> {
        let mut entries = fs::read_dir(root)
            .expect("read repo root")
            .map(|entry| {
                entry
                    .expect("read root entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    fn assert_root_contains_only_structural_entries(root: &Path) {
        assert_eq!(
            root_entries(root),
            [".git", ".manifold", "repo.git", "ws"],
            "repo root should contain only maw structural entries"
        );
    }

    #[test]
    fn brownfield_rejects_missing_git() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        // No .git/ here
        let err = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect_err("operation should fail");
        assert!(
            matches!(err, BrownfieldInitError::NotAGitRepo { .. }),
            "expected NotAGitRepo, got: {err}"
        );
    }

    #[test]
    fn brownfield_rejects_empty_repo() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();

        // bn-5rdz: init via shared helper; no commits yet so this stays empty.
        maw_git::test_support::init_test_repo_at(root);

        let err = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect_err("operation should fail");
        assert!(
            matches!(err, BrownfieldInitError::EmptyRepo),
            "expected EmptyRepo, got: {err}"
        );
    }

    #[test]
    fn brownfield_creates_manifold_dir() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        assert!(root.join(".manifold").is_dir());
        assert!(root.join(".manifold/epochs").is_dir());
        assert!(root.join(".manifold/artifacts").is_dir());
        assert!(root.join(".manifold/config.toml").is_file());
    }

    // ---- bn-2itc: brownfield consolidated init (non-destructive) ----

    #[test]
    fn brownfield_consolidated_is_non_destructive() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let head = setup_existing_repo(root);

        let result =
            brownfield_consolidated_init(root).expect("consolidated brownfield should succeed");

        // Consolidated markers present.
        assert!(result.consolidated);
        assert!(root.join(".maw/manifold").is_dir());
        assert_eq!(
            layout::LayoutFlavor::detect(root),
            layout::LayoutFlavor::ConsolidatedMawDir
        );

        // NON-destructive: .git stays a normal dir, files stay at root, no
        // bare repo.git and no ws/ tree.
        assert!(root.join(".git").is_dir(), ".git must stay a normal dir");
        assert!(root.join("README.md").is_file(), "files stay at root");
        assert!(root.join("src/lib.rs").is_file(), "files stay at root");
        assert!(!root.join("ws").exists(), "no ws/ tree in consolidated");
        assert!(!root.join("repo.git").exists(), "no bare repo.git");

        // Root IS the default workspace; epoch₀ = HEAD.
        assert_eq!(
            result.default_workspace,
            std::fs::canonicalize(root).expect("canonicalize root")
        );
        assert_eq!(result.epoch0, head);
        assert!(!result.already_initialized);

        // .gitignore ignores the admin tree.
        let gi = fs::read_to_string(root.join(".gitignore")).expect("gitignore");
        assert!(gi.contains("/.maw/"), ".gitignore must ignore /.maw/");
    }

    #[test]
    fn brownfield_consolidated_is_idempotent_no_restructure() {
        // The bn-2itc bug: a second `maw init` on an already-consolidated repo
        // used to re-run the v2 restructure (because idempotency keyed only on
        // ws/default/, which consolidated repos lack). Re-running the
        // consolidated path must be an idempotent no-op.
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        setup_existing_repo(root);

        brownfield_consolidated_init(root).expect("first init");
        let second = brownfield_consolidated_init(root).expect("second init");

        assert!(second.already_initialized, "re-run is a no-op");
        assert!(second.consolidated);
        // Layout untouched: still consolidated, still a normal .git, no v2 cruft.
        assert_eq!(
            layout::LayoutFlavor::detect(root),
            layout::LayoutFlavor::ConsolidatedMawDir
        );
        assert!(root.join(".git").is_dir());
        assert!(!root.join("ws").exists(), "must not restructure to v2");
        assert!(!root.join("repo.git").exists(), "must not go bare");
        assert!(root.join("README.md").is_file(), "files must not move");
    }

    #[test]
    fn brownfield_consolidated_rejects_missing_git() {
        let dir = tempdir().expect("tempdir");
        let err = brownfield_consolidated_init(dir.path()).expect_err("no .git -> error");
        assert!(matches!(err, BrownfieldInitError::NotAGitRepo { .. }));
    }

    #[test]
    fn brownfield_sets_epoch_ref_to_head() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        let initial_head = setup_existing_repo(root);

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        // epoch₀ matches initial HEAD
        assert_eq!(result.epoch0, initial_head);

        // refs/manifold/epoch/current points to HEAD
        let ref_oid =
            read_ref(root, "refs/manifold/epoch/current").expect("operation should succeed");
        assert_eq!(ref_oid, initial_head.as_str());
    }

    #[test]
    fn brownfield_creates_default_workspace() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        assert!(result.default_workspace.is_dir());
        assert!(result.default_workspace.ends_with("ws/default"));

        // ws/default/ contains the tracked files
        assert!(result.default_workspace.join("README.md").exists());
        assert!(result.default_workspace.join("main.rs").exists());
        assert!(result.default_workspace.join("src/lib.rs").exists());
    }

    #[test]
    fn brownfield_sets_bare_mode() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        let out = Command::new("git")
            .args(["config", "core.bare"])
            .current_dir(root)
            .output()
            .expect("operation should succeed");
        let val = String::from_utf8_lossy(&out.stdout);
        assert_eq!(val.trim(), "true", "core.bare should be true");
        assert!(
            root.join(".git").is_file(),
            ".git should be gitfile after init"
        );
        assert!(
            root.join(REPO_GIT_DIR).is_dir(),
            "repo.git should exist after init"
        );
    }

    #[test]
    fn brownfield_removes_tracked_files_from_root() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        // Before init: files exist at root
        assert!(root.join("README.md").exists());
        assert!(root.join("main.rs").exists());

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        // After init: tracked files removed from root (now in ws/default/)
        assert!(
            !root.join("README.md").exists(),
            "README.md should be removed from root"
        );
        assert!(
            !root.join("main.rs").exists(),
            "main.rs should be removed from root"
        );
        assert!(result.cleaned_root_files > 0);

        // But files are present in ws/default/
        assert!(result.default_workspace.join("README.md").exists());
        assert!(result.default_workspace.join("main.rs").exists());
    }

    #[test]
    fn brownfield_moves_dotdirs_notes_and_ignored_files_into_default() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        fs::write(root.join(".gitignore"), ".bones/cache/\n").expect("write .gitignore");
        fs::create_dir_all(root.join(".bones/events")).expect("create .bones events");
        fs::write(
            root.join(".bones/events/2026-05.events"),
            "{\"event\":\"tracked\"}\n",
        )
        .expect("write tracked bones event");
        fs::create_dir_all(root.join("notes")).expect("create notes");
        fs::write(root.join("notes/plan.md"), "tracked notes\n").expect("write notes");

        Command::new("git")
            .args([
                "add",
                ".gitignore",
                ".bones/events/2026-05.events",
                "notes/plan.md",
            ])
            .current_dir(root)
            .output()
            .expect("git add");
        Command::new("git")
            .args(["commit", "-m", "add project metadata"])
            .current_dir(root)
            .output()
            .expect("git commit");

        fs::create_dir_all(root.join(".bones/cache")).expect("create .bones cache");
        fs::write(root.join(".bones/cache/state.db"), "ignored state\n")
            .expect("write ignored bones state");
        fs::write(root.join(".bones/local.json"), "{\"local\":true}\n")
            .expect("write untracked bones file");

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        assert_root_contains_only_structural_entries(root);
        assert!(result.cleaned_root_files > 0);

        let ws = &result.default_workspace;
        assert!(ws.join(".gitignore").is_file());
        assert!(ws.join(".bones/events/2026-05.events").is_file());
        assert_eq!(
            fs::read_to_string(ws.join(".bones/cache/state.db")).expect("read ignored state"),
            "ignored state\n"
        );
        assert_eq!(
            fs::read_to_string(ws.join(".bones/local.json")).expect("read local bones file"),
            "{\"local\":true}\n"
        );
        assert_eq!(
            fs::read_to_string(ws.join("notes/plan.md")).expect("read notes"),
            "tracked notes\n"
        );
    }

    #[test]
    fn brownfield_moves_dirty_tracked_files_into_default() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        fs::write(root.join("README.md"), "# My Project\nlocal edit\n")
            .expect("write dirty README");

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        assert_root_contains_only_structural_entries(root);
        assert_eq!(result.dirty_files_at_root, [PathBuf::from("README.md")]);
        assert_eq!(
            fs::read_to_string(result.default_workspace.join("README.md"))
                .expect("read moved README"),
            "# My Project\nlocal edit\n"
        );
    }

    #[test]
    fn brownfield_can_preserve_root_tracked_files_when_cleanup_disabled() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        let opts = BrownfieldInitOptions {
            clean_root_tracked_files: false,
        };
        let result = brownfield_init(root, &opts).expect("operation should succeed");

        // Root project entries are intentionally preserved.
        assert!(root.join("README.md").exists());
        assert!(root.join("main.rs").exists());
        assert_eq!(result.cleaned_root_files, 0);

        // The default workspace still has the full tracked tree.
        assert!(result.default_workspace.join("README.md").exists());
        assert!(result.default_workspace.join("main.rs").exists());
    }

    #[test]
    fn brownfield_cleans_empty_subdirs() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        assert_root_contains_only_structural_entries(root);
    }

    #[test]
    fn brownfield_is_idempotent() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        let result1 = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(!result1.already_initialized);

        let result2 = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(
            result2.already_initialized,
            "second call should be idempotent"
        );
        assert_eq!(result2.epoch0, result1.epoch0);
    }

    #[test]
    fn brownfield_migrates_legacy_initialized_repo_to_repo_git() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        let head = setup_legacy_initialized_repo(root);

        assert!(
            root.join(".git").is_dir(),
            "legacy repo should start with .git dir"
        );
        assert!(!root.join(REPO_GIT_DIR).exists());

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(result.already_initialized);

        assert!(
            root.join(".git").is_file(),
            ".git should be a gitfile after migration"
        );
        assert!(
            root.join(REPO_GIT_DIR).is_dir(),
            "repo.git should exist after migration"
        );
        assert_eq!(git_common_dir(root), root.join(REPO_GIT_DIR));

        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root.join("ws/default"))
            .output()
            .expect("operation should succeed");
        assert!(
            out.status.success(),
            "default worktree should remain usable after migration"
        );
        let ws_head = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert_eq!(ws_head, head.as_str());
    }

    #[test]
    fn brownfield_preserves_git_history() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        let initial_head = setup_existing_repo(root);

        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        // HEAD should still point to the initial commit
        let head_oid = read_ref(root, "HEAD").expect("operation should succeed");
        assert_eq!(
            head_oid,
            initial_head.as_str(),
            "git history must be preserved"
        );
    }

    #[test]
    fn brownfield_result_not_initialized_display() {
        let result = BrownfieldInitResult {
            repo_root: PathBuf::from("/tmp/myrepo"),
            default_workspace: PathBuf::from("/tmp/myrepo/ws/default"),
            epoch0: EpochId::new(&"b".repeat(40)).expect("operation should succeed"),
            epoch_resynced_from: None,
            head_branch: Some("main".to_owned()),
            already_initialized: false,
            dirty_files_at_root: Vec::new(),
            cleaned_root_files: 5,
            consolidated: false,
        };
        let s = format!("{result}");
        assert!(s.contains("Manifold initialized for existing repository"));
        assert!(s.contains("/tmp/myrepo"));
        assert!(s.contains("ws/default"));
        assert!(s.contains("main"));
        assert!(s.contains("5 root item(s)"));
        assert!(s.contains("maw ws create --from main <agent-name>"));
    }

    #[test]
    fn brownfield_init_hint_uses_actual_branch() {
        let result = BrownfieldInitResult {
            repo_root: PathBuf::from("/tmp/myrepo"),
            default_workspace: PathBuf::from("/tmp/myrepo"),
            epoch0: EpochId::new(&"b".repeat(40)).expect("operation should succeed"),
            epoch_resynced_from: None,
            head_branch: Some("master".to_owned()),
            already_initialized: false,
            dirty_files_at_root: Vec::new(),
            cleaned_root_files: 0,
            consolidated: true,
        };
        let s = format!("{result}");
        assert!(
            s.contains("maw ws create --from master <agent-name>"),
            "{s}"
        );
        assert!(!s.contains("--from main"), "{s}");
    }

    #[test]
    fn brownfield_result_already_initialized_display() {
        let result = BrownfieldInitResult {
            repo_root: PathBuf::from("/tmp/myrepo"),
            default_workspace: PathBuf::from("/tmp/myrepo/ws/default"),
            epoch0: EpochId::new(&"c".repeat(40)).expect("operation should succeed"),
            epoch_resynced_from: Some(
                EpochId::new(&"d".repeat(40)).expect("operation should succeed"),
            ),
            head_branch: None,
            already_initialized: true,
            dirty_files_at_root: Vec::new(),
            cleaned_root_files: 0,
            consolidated: false,
        };
        let s = format!("{result}");
        assert!(s.contains("already initialized"));
        assert!(s.contains("Resynced:"));
    }

    #[test]
    fn brownfield_error_display() {
        let err = BrownfieldInitError::NotAGitRepo {
            path: PathBuf::from("/tmp/norepo/.git"),
        };
        let s = format!("{err}");
        assert!(s.contains("/tmp/norepo/.git"));
        assert!(s.contains("no git repository"));

        let err = BrownfieldInitError::EmptyRepo;
        let s = format!("{err}");
        assert!(s.contains("no commits"));

        let err = BrownfieldInitError::GitCommand {
            command: "git worktree add".to_owned(),
            stderr: "fatal: bad ref".to_owned(),
            exit_code: Some(128),
        };
        let s = format!("{err}");
        assert!(s.contains("git worktree add"));
        assert!(s.contains("128"));
        assert!(s.contains("fatal: bad ref"));
    }

    #[test]
    fn brownfield_removes_root_index() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        // Before init: index should exist
        assert!(
            root.join(".git/index").exists(),
            "index should exist before init"
        );

        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        let common_dir = git_common_dir(root);
        assert!(
            !common_dir.join("index").exists(),
            "index should be removed in bare mode"
        );
    }

    #[test]
    fn brownfield_bootstraps_refs_when_ws_default_already_exists() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        // Simulate external bare common-dir topology with default worktree already created.
        fs::rename(root.join(".git"), root.join(REPO_GIT_DIR)).expect("operation should succeed");
        fs::write(root.join(".git"), format!("gitdir: {REPO_GIT_DIR}\n"))
            .expect("operation should succeed");
        Command::new("git")
            .args(["config", "core.bare", "true"])
            .current_dir(root)
            .output()
            .expect("operation should succeed");
        fs::create_dir_all(root.join("ws")).expect("operation should succeed");
        Command::new("git")
            .args(["worktree", "add", "--detach", "ws/default", "HEAD"])
            .current_dir(root)
            .output()
            .expect("operation should succeed");

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(result.already_initialized);

        assert!(read_ref(root, manifold_refs::EPOCH_CURRENT).is_some());
        assert!(read_ref(root, &manifold_refs::workspace_state_ref("default")).is_some());
    }

    #[test]
    fn brownfield_repairs_orphaned_default_workspace_registration() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);
        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        let ws_default = root.join("ws/default");
        fs::write(ws_default.join("LOCAL_NOTE.txt"), "keep this file\n")
            .expect("operation should succeed");

        fs::remove_file(ws_default.join(".git")).expect("operation should succeed");
        Command::new("git")
            .args(["worktree", "prune"])
            .current_dir(root)
            .output()
            .expect("operation should succeed");

        let broken = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        assert!(
            !broken.status.success(),
            "workspace should be broken before repair"
        );

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(result.already_initialized);

        let repaired = Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        assert!(repaired.status.success(), "workspace should be repaired");
        assert_eq!(String::from_utf8_lossy(&repaired.stdout).trim(), "true");
        assert!(ws_default.join("LOCAL_NOTE.txt").exists());
    }

    #[test]
    fn brownfield_prunes_stale_worktree_registrations_on_idempotent_run() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);
        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        let ghost_path = root.join("ws/ghost");
        Command::new("git")
            .args([
                "worktree",
                "add",
                "--detach",
                ghost_path.to_str().expect("operation should succeed"),
                "HEAD",
            ])
            .current_dir(root)
            .output()
            .expect("operation should succeed");
        fs::remove_dir_all(&ghost_path).expect("operation should succeed");

        let before = worktree_paths(root);
        assert!(
            before
                .iter()
                .any(|p| p == &ghost_path.display().to_string()),
            "ghost registration should exist before prune"
        );

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(result.already_initialized);

        let after = worktree_paths(root);
        assert!(
            after.iter().all(|p| p != &ghost_path.display().to_string()),
            "ghost registration should be pruned"
        );
    }

    #[test]
    fn brownfield_workspace_at_correct_commit() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        let initial_head = setup_existing_repo(root);

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        // ws/default/ HEAD should be at epoch₀
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&result.default_workspace)
            .output()
            .expect("operation should succeed");
        let ws_oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert_eq!(ws_oid, initial_head.as_str());
    }

    #[test]
    fn brownfield_idempotent_attaches_default_to_configured_branch_when_detached() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        brownfield_init(root, &BrownfieldInitOptions::default())
            .expect_err("operation should fail");

        setup_existing_repo(root);
        brownfield_init(root, &BrownfieldInitOptions::default()).expect("operation should succeed");

        let ws_default = root.join("ws/default");
        let epoch_before =
            read_ref(root, manifold_refs::EPOCH_CURRENT).expect("operation should succeed");

        // Create a commit and advance main while keeping epoch/current stale.
        fs::write(ws_default.join("branch-tip.txt"), "hello\n").expect("operation should succeed");
        Command::new("git")
            .args(["add", "branch-tip.txt"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-m", "feat: branch tip"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        let branch_tip = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        let branch_tip = String::from_utf8_lossy(&branch_tip.stdout)
            .trim()
            .to_owned();
        Command::new("git")
            .args(["update-ref", "refs/heads/main", &branch_tip])
            .current_dir(root)
            .output()
            .expect("operation should succeed");

        // Rewind ws/default back to stale epoch and keep it detached.
        Command::new("git")
            .args(["switch", "--detach", &epoch_before])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        let detached = Command::new("git")
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        assert!(
            !detached.status.success(),
            "ws/default should be detached pre-fix"
        );

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");
        assert!(result.already_initialized);
        assert_eq!(
            result
                .epoch_resynced_from
                .as_ref()
                .map(maw_core::model::types::EpochId::as_str),
            Some(epoch_before.as_str())
        );
        assert_eq!(result.epoch0.as_str(), branch_tip);

        let epoch_after =
            read_ref(root, manifold_refs::EPOCH_CURRENT).expect("operation should succeed");
        assert_eq!(epoch_after, branch_tip, "epoch/current should be resynced");

        let branch = Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        assert!(
            branch.status.success(),
            "ws/default should be branch-attached"
        );
        assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "main");

        let ws_head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&ws_default)
            .output()
            .expect("operation should succeed");
        let ws_head = String::from_utf8_lossy(&ws_head.stdout).trim().to_owned();
        let main_head = read_ref(root, "refs/heads/main").expect("operation should succeed");
        assert_eq!(
            ws_head, main_head,
            "ws/default should be aligned to main tip"
        );
    }

    #[test]
    fn brownfield_detects_head_branch() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        setup_existing_repo(root);

        let result = brownfield_init(root, &BrownfieldInitOptions::default())
            .expect("operation should succeed");

        // Should detect the branch (git init defaults to "master" or "main")
        assert!(
            result.head_branch.is_some(),
            "should detect branch from symbolic HEAD"
        );
    }
}
