use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::Deserialize;

use crate::changes::store::ChangesStore;
use crate::format::OutputFormat;
use maw_core::backend::AnyBackend;
use maw_core::backend::platform;
use maw_core::config::{BackendKind, ManifoldConfig};
use maw_core::model::layout::{LayoutFlavor, MAW_DIR, V2_WORKSPACES_DIR};
use maw_core::model::types::WorkspaceId;

mod advance;
mod advance_conflicts;
mod annotate;
pub(crate) mod capture;
mod clean;
mod clean_build;
pub(crate) mod conflict_state;
mod conflict_view;
pub(crate) mod create;
mod create_lock;
mod describe;
pub(crate) mod destroy_content_check;
pub(crate) mod destroy_guidance;
pub(crate) mod destroy_preview;
pub(crate) mod destroy_record;
mod diff;
pub(crate) mod epoch_drift;
pub(crate) mod ff_absorb;
mod history;
pub(crate) mod invariant_audit;
pub(crate) mod kept;
mod lfs_materialize;
pub(crate) mod lifecycle;
mod list;
// `pub` (not `pub(crate)`): the bn-3gba stat-cache regression test
// (`crates/maw-cli/tests/materialize_verify_stat_cache_bn_3gba.rs`) calls
// `verify_clean_materialization` directly so it can pin the detector against a
// hand-built index-stat-cache mask without needing a `--features failpoints`
// binary — i.e. so that regression runs in the DEFAULT `just check` lane.
pub mod materialize_verify;
mod maw_toml_keys;
pub(crate) mod merge;
pub(crate) mod metadata;
mod names;
pub(crate) mod off_branch;
pub(crate) mod oplog_runtime;
mod overlap;
#[cfg(test)]
mod path_domain;
mod prune;
pub(crate) mod recover;
pub(crate) mod resolve;
mod resolve_structured;
mod restore;
mod rewind_gate;
mod status;
pub mod sync;
mod templates;
mod touched;
mod undo;
pub(crate) mod working_copy;

// Re-export public API used by other modules
pub use sync::auto_sync_if_stale;

/// The production target update (anchor → snapshot → checkout → replay) that
/// `maw ws merge` and merge crash recovery run on the default workspace.
/// Exposed so the SG1 in-proc soak (`maw-assurance`'s `sg1_dst` test binary)
/// drives the SAME code over its dirty-trunk scenarios (bn-1h9ue). Not a
/// stable API.
#[doc(hidden)]
pub use merge::update_default_workspace;

/// Default workspace name -- the persistent workspace used for merging,
/// pushing, and coordination. Lives at ws/default/ in the bare repo model.
const DEFAULT_WORKSPACE: &str = "default";

/// Configuration from .maw.toml
#[derive(Debug, Default, Deserialize)]
pub struct MawConfig {
    #[serde(default)]
    #[allow(dead_code)]
    merge: MergeConfig,
    #[serde(default)]
    repo: RepoConfig,
    #[serde(default)]
    lock: LockConfig,
    #[serde(default)]
    invariant: InvariantConfig,
    /// The refusal if the file still has `[hooks]` commands (bn-39cwb).
    #[serde(skip)]
    removed_hooks: Option<String>,
}

/// Repo-level epoch lock configuration (bn-13rc, `[lock]` in `.maw.toml`).
#[derive(Debug, Deserialize)]
struct LockConfig {
    /// If true, epoch mutations fail immediately on contention (distinct exit
    /// code) instead of waiting. For orchestrators that prefer to retry.
    #[serde(default)]
    no_wait: bool,
    /// Seconds to wait for a contended epoch lock before giving up.
    #[serde(default = "LockConfig::default_wait_seconds")]
    wait_seconds: u64,
}

impl Default for LockConfig {
    fn default() -> Self {
        Self {
            no_wait: false,
            wait_seconds: Self::default_wait_seconds(),
        }
    }
}

impl LockConfig {
    const fn default_wait_seconds() -> u64 {
        10
    }
}

/// Prime-Invariant runtime auditor configuration (bn-2rnq, `[invariant]` in
/// `.maw.toml`).
#[derive(Debug, Deserialize)]
struct InvariantConfig {
    /// If true (default), every epoch mutation runs the post-mutation sibling
    /// reachability audit and prints its one-line proof. Escape hatch for
    /// perf-sensitive giant repos — the audit is cheap (ref reads + merge-bases)
    /// so this should rarely be needed.
    #[serde(default = "InvariantConfig::default_audit")]
    audit: bool,
}

impl Default for InvariantConfig {
    fn default() -> Self {
        Self {
            audit: Self::default_audit(),
        }
    }
}

impl InvariantConfig {
    const fn default_audit() -> bool {
        true
    }
}

/// Repository configuration
#[derive(Debug, Deserialize)]
struct RepoConfig {
    /// Branch name to use for main bookmark (default: "main")
    #[serde(default = "RepoConfig::default_branch")]
    branch: String,
    /// Default workspace name (default: "default")
    #[serde(default = "RepoConfig::default_default_workspace")]
    default_workspace: String,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            branch: "main".to_string(),
            default_workspace: DEFAULT_WORKSPACE.to_string(),
        }
    }
}

impl RepoConfig {
    fn default_branch() -> String {
        "main".to_string()
    }

    fn default_default_workspace() -> String {
        DEFAULT_WORKSPACE.to_string()
    }
}

/// The message for a `.maw.toml` that still has commands under `[hooks]`
/// (bn-39cwb). maw used to run them; ignoring them silently could drop a check
/// somebody relies on.
fn removed_hooks_message(table: &toml::Table, file: &Path, local: &Path) -> Option<String> {
    let hooks = table.get("hooks")?;
    let found: Vec<&str> = ["pre_merge", "post_merge", "post_sync"]
        .into_iter()
        .filter(|key| match hooks.get(key) {
            None => false,
            Some(toml::Value::Array(commands)) => !commands.is_empty(),
            Some(_) => true,
        })
        .collect();
    (!found.is_empty()).then(|| {
        format!(
            "{}: [hooks] is no longer supported (found {}). maw does not run commands from a \
             file that can be committed: whoever can change it would decide what runs on your \
             next merge.\n  \
             To fix: remove [hooks]. A check that must pass before a merge lands goes into {}:\n    \
             [merge.validation]\n    \
             command = \"<command>\"",
            file.display(),
            found.join(", "),
            local.display()
        )
    })
}

/// Merge-specific configuration
#[derive(Debug, Default, Deserialize)]
pub struct MergeConfig {
    /// Paths to auto-resolve from main during merge conflicts.
    /// Supports glob patterns like ".beads/**".
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) auto_resolve_from_main: Vec<String>,
}

impl MawConfig {
    /// Load config from .maw.toml.
    ///
    /// Checks repo root first, then falls back to ws/default/.maw.toml
    /// (in bare repos, root has no tracked files -- config lives in workspaces).
    ///
    /// # Errors
    ///
    /// Returns an error if the config file cannot be read or parsed.
    pub fn load(repo_root: &Path) -> Result<Self> {
        Self::try_load(repo_root)
            .map_err(|e| anyhow::anyhow!("{e}\n  {}", e.fix_line()))?
            .without_hooks()
    }

    /// Load `.maw.toml`, keeping the failure typed so callers can phrase the
    /// refusal/warning (bn-qi5br).
    fn try_load(repo_root: &Path) -> std::result::Result<Self, InvalidMawToml> {
        let flavor = LayoutFlavor::detect_with_env(repo_root);
        for candidate in flavor.maw_toml_search_paths(repo_root, DEFAULT_WORKSPACE) {
            if candidate.exists() {
                let content = std::fs::read_to_string(&candidate).map_err(|e| InvalidMawToml {
                    path: candidate.clone(),
                    detail: format!("cannot read: {e}"),
                })?;
                let mut config: Self = toml::from_str(&content).map_err(|e| InvalidMawToml {
                    path: candidate.clone(),
                    detail: e.to_string().trim_end().to_owned(),
                })?;
                // bn-1losw: a misspelled key is valid TOML that serde ignores,
                // so maw would silently run on the default. Warn (never fail:
                // a config written for a newer maw must keep working).
                if let Ok(table) = content.parse::<toml::Table>() {
                    config.removed_hooks = removed_hooks_message(
                        &table,
                        &candidate,
                        &flavor.manifold_config_path(repo_root),
                    );
                    // bn-15ebo: in the consolidated layout the `.maw.toml`
                    // fallback is the deprecated manifold location too; its
                    // `[merge]` / `[workspace]` sections are read (with a
                    // deprecation warning) by the manifold loader, so they
                    // are not "ignored".
                    let adopted: &[&str] =
                        if flavor.legacy_manifold_config_path(repo_root).as_deref()
                            == Some(candidate.as_path())
                        {
                            maw_core::config::LEGACY_ADOPTED_SECTIONS
                        } else {
                            &[]
                        };
                    let warnings: Vec<String> = maw_toml_keys::unknown_keys(&table, adopted)
                        .iter()
                        // Reported as removed, not as ignored.
                        .filter(|k| k.path != "hooks" || config.removed_hooks.is_none())
                        .map(|k| format!("{}: {}", candidate.display(), k.describe()))
                        .collect();
                    emit_config_warnings(&warnings);
                }
                return Ok(config);
            }
        }
        Ok(Self::default())
    }

    /// Load `.maw.toml` for a state-mutating command (bn-qi5br).
    ///
    /// An unparseable file is an error, never a silent fallback to defaults: a
    /// typo would otherwise mean branch `main`, workspace `default`, default
    /// epoch-lock wait and audit on. Call this before taking any lock or
    /// mutating any state.
    ///
    /// # Errors
    ///
    /// Returns an actionable refusal naming the file, the parse error (with its
    /// line) and the fix.
    pub fn require(repo_root: &Path, command: &str) -> Result<Self> {
        Self::try_load(repo_root)
            .map_err(|e| e.refusal(command))?
            .without_hooks()
    }

    /// Load `.maw.toml` for a read-only command or a best-effort code path that
    /// cannot refuse (bn-qi5br).
    ///
    /// An unparseable file falls back to defaults so status/list keep working,
    /// but warns loudly (once per process) with the file and the parse error.
    #[must_use]
    pub fn load_or_warn(repo_root: &Path) -> Self {
        let config = Self::try_load(repo_root).unwrap_or_else(|e| {
            emit_config_warnings(&[e.warning()]);
            Self::default()
        });
        emit_config_warnings(config.removed_hooks.as_slice());
        config
    }

    /// The configured branch name (default: "main").
    #[must_use]
    pub fn branch(&self) -> &str {
        &self.repo.branch
    }

    /// The configured default workspace name (default: "default").
    #[must_use]
    pub fn default_workspace(&self) -> &str {
        &self.repo.default_workspace
    }

    /// Whether epoch-lock contention should fail immediately (bn-13rc).
    #[must_use]
    pub const fn lock_no_wait(&self) -> bool {
        self.lock.no_wait
    }

    /// Seconds to wait for a contended epoch lock before giving up (bn-13rc).
    #[must_use]
    pub const fn lock_wait_seconds(&self) -> u64 {
        self.lock.wait_seconds
    }

    /// Whether the Prime-Invariant runtime auditor is enabled (bn-2rnq).
    #[must_use]
    pub const fn invariant_audit(&self) -> bool {
        self.invariant.audit
    }

    /// Refuse a file that still has `[hooks]` commands.
    fn without_hooks(self) -> Result<Self> {
        match self.removed_hooks {
            Some(message) => bail!("{message}"),
            None => Ok(self),
        }
    }
}

/// An unreadable or unparseable `.maw.toml` (bn-qi5br).
#[derive(Debug)]
struct InvalidMawToml {
    path: PathBuf,
    /// The read error, or the TOML parse error (which names line and column).
    detail: String,
}

impl InvalidMawToml {
    fn fix_line(&self) -> String {
        format!(
            "To fix: correct {} (the error above names the line), then retry.",
            self.path.display()
        )
    }

    fn refusal(&self, command: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "{self}\n  `{command}` refuses to run with default settings instead: a typo \
             there could silently operate on branch \"main\" and workspace \"default\" \
             ([repo]), or change [lock] / [invariant] settings.\n  {}",
            self.fix_line()
        )
    }

    fn warning(&self) -> String {
        format!(
            "{self}\n  Using default settings for this read-only command; commands \
             that change state (merge, sync, create, epoch sync, ...) will refuse until \
             it is fixed.\n  {}",
            self.fix_line()
        )
    }
}

impl std::fmt::Display for InvalidMawToml {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid maw config {}: {}",
            self.path.display(),
            self.detail
        )
    }
}

#[derive(Debug, Clone)]
struct MergeTarget {
    workspace: String,
    branch: String,
    change_id: Option<String>,
    updates_epoch: bool,
}

fn resolve_merge_target(root: &Path, into: &str) -> Result<MergeTarget> {
    if let Some((prefix, value)) = into.split_once(':') {
        return match prefix {
            "ws" => resolve_merge_target_workspace(root, value),
            "change" => resolve_merge_target_change(root, value),
            _ => bail!(
                "Unknown merge target prefix '{prefix}:'.\n  Supported prefixes: ws:<workspace>, change:<change-id>."
            ),
        };
    }

    let config = MawConfig::load(root)?;
    let default_workspace = config.default_workspace().to_owned();
    if into == default_workspace {
        return Ok(MergeTarget {
            workspace: default_workspace,
            branch: config.branch().to_owned(),
            change_id: None,
            updates_epoch: true,
        });
    }

    let store = ChangesStore::open(root);
    let change_record = store.read_active_record(into)?;

    validate_workspace_name(into)?;
    let flavor = LayoutFlavor::detect_with_env(root);
    let target_path = flavor.workspace_path(root, into);
    let workspace_exists = target_path.exists();

    match (change_record, workspace_exists) {
        (Some(_), true) => bail!(
            "Ambiguous merge target '{into}':\n  - active change id {into}\n  - workspace {into}\nUse --into change:{into} or --into ws:{into}."
        ),
        (Some(_), false) => resolve_merge_target_change(root, into),
        (None, true) => resolve_merge_target_workspace(root, into),
        (None, false) => bail!(
            "Unknown merge target '{into}'.\n  Supported targets:\n    --into {default_workspace}\n    --into <branch-attached-workspace>\n    --into <active-change-id>\n  Use ws:<workspace> or change:<change-id> to disambiguate."
        ),
    }
}

fn resolve_merge_target_change(root: &Path, change_id: &str) -> Result<MergeTarget> {
    if change_id.trim().is_empty() {
        bail!("Empty change merge target. Use --into change:<change-id>.");
    }
    let store = ChangesStore::open(root);
    let change_record = store.read_active_record(change_id)?.ok_or_else(|| {
        anyhow::anyhow!(
            "Change '{change_id}' is not active.\n  Check active changes: maw changes list"
        )
    })?;
    let workspace = if change_record.workspaces.primary.trim().is_empty() {
        change_id.to_owned()
    } else {
        change_record.workspaces.primary
    };
    let branch = change_record.git.change_branch;
    if branch.trim().is_empty() {
        bail!(
            "Change '{change_id}' has no configured branch.\n  To fix: repair change metadata before merging."
        );
    }
    Ok(MergeTarget {
        workspace,
        branch,
        change_id: Some(change_id.to_owned()),
        updates_epoch: false,
    })
}

fn resolve_merge_target_workspace(root: &Path, workspace: &str) -> Result<MergeTarget> {
    if workspace.trim().is_empty() {
        bail!("Empty workspace merge target. Use --into ws:<workspace>.");
    }

    let config = MawConfig::load(root)?;
    if workspace == config.default_workspace() {
        return Ok(MergeTarget {
            workspace: config.default_workspace().to_owned(),
            branch: config.branch().to_owned(),
            change_id: None,
            updates_epoch: true,
        });
    }

    validate_workspace_name(workspace)?;
    let flavor = LayoutFlavor::detect_with_env(root);
    let target_path = flavor.workspace_path(root, workspace);
    if !target_path.exists() {
        bail!("Workspace '{workspace}' does not exist.\n  Check available workspaces: maw ws list");
    }

    let meta = metadata::read(root, workspace)?;
    if let Some(branch) = meta.branch.filter(|branch| !branch.trim().is_empty()) {
        return Ok(MergeTarget {
            workspace: workspace.to_owned(),
            branch,
            change_id: meta.change_id,
            updates_epoch: false,
        });
    }

    if let Some(change_id) = meta.change_id {
        let store = ChangesStore::open(root);
        let change_record = store.read_active_record(&change_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "Workspace '{workspace}' is bound to change '{change_id}' but that change is not active."
            )
        })?;
        if change_record.git.change_branch.trim().is_empty() {
            bail!("Change '{change_id}' has no configured branch.");
        }
        return Ok(MergeTarget {
            workspace: workspace.to_owned(),
            branch: change_record.git.change_branch,
            change_id: Some(change_id),
            updates_epoch: false,
        });
    }

    bail!(
        "Workspace '{workspace}' is not attached to a branch and cannot be used as --into target.\n  To fix: maw ws attach-branch {workspace} <branch>"
    )
}

/// Workspace subcommands
#[derive(Subcommand)]
pub enum WorkspaceCommands {
    /// Create a new workspace for an agent
    ///
    /// Creates an isolated workspace in .maw/workspaces/<name>/ using git
    /// worktrees. Each workspace has its own working copy (a separate view
    /// of the codebase). All file reads, writes, and edits must use the
    /// absolute workspace path shown after creation.
    ///
    /// After creation:
    ///   1. Edit files under .maw/workspaces/<name>/ (use absolute paths)
    ///   2. Run commands: maw exec <name> -- <command>
    ///   3. Changes are captured automatically during merge
    ///
    /// WORKSPACE MODES:
    ///   Ephemeral (default): created from current epoch; must be merged or
    ///   destroyed before the next epoch advance. Common for short-lived tasks.
    ///
    ///   Persistent (--persistent): can survive across epoch advances. Use
    ///   `maw ws advance <name>` to rebase onto the latest epoch when stale.
    ///   Suitable for long-running agent tasks that span multiple epochs.
    #[command(verbatim_doc_comment)]
    Create {
        /// Name for the workspace (typically the agent's name)
        #[arg(required_unless_present = "random")]
        name: Option<String>,

        /// Generate a random workspace name
        #[arg(long)]
        random: bool,

        /// Explicit source for workspace creation.
        ///
        /// Accepts workspace name, branch name, revision, or remote-tracking
        /// source (example: origin/main). When using remote-tracking sources,
        /// maw fetches first.
        #[arg(
            short = 'r',
            long = "from",
            alias = "revision",
            conflicts_with = "change"
        )]
        from: Option<String>,

        /// Bind workspace to an existing change id.
        ///
        /// The workspace base is resolved from the change branch and binding
        /// metadata is stored for safer merges.
        #[arg(long, conflicts_with = "from")]
        change: Option<String>,

        /// Create a persistent workspace that can survive across epoch advances.
        ///
        /// Persistent workspaces are not destroyed by epoch advancement and
        /// support `maw ws advance <name>` to rebase onto newer epochs.
        /// Staleness is shown in `maw ws list` and `maw ws status`.
        #[arg(long)]
        persistent: bool,

        /// Apply a workspace archetype template (feature, bugfix, refactor, eval, release).
        ///
        /// Templates emit machine-readable defaults in workspace metadata and
        /// `.manifold/workspace-template.json` inside the workspace.
        #[arg(long, value_enum)]
        template: Option<templates::WorkspaceTemplate>,

        /// Short description of the workspace's purpose (highly recommended).
        ///
        /// Stored in workspace metadata and shown in `maw ws list`.
        /// Helps humans and agents identify what a workspace is for at a glance.
        ///
        /// Examples:
        ///   maw ws create alice --from main -d "implementing user auth module"
        ///   maw ws create fix-123 --from main --description "fixing login timeout bug"
        #[arg(short = 'd', long = "description", value_name = "TEXT")]
        description: Option<String>,
    },

    /// Describe (label) the current workspace state
    ///
    /// Records a human-readable description in the workspace's operation log.
    /// The description is visible in `maw ws history` output and serves as a
    /// checkpoint marker without requiring a merge.
    ///
    /// Useful for agents to annotate work in progress, mark review readiness,
    /// or document workspace milestones.
    ///
    /// Examples:
    ///   maw ws describe alice "wip: implementing auth module"
    ///   maw ws describe bob "ready for review: auth-module-v1"
    #[command(verbatim_doc_comment)]
    Describe {
        /// Name of the workspace to describe
        name: String,

        /// Description message (e.g., "wip: feature", "ready for review")
        message: String,
    },

    /// Annotate a workspace with structured metadata
    ///
    /// Records a key-value annotation in the workspace's operation log.
    /// The value must be a JSON object. Annotations are visible in
    /// `maw ws history --format json` output.
    ///
    /// Useful for CI, review tooling, and agents to attach structured
    /// metadata (e.g., test results, review status, build artifacts).
    ///
    /// Examples:
    ///   maw ws annotate alice test-results '{"passed": 42, "failed": 0}'
    ///   maw ws annotate bob review-status '{"approved": true, "reviewer": "security"}'
    #[command(verbatim_doc_comment)]
    Annotate {
        /// Name of the workspace to annotate
        name: String,

        /// Annotation key (e.g., "test-results", "review-status")
        key: String,

        /// Annotation value as a JSON object
        json_value: String,
    },

    /// Remove a workspace
    ///
    /// Removes the workspace: removes the git worktree and deletes the
    /// directory. Merge any important changes first (maw ws merge).
    ///
    /// Non-interactive by default (agents can't respond to prompts).
    /// Use --confirm for interactive confirmation.
    ///
    /// If the workspace has unmerged changes, destroy is refused by default.
    /// Use --force to discard those changes.
    ///
    /// Use --dry-run to preview the outcome (lifecycle state,
    /// would-capture-snapshot, recommended safer command) without
    /// touching the workspace. This is the destroy-prevention surface
    /// (SG4 bn-29fi): consult before deciding which verb to run.
    ///
    /// To undo: maw ws restore <name>
    Destroy {
        /// Name of the workspace to destroy
        name: String,

        /// Prompt for confirmation before destroying
        #[arg(short, long)]
        confirm: bool,

        /// Force destroy even if workspace has unmerged local changes
        #[arg(long)]
        force: bool,

        /// Preview the destroy outcome without performing it. Prints
        /// a structured plan (lifecycle state, `would_capture_snapshot`,
        /// `would_need_recovery`, `recommended_command`). Combine with
        /// `--format json` for parseable output. (SG4 bn-29fi.)
        #[arg(long)]
        dry_run: bool,

        /// Output format (text|json|pretty). Consumed by `--dry-run` (preview
        /// payload), the refusal renderer when destroy refuses (bn-c6l3 /
        /// bn-voy5 — structured `DestroyRefusal` JSON), and — bn-20fp — a
        /// successful destroy, which emits `{status, workspace, cwd_destroyed,
        /// recovery: {pinned_refs[]}, message}` when `json` is selected.
        #[arg(long)]
        format: Option<OutputFormat>,
    },

    /// Restore a previously destroyed workspace
    ///
    /// Recreates a workspace that was removed with 'maw ws destroy'.
    /// Creates a fresh workspace at the current epoch. Previous working
    /// copy changes are not automatically restored.
    ///
    /// Examples:
    ///   maw ws restore alice    # recreate alice's workspace
    #[command(verbatim_doc_comment)]
    Restore {
        /// Name of the workspace to restore
        name: String,
    },
    /// List, inspect, and recover pinned snapshots
    ///
    /// maw pins recovery commits under `refs/manifold/recovery/<workspace>/<timestamp>`.
    /// Destroyed workspaces also write destroy records under
    /// `.maw/manifold/artifacts/ws/<workspace>/destroy/`.
    ///
    /// This command supports:
    /// - listing recoverable workspaces (destroy records + pinned recovery refs)
    /// - inspecting destroy history / pinned refs for a workspace
    /// - searching across pinned recovery snapshots by content (agents)
    /// - showing a file from a specific recovery ref
    /// - restoring one file into the default workspace, or a whole snapshot
    ///   into a new workspace
    ///
    /// <name> reads the workspace's latest snapshot whether it came from a
    /// destroy record or from a pinned recovery ref (e.g. the snapshot a
    /// dirty-trunk merge pins for `default`).
    ///
    /// Examples:
    ///   maw ws recover                             # list destroyed workspaces
    ///   maw ws recover alice                       # show destroy history for alice
    ///   maw ws recover --search "TODO("            # search all recovery snapshots
    ///   maw ws recover alice --search "needle"      # search snapshots for one workspace
    ///   maw ws recover alice --show src/main.rs    # show a file from latest destroy snapshot
    ///   maw ws recover --ref <recovery-ref> --show src/main.rs
    ///   maw ws recover alice --restore-file src/main.rs   # restore one file into the default workspace
    ///   maw ws recover alice --to alice-restored   # restore latest destroy snapshot
    ///   maw ws recover alice --into alice-restored # same; --into aliases --to
    ///   maw ws recover --ref <recovery-ref> --to scratch
    #[command(verbatim_doc_comment)]
    Recover {
        /// Workspace name to inspect (destroy records), or to filter recovery refs.
        ///
        /// - With no other flags: shows destroy history for that workspace.
        /// - With --search: filters pinned recovery refs to that workspace.
        ///
        /// Omit to list all destroyed workspaces (no flags), or to search across all
        /// pinned recovery refs (--search).
        name: Option<String>,

        /// Operate on a specific pinned recovery ref.
        ///
        /// Must be under `refs/manifold/recovery/`.
        /// Enables inspection/restoration of rewrite captures (not only destroyed workspaces).
        #[arg(long = "ref", value_name = "REF")]
        recovery_ref: Option<String>,

        /// Search for a pattern inside recovery snapshots.
        ///
        /// By default, searches all pinned refs under `refs/manifold/recovery/`.
        /// If <name> is provided, filters to that workspace.
        /// If --ref is provided, searches only that snapshot.
        #[arg(long)]
        search: Option<String>,

        /// Number of context lines to include around each match (for --search).
        #[arg(long, default_value_t = 2)]
        context: usize,

        /// Maximum number of matches to return (for --search).
        #[arg(long, default_value_t = 200)]
        max_hits: usize,

        /// Treat --search as a regex (default: fixed string).
        ///
        /// Uses Rust `regex` crate syntax, NOT POSIX basic-regex (BRE) like
        /// `git grep`. In particular `+ ? | ( ) { }` are operators *unescaped*
        /// (the reverse of BRE): write `a+`, not `a\+`. A pattern carrying
        /// BRE-style escapes is flagged with a warning before searching.
        #[arg(long)]
        regex: bool,

        /// Case-insensitive search.
        #[arg(long)]
        ignore_case: bool,

        /// Treat binary files as text when searching (default: skip binary).
        #[arg(long)]
        text: bool,

        /// Show a specific file from the snapshot.
        ///
        /// Requires either <name> (latest destroy snapshot) or --ref.
        /// The path must be relative (no directory traversal allowed).
        #[arg(long)]
        show: Option<String>,

        /// Restore the snapshot into a new workspace with this name.
        ///
        /// Requires either <name> (latest destroy snapshot) or --ref.
        ///
        /// `--into` is a visible alias (matches `maw ws merge --into`'s verb so
        /// the recover muscle-memory doesn't misfire); `--restore-as` is a
        /// hidden alias for the same.
        #[arg(long, visible_alias = "into", alias = "restore-as")]
        to: Option<String>,

        /// Copy a single file from the snapshot into the default workspace's worktree.
        ///
        /// Requires either <name> (latest destroy snapshot) or --ref.
        /// Refuses to overwrite a destination with uncommitted edits unless `--force`.
        /// File mode (executable, symlink) is preserved.
        #[arg(long, value_name = "PATH")]
        restore_file: Option<String>,

        /// Allow `--restore-file` to overwrite a destination that has uncommitted edits.
        #[arg(long)]
        force: bool,

        /// Clean up dangling snapshot refs that are no longer needed.
        ///
        /// A snapshot ref is "dangling" when the workspace was successfully
        /// destroyed or when newer recovery points supersede older ones.
        /// By default only removes superseded refs (conservative): those that a
        /// newer one or a branch contains. Old snapshots of uncommitted files
        /// are removed by age: maw gc --recovery-snapshots
        /// Use --gc --all to also remove the last ref for destroyed workspaces.
        ///
        /// Combine with --dry-run to preview without deleting.
        #[arg(long)]
        gc: bool,

        /// Remove all dangling refs including the last ref for destroyed workspaces.
        ///
        /// Only used with --gc. Without this flag, --gc only removes superseded refs.
        #[arg(long, requires = "gc")]
        all: bool,

        /// Preview what would be cleaned up without deleting anything.
        ///
        /// Only used with --gc.
        #[arg(long, requires = "gc")]
        dry_run: bool,

        /// Output format: text, json, or pretty
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// List all workspaces
    ///
    /// Shows all workspaces with their current status including:
    /// - Epoch (base commit) and staleness state
    /// - Whether the workspace is stale (behind current epoch)
    /// - Path to the workspace directory
    ///
    /// Lifecycle state vocabulary (text: `[lifecycle:<slug>]` tag; JSON:
    /// `lifecycle_state` field, paired with a `fix_command`):
    ///   missing                  worktree dir gone from disk; check `maw ws recover <name>`
    ///   conflicted                conflicts with main; `maw ws sync <name>`, or `maw ws resolve <name> --list` once it has markers
    ///   stale                     base epoch behind current, merges cleanly; `maw ws sync <name>` (or `advance` if persistent)
    ///   committed-unintegrated    commits ahead of epoch, not yet merged; `maw ws merge <name> --into default --check`
    ///   dirty-uncommitted         uncommitted edits in the working tree; commit or stash first
    ///   abandoned-with-snapshot   destroyed with committed work pinned; `maw ws recover <name> --to <name>-restored`
    ///   clean                     up to date, nothing to integrate; safe to destroy or leave idle
    ///   integrated                previously merged work, now present at the current epoch
    ///
    /// Use --format json for machine-readable output, including the
    /// `lifecycle_state` / `fix_command` fields above. Use --names for a
    /// bare list of workspace names, one per line, for piping into other
    /// commands (e.g. `maw ws list --names | xargs -n1 maw ws sync`).
    #[command(verbatim_doc_comment)]
    List {
        /// Show detailed information
        #[arg(short, long)]
        verbose: bool,

        /// Check merge readiness for each workspace with pending commits.
        ///
        /// Runs the merge engine's conflict detection for every workspace
        /// that has unmerged work. Results appear as annotations in the
        /// output (text: "(clean)" / "(N conflicts)"; JSON: `merge_check` field).
        ///
        /// This is slower than a plain list since it simulates each merge.
        #[arg(long)]
        check: bool,

        /// Output format: text, json, or pretty
        ///
        /// If not specified, auto-detects: pretty for TTY, text for pipes.
        /// Can also be set via FORMAT env var.
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,

        /// Print only workspace names, one per line, no decoration
        ///
        /// Bare names suitable for piping into other commands, e.g.
        /// `maw ws list --names | xargs -n1 maw ws sync`. Includes `default`
        /// (it always exists and appears in every other list view); commands
        /// that can't act on `default` already refuse it themselves.
        /// Cannot be combined with --format/--json.
        #[arg(long, conflicts_with_all = ["format", "json"])]
        names: bool,
    },

    /// Alias for 'list'
    #[command(hide = true)]
    Ls {
        #[arg(short, long)]
        verbose: bool,
        #[arg(long)]
        check: bool,
        #[arg(long)]
        format: Option<OutputFormat>,
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
        #[arg(long, conflicts_with_all = ["format", "json"])]
        names: bool,
    },

    /// Show status of current workspace and all agent work
    ///
    /// Displays a comprehensive view of:
    /// - Current workspace state (changes, stale status)
    /// - All agent workspaces and their commits
    /// - Any conflicts that need resolution
    /// - Unmerged work across all workspaces
    Status {
        /// Output format: text, json, or pretty
        ///
        /// If not specified, auto-detects: pretty for TTY, text for pipes.
        /// Can also be set via FORMAT env var.
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// List paths touched by a workspace's local changes
    ///
    /// Uses `PatchSet` diffing against the workspace's base epoch and returns
    /// a conservative set of touched paths for conflict prediction.
    /// For renames, both source and destination paths are included.
    ///
    /// Examples:
    ///   maw ws touched alice
    ///   maw ws touched alice --format json
    #[command(verbatim_doc_comment)]
    Touched {
        /// Workspace name
        workspace: String,

        /// Output format: text, json, or pretty
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Show differences for a workspace against epoch/default/branch/revision
    ///
    /// Shows a content diff (patch) by default, like git diff.
    /// Without --against, compares the workspace worktree (committed-but-
    /// unmerged AND uncommitted work) against the current epoch.
    /// Use `--against` to compare against:
    /// - `epoch` (refs/manifold/epoch/current — the default)
    /// - `default` (the default workspace's recorded state)
    /// - `branch:<name>` (e.g., branch:main)
    /// - `oid:<sha>` (or bare sha)
    ///
    /// Examples:
    ///   maw ws diff alice
    ///   maw ws diff alice src/main.rs
    ///   maw ws diff alice --stat
    ///   maw ws diff alice --name-only
    ///   maw ws diff alice --name-status
    ///   maw ws diff alice --against epoch --format json
    #[command(verbatim_doc_comment)]
    Diff {
        /// Workspace to inspect
        workspace: String,

        /// Path filters (positional, e.g. maw ws diff alice src/main.rs)
        #[arg(trailing_var_arg = true)]
        path_args: Vec<String>,

        /// Compare target: epoch (default), default, branch:<name>, oid:<sha>, or bare <sha>
        #[arg(long)]
        against: Option<String>,

        /// Show diffstat summary (file list with +/- line counts)
        #[arg(long)]
        stat: bool,

        /// Show changed paths only (one path per line)
        #[arg(long)]
        name_only: bool,

        /// Show status letter and path for each changed file
        #[arg(long)]
        name_status: bool,

        /// Output as JSON (machine-readable metadata + file-level stats)
        #[arg(long)]
        json: bool,

        /// Comma-separated glob filters (e.g., --paths src/**,README*)
        #[arg(long, value_delimiter = ',')]
        paths: Vec<String>,
    },

    /// Predict overlap risk between two workspaces
    ///
    /// Computes touched-path sets for each workspace and reports the
    /// path intersection as a conservative conflict-risk signal.
    ///
    /// Examples:
    ///   maw ws overlap alice bob
    ///   maw ws overlap alice bob --format json
    #[command(verbatim_doc_comment)]
    Overlap {
        /// First workspace name
        ws1: String,

        /// Second workspace name
        ws2: String,

        /// Output format: text, json, or pretty
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Sync workspace with repository (handle stale working copy)
    ///
    /// Run this at the start of every session. If the working copy is stale
    /// (behind the current epoch), this updates your workspace to match.
    /// Safe to run even if not stale. Merges of other workspaces never change
    /// yours; this is how it takes their changes when you want them.
    ///
    /// Use --all to sync all workspaces at once, useful after epoch
    /// advancement or when multiple workspaces may be stale.
    ///
    /// When the workspace has committed work ahead of the epoch, sync
    /// replays those commits onto the new epoch by default (formerly
    /// gated behind --rebase). Conflicts are recorded as data (not
    /// workflow blockers): conflict markers are written to the working
    /// tree and the workspace is marked as 'conflicted'. The agent can
    /// then edit conflicted files, remove markers, and commit to resolve.
    /// Until then, sync leaves the workspace as it is.
    ///
    /// Pass --no-rebase to refuse the sync if the workspace has commits
    /// ahead — the workspace is left untouched (no destructive reset).
    ///
    /// Pass --undo to take the workspace back to before its last sync, if
    /// that replayed commits. Commits made since stay on a recovery ref.
    Sync {
        /// Name of the workspace to sync (defaults to current workspace)
        name: Option<String>,

        /// Sync all workspaces instead of just the current one
        #[arg(long, conflicts_with = "name")]
        all: bool,

        /// Refuse to sync if the workspace has committed work ahead of the
        /// epoch (does not perform a destructive reset; merge or
        /// hand-resolve the workspace instead).
        #[arg(long)]
        no_rebase: bool,

        /// Deprecated: rebasing is now the default. Accepted as a no-op for
        /// backward compatibility; will be removed in a future version.
        #[arg(long, conflicts_with = "no_rebase", hide = true)]
        rebase: bool,

        /// Take the workspace back to before its last sync. Refuses if it has
        /// uncommitted changes. After that, `maw exec` does not sync it by
        /// itself until you run `maw ws sync` again.
        #[arg(long, conflicts_with_all = ["all", "no_rebase", "rebase"])]
        undo: bool,

        /// Output format: text, json, or pretty. JSON includes conflict
        /// counts and paths so agents can mechanically detect
        /// committed-conflict state without scraping text output.
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Show operation history for a workspace
    ///
    /// Displays a timeline of workspace operations (create/merge/snapshot/
    /// describe/annotate/undo). This is the primary audit trail for agent work.
    /// If operation log data is unavailable, maw falls back to git commit
    /// history for that workspace.
    ///
    /// Examples:
    ///   maw ws history alice           # show workspace operations
    ///   maw ws history alice --limit 5 # show only last 5 entries
    #[command(verbatim_doc_comment)]
    History {
        /// Name of the workspace
        name: String,

        /// Number of history entries to show (default: 20)
        #[arg(short = 'n', long, default_value = "20")]
        limit: usize,

        /// Output format: text, json, pretty (auto-detected from TTY)
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Undo local workspace changes via a compensation operation
    ///
    /// Reverts the workspace's unmerged changes back to its base epoch.
    /// Records a `Compensate` operation in the workspace op log so undo
    /// actions are durable and visible in history.
    ///
    /// Examples:
    ///   maw ws undo alice
    #[command(verbatim_doc_comment)]
    Undo {
        /// Name of the workspace to undo
        name: String,
    },

    /// Clean up orphaned, stale, or empty workspaces
    ///
    /// Detects problematic workspaces:
    /// - Orphaned: directory exists in the workspace directory but not tracked as worktree
    /// - Missing: git tracks the worktree but the directory is gone
    /// - Empty (with --empty): workspace has no changes
    ///
    /// By default, shows what would be pruned (preview mode).
    /// Use --force to actually delete.
    ///
    /// Examples:
    ///   maw ws prune              # preview what would be pruned
    ///   maw ws prune --force      # actually delete orphaned/missing
    ///   maw ws prune --empty      # preview including empty workspaces
    ///   maw ws prune --empty --force  # delete all problematic workspaces
    #[command(verbatim_doc_comment)]
    Prune {
        /// Actually delete workspaces (default: preview only)
        #[arg(long)]
        force: bool,

        /// Also prune workspaces with no changes (empty working copies)
        #[arg(long)]
        empty: bool,
    },

    /// Remove untracked files from a workspace (with a recovery snapshot)
    ///
    /// Removes UNTRACKED files (and directories left empty afterward) from a
    /// workspace. Tracked files — modified or not — are NEVER touched. This is
    /// a guard-friendly hygiene verb for environments whose safety hooks block
    /// `rm -rf` / `git clean -f`: a destroy-grade recovery snapshot of the
    /// files being removed is pinned FIRST (under
    /// `refs/manifold/recovery/<ws>/clean-<ts>`), so nothing is unrecoverable.
    /// If the snapshot fails, nothing is deleted.
    ///
    /// This is exactly the cure for a sync refusal over untracked scratch: the
    /// same status source drives both, so `maw ws clean <ws>` then
    /// `maw ws sync <ws>` succeeds.
    ///
    /// The default workspace (the repo root) is cleanable too, but requires
    /// `--force` since its scratch sits next to real work.
    ///
    /// To restore: maw ws recover <ws>            (lists the clean snapshot)
    ///             maw ws recover --ref <ref> --to <ws>-restored
    ///
    /// Examples:
    ///   maw ws clean alice                    # remove alice's untracked files
    ///   maw ws clean alice --dry-run          # list what would go; delete nothing
    ///   maw ws clean alice --paths .test-tmp/ # limit to specific paths/dirs
    ///   maw ws clean alice --ignored          # also remove gitignore'd files
    ///   maw ws clean default --force          # clean the repo root
    ///   maw ws clean alice --format json      # machine-readable result
    ///
    /// (To remove `target/` build directories instead, use `maw ws clean-build`.)
    #[command(verbatim_doc_comment)]
    Clean {
        /// Workspace name (defaults to `default` when omitted; `default`
        /// requires `--force`)
        name: Option<String>,

        /// Limit removal to these paths/directories (repeatable / comma-separated)
        #[arg(long, value_delimiter = ',')]
        paths: Vec<String>,

        /// List what would be removed and exit — deletes nothing, takes no snapshot
        #[arg(long)]
        dry_run: bool,

        /// Also remove gitignore'd files (like `git clean -x`; default: keep them)
        #[arg(long)]
        ignored: bool,

        /// Required to clean the default workspace (the repo root)
        #[arg(long)]
        force: bool,

        /// Output format: text, json, or pretty
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Remove `target/` build directories for workspace(s)
    ///
    /// Removes `target/` directories from workspace build contexts to
    /// reclaim disk space. By default, cleans only the default workspace.
    /// Use `--all` to clean every active workspace including agent and
    /// default workspaces.
    ///
    /// This is equivalent to running `cargo clean` in each workspace,
    /// but removes the build output directory directly for speed and
    /// reliability. (Formerly `maw ws clean`.)
    ///
    /// Examples:
    ///   maw ws clean-build          # clean target/ in the default workspace only
    ///   maw ws clean-build agent-a  # clean target/ in agent-a only
    ///   maw ws clean-build --all    # clean target/ in all workspaces
    #[command(verbatim_doc_comment, name = "clean-build", alias = "clean-target")]
    CleanBuild {
        /// Workspace name (defaults to `default` when omitted)
        #[arg(conflicts_with = "all")]
        name: Option<String>,

        /// Clean target directories for all workspaces
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },

    /// Repair a workspace's op log head (bn-3h90)
    ///
    /// Resets `refs/manifold/head/<name>` so future operations append to a
    /// fresh chain. Use this if you see persistent warnings like:
    ///
    ///   WARNING: op log chain for workspace '<name>' has a dangling blob reference
    ///
    /// These warnings appear in repos that were affected by the pre-v0.58.3
    /// destroy bug: `ws destroy` did not clean up `refs/manifold/head/<name>`,
    /// so a later `ws create` with the same name inherited a stale oplog chain
    /// containing references to blobs that had been garbage-collected.
    ///
    /// This command is DESTRUCTIVE to the workspace's op log history:
    /// - The old head ref is archived under `refs/manifold/archive/head/<name>/<timestamp>`
    ///   so you can inspect it later if needed.
    /// - The workspace metadata, worktree contents, and git commit history
    ///   are NOT touched — only the oplog chain is reset.
    /// - Recovery snapshots under `refs/manifold/recovery/` are not affected.
    ///
    /// Examples:
    ///   maw ws repair-oplog default        # repair default's op log
    ///   maw ws repair-oplog alice          # repair alice's op log
    ///   maw ws repair-oplog default --dry-run  # preview without changes
    #[command(verbatim_doc_comment, name = "repair-oplog")]
    RepairOplog {
        /// Workspace name whose op log should be reset.
        name: String,

        /// Preview the change without writing anything.
        #[arg(long)]
        dry_run: bool,
    },

    /// Reconnect an orphaned workspace directory as a git worktree
    ///
    /// Use this to recover a workspace where the worktree tracking was lost
    /// but the directory still exists. Re-creates the worktree entry.
    ///
    /// Examples:
    ///   maw ws attach orphaned               # reconnect orphaned directory
    ///   maw ws attach orphaned -r main       # attach at specific revision
    #[command(verbatim_doc_comment)]
    Attach {
        /// Name of the workspace directory to attach
        name: String,

        /// Revision to attach the workspace to (default: main or @)
        #[arg(short, long)]
        revision: Option<String>,
    },

    /// Attach a persistent workspace to a local branch for merge targeting
    ///
    /// Use this when a long-lived workspace represents branch/PR work and
    /// should receive merges via `maw ws merge <source> --into <workspace>`.
    ///
    /// Examples:
    ///   maw ws attach-branch crib2 crib-graph
    ///   maw ws merge worker --into crib2 --destroy
    #[command(verbatim_doc_comment, name = "attach-branch")]
    AttachBranch {
        /// Workspace to attach as a branch merge target
        name: String,

        /// Existing local branch the workspace should target
        branch: String,
    },

    /// Rebase a persistent workspace onto the latest epoch
    ///
    /// When the mainline epoch advances (a merge is committed), persistent
    /// workspaces become stale. Use this command to rebase the workspace's
    /// uncommitted changes onto the new epoch.
    ///
    /// Only works for workspaces created with `--persistent`. Ephemeral
    /// workspaces should be merged or destroyed instead.
    ///
    /// The advance operation:
    ///   1. Snapshots any uncommitted changes in the workspace
    ///   2. Updates the workspace HEAD to the new epoch
    ///   3. Merges the snapshot onto it (3-way, per file)
    ///   4. Reports any conflicts as structured data and exits non-zero
    ///
    /// A workspace with both commits and uncommitted changes is refused and
    /// left alone: commit first, then advance.
    ///
    /// Examples:
    ///   maw ws advance my-agent              # advance to latest epoch
    ///   maw ws advance my-agent --format json  # machine-parseable output
    ///
    /// On conflict, both sides are left in conflict markers where possible, and
    /// your files as they were are pinned (see the printed maw ws recover
    /// command). maw ws merge refuses the workspace until every conflict is
    /// resolved: maw ws resolve <name> --list shows them and what to run.
    #[command(verbatim_doc_comment)]
    Advance {
        /// Name of the persistent workspace to advance
        name: String,

        /// Output format: text, json, or pretty
        ///
        /// With --format json, emits structured JSON including conflict details
        /// (file paths, conflict types) for automated conflict handling.
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Merge work from workspaces into default, a branch workspace, or an active change
    ///
    /// Creates a merge commit combining work from the specified workspaces.
    /// Works with one or more workspaces. After merge, check output for
    /// undescribed commits (commits with no message) that may block push.
    ///
    /// A workspace that is behind main (stale) is brought up to date first: the
    /// merge replays its commits onto main. It refuses, with nothing changed, if
    /// they conflict with main (then: maw ws sync <name>) or if the workspace
    /// has uncommitted changes (commit them first).
    ///
    /// No other workspace is written to. The output says how each stands
    /// against the new main, and which conflict with it. They take main's
    /// changes with their own next maw ws sync, maw exec <name> -- git ..., or
    /// merge.
    ///
    /// Use --check for a dry-run conflict detection that changes nothing:
    ///   exit 0 = safe to merge, non-zero = blocked (conflicts).
    ///   Combine with --format json for structured output.
    ///
    /// Use --format json to receive structured output for success and
    /// conflict cases. On conflict, the JSON includes per-file conflict
    /// details with workspace attribution, base content, and resolution
    /// strategies.
    ///
    /// If the target workspace has uncommitted edits overlapping with
    /// merged files, the merge succeeds but leaves conflict markers in
    /// the target. Use `maw ws resolve` to resolve them:
    ///   maw ws resolve <target-workspace> --list
    ///   maw ws resolve <target-workspace> --keep alice
    ///
    /// --message is REQUIRED when stdin is not a terminal (agents, scripts,
    /// CI): without it the merge refuses. Interactive runs without --message
    /// open $EDITOR. --check, --plan and --dry-run do not need a message.
    ///
    /// If your project uses an orchestrator (e.g. edict), merge through it;
    /// it runs maw ws merge for you after its checks.
    ///
    /// Examples:
    ///   maw ws merge alice --into default --check               # pre-flight check
    ///   maw ws merge alice --into default --check --format json # structured check
    ///   maw ws merge alice --into default --destroy --message "feat: alice's work"
    ///   maw ws merge alice --into default --message "feat: adopt alice"   # keep the workspace
    ///   maw ws merge alice bob --into default --destroy --message "feat: alice + bob"
    ///   maw ws merge alice bob --into default --dry-run         # preview merge
    ///   maw ws merge alice bob --into default --plan            # deterministic plan
    ///   maw ws merge alice bob --into default --plan --json     # plan as JSON
    ///   maw ws merge alice --into default --format json --message "feat: ..."
    ///
    ///   # Other targets: a branch-attached workspace (crib2), an explicit
    ///   # workspace target, an explicit active change target
    ///   maw ws merge alice --into crib2 --destroy --message "feat: ..."
    ///   maw ws merge alice --into ws:crib2 --destroy --message "feat: ..."
    ///   maw ws merge alice --into change:ch-1xr --destroy --message "feat: ..."
    ///
    ///   # Resolve pre-merge conflicts inline (IDs come from --check / maw ws conflicts)
    ///   maw ws merge alice bob --into default --message "fix: ..." --resolve cf-k7mx=alice
    ///   maw ws merge alice bob --into default --message "fix: ..." --resolve-all=alice
    ///
    /// --format json (success) — STABLE CONTRACT. One object per merge with, at least:
    ///   status            "success"
    ///   merged_sha        new epoch commit OID (== epoch == epoch_after)
    ///   branch            branch updated
    ///   epoch_before      epoch OID before the merge (the merge base)
    ///   epoch_after       epoch OID after the merge
    ///   sources[]         source workspaces merged (== workspaces)
    ///   destroyed[]       workspaces destroyed by --destroy
    ///   siblings[]        how the other workspaces stand against the new main;
    ///                     none was changed: {name, action
    ///                     (behind|conflicted|up_to_date|skipped_in_progress|
    ///                     skipped_quarantine|failed),
    ///                     replayed_commits, conflicted, conflict_files[],
    ///                     overlap_hint {count, sample_paths}, reason}
    ///   sibling_conflicts[] names of all that conflict with main, also if an
    ///                     earlier merge caused it
    ///   warnings[]        every NOTE/WARNING the text path prints
    ///   invariant         Prime-Invariant audit {siblings_checked, orphaned[]}
    ///   cwd_destroyed      true if the caller's cwd was inside a destroyed workspace
    ///   recovery          {pinned_refs[]} recovery refs pinned during the merge
    /// The text path ends with the byte-stable `[OK] merged <ws> into <branch> @ <sha12>`
    /// sentinel, a `(machine-readable: maw ws merge --format json)` hint, and — only
    /// when the cwd was destroyed — the destroy-cwd note as the final line.
    // bn-20fp: the JSON-contract block above lists snake_case field names as
    // plain text on purpose — this is verbatim --help output, so backticks
    // would render literally to the user. Suppress doc_markdown for this item.
    #[allow(clippy::doc_markdown)]
    #[command(verbatim_doc_comment)]
    Merge {
        /// Workspace names to merge
        #[arg(required_unless_present_any = ["abort", "recover"])]
        workspaces: Vec<String>,

        /// Explicit merge target: default workspace, branch-attached workspace, or active change id.
        ///
        /// Use ws:<name> or change:<id> when a bare target is ambiguous.
        #[arg(long, required_unless_present_any = ["abort", "recover"])]
        into: Option<String>,

        /// Abort an interrupted merge left by a killed, OOM'd, panicked, or
        /// Ctrl-C'd `maw ws merge`.
        ///
        /// Same decision as --recover: a merge that never reached COMMIT, or
        /// whose commit provably never landed, is cleared. A merge whose
        /// commit ALREADY landed cannot be aborted without hiding committed
        /// work (Prime Invariant) — it is finished instead, and the output
        /// says so (`maw undo` reverts it).
        ///
        /// Takes no workspaces and no --into. Example:
        ///   maw ws merge --abort
        #[arg(
            long,
            conflicts_with_all = ["check", "plan", "dry_run", "destroy", "resolve", "resolve_all", "recover"]
        )]
        abort: bool,

        /// Recover an interrupted `maw ws merge` (bn-1fcox).
        ///
        /// A crashed merge leaves its journal (merge-state.json) behind, and
        /// merges, `maw epoch sync`, `maw undo` and `maw doctor --repair`
        /// refuse while it exists. This inspects the live refs under the
        /// epoch lock (waiting for any running merge) and:
        ///   - commit already landed: finishes the merge's cleanup (checks
        ///     out the target workspace, runs --destroy if it was requested)
        ///     and clears the journal — refs are never rewound or re-applied;
        ///   - commit provably never landed (or pre-COMMIT): clears it;
        ///   - refs prove neither: refuses, keeps the journal, shows the refs.
        ///
        /// `maw ws merge <ws> ...` runs the same recovery automatically for a
        /// post-COMMIT journal. Takes no workspaces and no --into. Example:
        ///   maw ws merge --recover
        #[arg(
            long,
            conflicts_with_all = ["check", "plan", "dry_run", "destroy", "resolve", "resolve_all"]
        )]
        recover: bool,

        /// Destroy workspaces after successful merge (non-interactive by default)
        #[arg(long)]
        destroy: bool,

        /// Prompt for confirmation before destroying (use with --destroy)
        #[arg(short, long)]
        confirm: bool,

        /// Merge commit message (required when stdin is not a terminal)
        #[arg(short, long)]
        message: Option<String>,

        /// Preview the merge without creating any commits
        #[arg(long)]
        dry_run: bool,

        /// Automatically describe empty commits as 'workspace setup'
        #[arg(long)]
        auto_describe: bool,

        /// Run PREPARE+BUILD+VALIDATE but stop before COMMIT.
        /// Writes deterministic plan to .manifold/artifacts/ and prints a summary.
        /// Combine with --json for machine-parseable output.
        #[arg(long, conflicts_with = "dry_run", conflicts_with = "check")]
        plan: bool,

        /// Pre-flight check: detect conflicts without changing anything.
        /// Exit 0 = safe to merge, non-zero = blocked.
        #[arg(long)]
        check: bool,

        /// Output format: text, json, or pretty.
        ///
        /// With --json / --format json: emits structured JSON for both success
        /// and conflict cases. Conflict output includes per-file details with
        /// workspace attribution, base content, sides, localized atoms, and
        /// resolution strategies.
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,

        /// Resolve conflicts inline. Format: ID=WORKSPACE or ID=content:PATH
        ///
        /// When a merge produces conflicts, each conflict is assigned a short ID
        /// (e.g., cf-k7mx). Re-run the merge with --resolve flags to resolve them:
        ///
        ///   maw ws merge alice bob --into default --message "fix: ..." --resolve cf-k7mx=alice
        ///
        /// Strategies:
        ///   WORKSPACE    — keep named workspace's version (e.g., alice, bob)
        ///   content:PATH — use file at PATH as resolution
        ///
        /// File-level IDs (cf-k7mx) resolve the whole file.
        /// Atom-level IDs (cf-k7mx.0) resolve a specific conflict region (workspace name only).
        #[arg(
            long = "resolve",
            value_name = "ID=STRATEGY",
            conflicts_with = "check",
            conflicts_with = "plan"
        )]
        resolve: Vec<String>,

        /// Resolve all remaining conflicts to this workspace's version.
        ///
        /// Individual --resolve flags take precedence over --resolve-all.
        ///
        ///   maw ws merge alice bob --into default --message "fix: ..." --resolve-all=alice
        #[arg(
            long = "resolve-all",
            value_name = "WORKSPACE",
            conflicts_with = "check",
            conflicts_with = "plan"
        )]
        resolve_all: Option<String>,

        /// Show detailed recovery surface output for each destroyed workspace.
        ///
        /// Without this flag, each destroyed workspace prints a single summary line.
        /// With --verbose, the full `RECOVERY_SURFACE` block is emitted (snapshot ref,
        /// OID, capture mode, artifact path, and recovery command).
        #[arg(short, long)]
        verbose: bool,

        /// Merge although text in a file looks like conflict markers (bn-3h90).
        ///
        /// Use this if a workspace is reported as conflicted because of text
        /// that maw did not write, e.g. in a test fixture. It does not skip a
        /// real conflict: neither one with main, nor markers that maw wrote.
        /// Resolve these (maw ws sync <name>, maw ws resolve <name> --list).
        ///
        /// Also merges a workspace that puts old content back on the target
        /// although none of its commits changed that file (bn-1f3ga).
        #[arg(long)]
        force: bool,

        /// Do not check which other workspaces conflict with main now.
        ///
        /// By default, after the merge, the commits of every other workspace
        /// are replayed onto the new main without changing the workspace, to
        /// report which conflict. This skips that; `maw exec` in a workspace
        /// still finds its conflict. (A merge used to rebase the other
        /// workspaces, hence the name.)
        ///
        /// Equivalent to `merge.auto_rebase_siblings = false` in maw's
        /// config.toml, but scoped to one invocation.
        #[arg(long = "no-auto-rebase")]
        no_auto_rebase: bool,
    },

    /// Show what conflicts, what each side changed there, and how to resolve it
    ///
    /// Changes nothing. For a workspace that conflicts with main: every place
    /// where both changed the same lines, what each of them did to it, the
    /// commits that did it, and the steps to resolve it. The same before
    /// maw ws sync <workspace>, and after it, when conflict markers are in the
    /// files.
    ///
    /// Places that conflict in the same way are shown once, and long changes
    /// are shortened. All about one file: --file <path>.
    ///
    /// With more than one workspace also the conflicts between them, which
    /// maw ws merge would find.
    ///
    /// Exit code: 0, also if there are conflicts. For scripts: `has_conflicts`
    /// in --format json, or maw ws merge <workspace> --check. In the JSON,
    /// `with_main` has everything about conflicts with main, not shortened.
    ///
    /// For working-copy conflicts after a merge (local-vs-merge), use:
    ///   maw ws resolve <workspace> --list
    ///
    /// Examples:
    ///   maw ws conflicts alice               # conflicts for alice
    ///   maw ws conflicts alice --file a.rs   # all about one file
    ///   maw ws conflicts alice bob            # across both workspaces
    ///   maw ws conflicts alice --format json  # machine-parseable output
    #[command(verbatim_doc_comment)]
    Conflicts {
        /// Workspace names to check for conflicts
        #[arg(required = true)]
        workspaces: Vec<String>,

        /// Show only this file, and all of it: every place and line
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,

        /// Output format: text, json, or pretty
        #[arg(long)]
        format: Option<OutputFormat>,

        /// Shorthand for --format json
        #[arg(long, hide = true, conflicts_with = "format")]
        json: bool,
    },

    /// Resolve working-copy conflicts in a workspace
    ///
    /// After a merge produces local-vs-merge conflicts (when the target
    /// workspace had uncommitted edits overlapping with merged files),
    /// use this command to resolve them.
    ///
    /// Each conflicted file contains diff3 markers with labeled sides
    /// (the merged workspace name and the target workspace name).
    /// Use --keep to choose which side to keep.
    ///
    /// --keep accepts two forms:
    ///   NAME              resolve ALL conflicted files to NAME's version
    ///   PATH=NAME         resolve one file to NAME's version
    ///
    /// NAME can be a workspace name, the special value "main" (main's side
    /// after a sync; "epoch" is the same), the special value "both" which concatenates
    /// all sides (keeping all content), or the special value "union" which
    /// is like "both" but with per-hunk line dedup and stable ordering
    /// (ours' lines first, then theirs' lines that aren't already present).
    ///
    /// Multiple --keep flags can be combined for per-file resolution.
    /// Per-block resolution via `cf-N=NAME` is not currently supported.
    /// Use --list to see conflicted files. If you resolved a file manually,
    /// use --accept-current to preserve its current bytes instead of choosing
    /// a recorded side.
    ///
    /// Examples:
    ///   maw ws resolve default --list                          # list all conflicts
    ///   maw ws resolve default --list src/main.rs              # list one file
    ///   maw ws resolve alice --keep main                       # main's side where the two conflict
    ///   maw ws resolve default --keep bn-2sc3                  # resolve all to merged version
    ///   maw ws resolve default --keep default                  # resolve all to local edits
    ///   maw ws resolve default --keep both                     # keep both sides concatenated
    ///   maw ws resolve default --keep union                    # keep both sides, deduped
    ///   maw ws resolve default --keep src/main.rs=bn-2sc3      # resolve one file
    ///   maw ws resolve default --accept-current -- src/main.rs # accept a manual resolution
    #[command(verbatim_doc_comment)]
    Resolve {
        /// Workspace containing conflicts
        workspace: String,

        /// File paths to list blocks for (with --list) or filter (with --keep)
        #[arg()]
        paths: Vec<String>,

        /// Resolution strategy (repeatable). Two forms:
        ///   NAME          — resolve all files to NAME's version
        ///   PATH=NAME     — resolve one file
        #[arg(long, conflicts_with = "list")]
        keep: Vec<String>,

        /// Accept the current file contents as the manual resolution.
        /// Refuses while conflict markers remain. Any validated leading maw
        /// conflict header is removed; all remaining bytes are preserved.
        #[arg(long, conflicts_with_all = ["keep", "list"])]
        accept_current: bool,

        /// List conflicted files and blocks (with IDs for per-block resolution)
        #[arg(long)]
        list: bool,

        /// Output format: text or json
        #[arg(long)]
        format: Option<OutputFormat>,
    },
}

/// # Errors
///
/// Returns an error if the selected workspace command fails.
///
/// # Panics
///
/// Panics if clap dispatches an impossible create argument state.
#[allow(clippy::too_many_lines)]
pub fn run(cmd: WorkspaceCommands) -> Result<()> {
    match cmd {
        WorkspaceCommands::Create {
            name,
            random,
            from,
            change,
            persistent,
            template,
            description,
        } => {
            // bn-21qy: resolve the name early so we can validate it before
            // anything else (including the source-required check whose hint
            // must not suggest "maw ws create --from main default").
            let resolved_name = if random {
                None // generated later, after source check
            } else {
                name
            };

            // bn-21qy: refuse the reserved name 'default' at the CLI layer.
            // In the consolidated layout the default workspace IS the repo
            // root; creating .maw/workspaces/default produces an impostor
            // that can't be used, merged, or (before this fix) destroyed.
            // v2-bare is naturally protected (ws/default already exists), but
            // we add the explicit check for both layouts to be consistent and
            // to surface a clear, actionable error instead of a collision
            // error deep in the backend.
            // This check is here (not in create_with_output) so that internal
            // callers (restore, recover, changes) that legitimately do NOT
            // pass "default" are unaffected.
            if resolved_name.as_deref() == Some(DEFAULT_WORKSPACE) {
                bail!(
                    "'default' is reserved for the default workspace (the repo root in consolidated layout).\n  \
                     To work in the default workspace: maw exec default -- <command>\n  \
                     To create an agent workspace: maw ws create --from main <name>"
                );
            }

            if from.is_none() && change.is_none() {
                let name_hint = if random {
                    "<name>".to_string()
                } else {
                    resolved_name.unwrap_or_else(|| "<name>".to_string())
                };
                bail!(
                    "Workspace create requires an explicit source.\n  Use one of:\n    maw ws create --from main {name_hint}\n    maw ws create --change <change-id> {name_hint}"
                );
            }
            let name = if random {
                names::generate_workspace_name()
            } else {
                resolved_name.expect("name is required unless --random is set")
            };
            create::create(
                &name,
                from.as_deref(),
                change.as_deref(),
                persistent,
                template,
                description.as_deref(),
            )
        }
        WorkspaceCommands::Describe { name, message } => describe::describe(&name, &message),
        WorkspaceCommands::Annotate {
            name,
            key,
            json_value,
        } => annotate::annotate(&name, &key, &json_value),
        WorkspaceCommands::Destroy {
            name,
            confirm,
            force,
            dry_run,
            format,
        } => {
            if dry_run {
                destroy_preview::preview(&name, force, format)
            } else {
                // bn-voy5: `--format` is now also consumed by the
                // refusal renderer (DestroyRefusal text/JSON via
                // bn-c6l3 scaffold), not only by `--dry-run`.
                create::destroy(&name, confirm, force, format)
            }
        }
        WorkspaceCommands::Restore { name } => restore::restore(&name),
        WorkspaceCommands::Recover {
            name,
            recovery_ref,
            search,
            context,
            max_hits,
            regex,
            ignore_case,
            text,
            show,
            to,
            restore_file,
            force,
            gc,
            all,
            dry_run,
            format,
            json,
        } => {
            let fmt = OutputFormat::resolve(OutputFormat::with_json_flag(format, json));

            // --gc mode: detect and clean up dangling snapshot refs.
            if gc {
                return recover::gc(all, dry_run, fmt);
            }

            // --ref is mutually exclusive with positional name.
            if recovery_ref.is_some() && name.is_some() {
                anyhow::bail!(
                    "Cannot use both <name> and --ref.
    Use <name> for destroyed-workspace history, or --ref for an explicit recovery snapshot."
                )
            }

            // Search mode (content search across pinned recovery refs).
            if let Some(pattern) = search {
                if show.is_some() || to.is_some() || restore_file.is_some() {
                    anyhow::bail!(
                        "--search cannot be combined with --show, --to, or --restore-file."
                    )
                }

                return recover::search(
                    &pattern,
                    name.as_deref(),
                    recovery_ref.as_deref(),
                    context,
                    max_hits,
                    regex,
                    ignore_case,
                    text,
                    fmt,
                );
            }

            // --restore-file dispatch (mutually exclusive with --show / --to).
            if let Some(rf_path) = restore_file {
                if show.is_some() || to.is_some() {
                    anyhow::bail!("--restore-file cannot be combined with --show or --to.")
                }
                return match (name, recovery_ref) {
                    (Some(n), None) => recover::restore_file(&n, &rf_path, force),
                    (None, Some(r)) => recover::restore_file_by_ref(&r, &rf_path, force),
                    (None, None) => anyhow::bail!(
                        "--restore-file requires a workspace name or --ref.
  Usage:
    maw ws recover <name> --restore-file <path>
    maw ws recover --ref <ref> --restore-file <path>"
                    ),
                    (Some(_), Some(_)) => unreachable!("guarded above"),
                };
            }

            // --force without --restore-file is a usage error (no other flag uses it yet).
            if force {
                anyhow::bail!("--force is only meaningful with --restore-file.");
            }

            match (name, recovery_ref, show, to) {
                // Explicit ref: show file
                (None, Some(r), Some(path), None) => recover::show_file_by_ref(&r, &path),
                // Explicit ref: restore
                (None, Some(r), None, Some(target)) => recover::restore_ref_to(&r, &target),
                // Explicit ref without action
                (None, Some(_), None, None) => {
                    anyhow::bail!(
                        "--ref requires --show, --to, --restore-file, or --search.
    Examples:
    maw ws recover --ref <ref> --show <path>
    maw ws recover --ref <ref> --restore-file <path>
    maw ws recover --ref <ref> --to <new-workspace>
    maw ws recover --ref <ref> --search <pattern>"
                    )
                }

                // Destroyed workspace latest snapshot: show file
                (Some(n), None, Some(path), None) => recover::show_file(&n, &path),
                // Destroyed workspace latest snapshot: restore
                (Some(n), None, None, Some(target)) => recover::restore_to(&n, &target),
                // Destroyed workspace history
                (Some(n), None, None, None) => recover::show_workspace(&n, fmt),
                // List destroyed workspaces
                (None, None, None, None) => recover::list_destroyed(fmt),

                // Invalid combos
                (None, None, Some(_), _) => {
                    anyhow::bail!(
                        "--show requires a workspace name or --ref.
  Usage:
    maw ws recover <name> --show <path>
    maw ws recover --ref <ref> --show <path>"
                    )
                }
                (None, None, _, Some(_)) => {
                    anyhow::bail!(
                        "--to requires a workspace name or --ref.
  Usage:
    maw ws recover <name> --to <new-name>
    maw ws recover --ref <ref> --to <new-name>"
                    )
                }
                (Some(_), Some(_), _, _) => unreachable!(),
                (Some(_), None, Some(_), Some(_)) | (None, Some(_), Some(_), Some(_)) => {
                    anyhow::bail!(
                        "Cannot use --show and --to together.
  Use --show to inspect, or --to to restore."
                    )
                }
            }
        }
        WorkspaceCommands::List {
            verbose,
            check,
            format,
            json,
            names,
        }
        | WorkspaceCommands::Ls {
            verbose,
            check,
            format,
            json,
            names,
        } => {
            if names {
                list::list_names()
            } else {
                list::list(
                    verbose,
                    check,
                    OutputFormat::resolve(OutputFormat::with_json_flag(format, json)),
                )
            }
        }
        WorkspaceCommands::Status { format, json } => status::status(OutputFormat::resolve(
            OutputFormat::with_json_flag(format, json),
        )),
        WorkspaceCommands::Touched {
            workspace,
            format,
            json,
        } => {
            let fmt = OutputFormat::resolve(OutputFormat::with_json_flag(format, json));
            touched::touched(&workspace, fmt)
        }
        WorkspaceCommands::Diff {
            workspace,
            path_args,
            against,
            stat,
            name_only,
            name_status,
            json,
            paths,
        } => {
            let mut all_paths = paths;
            all_paths.extend(path_args);
            let format = if json {
                diff::DiffFormat::Json
            } else if stat {
                diff::DiffFormat::Stat
            } else if name_status {
                diff::DiffFormat::NameStatus
            } else if name_only {
                diff::DiffFormat::NameOnly
            } else {
                diff::DiffFormat::Patch
            };
            diff::diff(&workspace, against.as_deref(), format, &all_paths)
        }
        WorkspaceCommands::Overlap {
            ws1,
            ws2,
            format,
            json,
        } => {
            let fmt = OutputFormat::resolve(OutputFormat::with_json_flag(format, json));
            overlap::overlap(&ws1, &ws2, fmt)
        }
        WorkspaceCommands::Sync {
            name,
            all,
            no_rebase,
            rebase,
            undo,
            format,
            json,
        } => {
            if rebase {
                eprintln!(
                    "note: --rebase is now the default; flag will be removed in a future version"
                );
            }
            let fmt = OutputFormat::with_json_flag(format, json).unwrap_or(OutputFormat::Text);
            if undo {
                sync::undo_sync(name.as_deref(), fmt)
            } else {
                sync::sync(name.as_deref(), all, no_rebase, fmt)
            }
        }
        WorkspaceCommands::History {
            name,
            limit,
            format,
            json,
        } => history::history(&name, limit, OutputFormat::with_json_flag(format, json)),
        WorkspaceCommands::Undo { name } => undo::undo(&name),
        WorkspaceCommands::Prune { force, empty } => prune::prune(force, empty),
        WorkspaceCommands::Clean {
            name,
            paths,
            dry_run,
            ignored,
            force,
            format,
            json,
        } => {
            let fmt = OutputFormat::with_json_flag(format, json).unwrap_or(OutputFormat::Text);
            clean::clean(name, paths, dry_run, ignored, force, fmt)
        }
        WorkspaceCommands::CleanBuild { name, all } => clean_build::clean_build(name, all),
        WorkspaceCommands::RepairOplog { name, dry_run } => {
            oplog_runtime::repair_oplog(&name, dry_run)
        }
        WorkspaceCommands::Attach { name, revision } => create::attach(&name, revision.as_deref()),
        WorkspaceCommands::AttachBranch { name, branch } => create::attach_branch(&name, &branch),
        WorkspaceCommands::Advance { name, format, json } => {
            let fmt = OutputFormat::resolve(OutputFormat::with_json_flag(format, json));
            advance::advance(&name, fmt)
        }
        WorkspaceCommands::Merge {
            workspaces,
            into,
            abort,
            recover,
            destroy,
            confirm,
            message,
            dry_run,
            auto_describe: _,
            plan,
            check,
            format,
            json,
            resolve,
            resolve_all,
            verbose,
            force,
            no_auto_rebase,
        } => {
            let fmt = OutputFormat::resolve(OutputFormat::with_json_flag(format, json));
            let root = repo_root()?;
            if abort {
                return merge::abort_in_progress_merge(&root, fmt);
            }
            if recover {
                return merge::recover_in_progress_merge(&root, fmt);
            }
            // Past this point a merge target is required; clap guarantees
            // `into` is Some unless --abort was passed (handled above).
            let into = into.ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing --into target.\n  \
                     Usage: maw ws merge <workspaces> --into <target> --message \"...\"\n  \
                     To recover a stuck merge instead: maw ws merge --recover"
                )
            })?;
            if check {
                let target = match resolve_merge_target(&root, &into) {
                    Ok(target) => target,
                    Err(err) => {
                        if fmt == OutputFormat::Json {
                            let reason = err.to_string();
                            let payload = merge::json_not_ready_result(&workspaces, reason.clone());
                            println!("{}", fmt.serialize(&payload)?);
                            bail!("merge check: {reason}");
                        }
                        return Err(err);
                    }
                };
                return merge::check_merge(
                    &workspaces,
                    fmt,
                    &target.workspace,
                    &target.branch,
                    target.change_id.as_deref(),
                    target.updates_epoch,
                    force,
                );
            }
            if plan {
                if fmt == OutputFormat::Json {
                    let target = match resolve_merge_target(&root, &into) {
                        Ok(target) => target,
                        Err(err) => {
                            let reason = err.to_string();
                            let payload = merge::json_not_ready_result(&workspaces, reason.clone());
                            println!("{}", fmt.serialize(&payload)?);
                            bail!("merge plan: {reason}");
                        }
                    };
                    return match merge::plan_merge(
                        &workspaces,
                        fmt,
                        &target.workspace,
                        &target.branch,
                        target.change_id.as_deref(),
                        target.updates_epoch,
                    ) {
                        Ok(()) => Ok(()),
                        Err(err) => {
                            let reason = err.to_string();
                            let payload = merge::json_not_ready_result(&workspaces, reason.clone());
                            println!("{}", fmt.serialize(&payload)?);
                            bail!("merge plan: {reason}");
                        }
                    };
                }

                let target = resolve_merge_target(&root, &into)?;
                return merge::plan_merge(
                    &workspaces,
                    fmt,
                    &target.workspace,
                    &target.branch,
                    target.change_id.as_deref(),
                    target.updates_epoch,
                );
            }

            let target = resolve_merge_target(&root, &into)?;

            // Resolve the commit message: --message flag, editor (TTY), or error.
            // Deferred until after merge() validates basic preconditions (e.g.
            // rejecting default workspace, empty list) so those errors surface
            // before the editor opens or the "no --message" error fires.
            // Treat empty/whitespace-only --message the same as omitting it.
            let message = message.filter(|m| !m.trim().is_empty());
            let resolved_message = if let Some(m) = message {
                m
            } else if dry_run {
                String::new()
            } else if std::io::stdin().is_terminal() {
                edit_merge_message(&workspaces)?
            } else {
                bail!(
                    "No --message provided and stdin is not a terminal.\n  \
                      Usage: maw ws merge <workspaces> --into <target> --message \"feat: description of changes\"\n  \
                     \n  \
                     A commit message is required so that merge history captures intent."
                );
            };

            merge::merge(
                &workspaces,
                &merge::MergeOptions {
                    destroy_after: destroy,
                    confirm,
                    message: if dry_run {
                        None
                    } else {
                        Some(&resolved_message)
                    },
                    dry_run,
                    format: fmt,
                    target_workspace: &target.workspace,
                    target_branch: &target.branch,
                    target_change_id: target.change_id.as_deref(),
                    target_updates_epoch: target.updates_epoch,
                    resolve,
                    resolve_all,
                    verbose,
                    force,
                    auto_rebase_siblings: if no_auto_rebase { Some(false) } else { None },
                },
            )
        }
        WorkspaceCommands::Conflicts {
            workspaces,
            file,
            format,
            json,
        } => {
            let fmt = OutputFormat::resolve(OutputFormat::with_json_flag(format, json));
            merge::show_conflicts(&workspaces, file.as_deref(), fmt)
        }
        WorkspaceCommands::Resolve {
            workspace,
            paths,
            keep,
            accept_current,
            list,
            format,
        } => {
            let fmt = OutputFormat::resolve(format);
            resolve::run(&workspace, &paths, &keep, accept_current, list, fmt)
        }
    }
}

/// # Errors
///
/// Returns an error if the repository root cannot be discovered.
pub fn repo_root() -> Result<PathBuf> {
    // First preference: ask git for its common-dir. This is the authoritative
    // answer from any worktree context — git always knows its own common-dir,
    // whether we're at the repo root, inside ws/alice/, or deep in a subtree.
    // The ancestor walk is tried second because it can be fooled: ws/<name>/
    // has a .git gitfile, so if .manifold/ was accidentally created inside a
    // workspace (e.g. by running `maw init` from inside one), the walk would
    // incorrectly return the workspace directory as the repo root.
    // TODO(gix): replace with a dedicated GitRepo method for repo-root discovery.
    // rev-parse --git-common-dir is not a simple rev-parse — it's a git CLI option.
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output();
    if let Ok(output) = output
        && output.status.success()
    {
        return root_of(Path::new(String::from_utf8_lossy(&output.stdout).trim()));
    }

    // Fallback: ancestor walk for Manifold markers. Used when git is not
    // available or not in a git repo at all. Tolerates both layouts:
    // - V2:           .manifold/ + (ws/ or .git)
    // - Consolidated: .maw/manifold/ + .git
    let cwd = std::env::current_dir().context("Could not determine current directory")?;
    if let Some(root) = cwd.ancestors().find(|dir| {
        let consolidated_marker = dir.join(MAW_DIR).join("manifold").is_dir();
        let v2_marker = dir.join(".manifold").is_dir()
            && (dir.join(V2_WORKSPACES_DIR).is_dir() || dir.join(".git").exists());
        consolidated_marker || v2_marker
    }) {
        return Ok(root.to_path_buf());
    }

    bail!(
        "Not in a Manifold repository (searched upward from the current directory).\n  \
         Current directory: {}\n  \
         maw commands must run from inside the repo \u{2014} cd to the repo first, e.g.:\n    \
         cd /path/to/repo && maw exec <workspace> -- <command>\n  \
         If this directory SHOULD be a Manifold repo, run `maw init`.",
        cwd.display()
    )
}

/// The repo root that belongs to git's common directory.
///
/// # Errors
///
/// Returns an error if that has no parent directory.
pub fn root_of(common_dir: &Path) -> Result<PathBuf> {
    let mut root = common_dir
        .parent()
        .context("Cannot determine repo root from git common dir")?;

    // Support nested common-dir layouts like <root>/.manifold/git.
    if root.file_name().is_some_and(|name| name == ".manifold") {
        root = root
            .parent()
            .context("Cannot determine repo root from nested common dir")?;
    }

    // repo.git layout: common-dir is <root>/repo.git, so parent is <root>.
    // Standard layout: common-dir is <root>/.git, so parent is <root>.
    // Both cases give us the correct root directly.
    Ok(root.to_path_buf())
}

/// Return the best directory for running git commands.
///
/// In the v2 bare-repo model, the repo root has no working tree, so this
/// returns `ws/default/` when it exists, falling back to the repo root.
/// In the consolidated `.maw/` layout, the root IS the live checkout / the
/// privileged target, so this returns the root directly.
///
/// # Errors
///
/// Returns an error if the repository root cannot be discovered.
pub fn git_cwd() -> Result<PathBuf> {
    let root = repo_root()?;
    let flavor = LayoutFlavor::detect_with_env(&root);
    match flavor {
        LayoutFlavor::ConsolidatedMawDir => Ok(root),
        LayoutFlavor::V2WsRoot => {
            let default_ws = flavor.default_target_path(&root, DEFAULT_WORKSPACE);
            if default_ws.exists() {
                Ok(default_ws)
            } else {
                Ok(root)
            }
        }
    }
}

/// Absolute path to the DEFAULT workspace's worktree.
///
/// In the consolidated `.maw/` layout the default workspace **is the repo
/// root** — there is no `.maw/workspaces/default/` directory. Only the v2
/// layout materializes it at `ws/<default>/`.
///
/// Any command that writes into "the default workspace" must resolve it
/// through here (or [`LayoutFlavor::default_target_path`]) and never through
/// `workspace_path(DEFAULT_WORKSPACE)`, which unconditionally returns
/// `<workspaces-dir>/default` and therefore points at a non-existent directory
/// in the consolidated layout (bn-2nhl: this broke `maw ws recover
/// --restore-file`, the recovery command maw itself prints).
///
/// # Errors
///
/// Returns an error if the repository root cannot be discovered.
pub fn default_workspace_path() -> Result<PathBuf> {
    let root = repo_root()?;
    let flavor = LayoutFlavor::detect_with_env(&root);
    // bn-15ebo: in the consolidated layout the default workspace IS the repo
    // root whatever `.maw.toml` says, so an invalid config must not block
    // recovery (`ws recover --restore-file`) here.
    if flavor == LayoutFlavor::ConsolidatedMawDir {
        return Ok(flavor.default_target_path(&root, DEFAULT_WORKSPACE));
    }
    // bn-qi5br: v2 resolves `ws/<default_workspace>`; callers write into this
    // path, so an invalid .maw.toml must not silently redirect them to
    // "default".
    let config = MawConfig::require(&root, "maw ws recover --restore-file")?;
    Ok(flavor.default_target_path(&root, config.default_workspace()))
}

/// Detect the layout flavor for the current repo.
///
/// Convenience wrapper that combines [`repo_root`] + [`LayoutFlavor::detect_with_env`].
///
/// # Errors
///
/// Returns an error if the repository root cannot be discovered.
pub fn detect_layout() -> Result<LayoutFlavor> {
    let root = repo_root()?;
    Ok(LayoutFlavor::detect_with_env(&root))
}

/// Resolve the absolute on-disk path for a `maw cd <name>` recipe.
///
/// The sentinel `default` resolves to the privileged target (repo root in
/// the consolidated layout, `ws/default/` in v2). Any other name resolves
/// to the corresponding workspace directory.
///
/// # Errors
///
/// Returns an error if the name is invalid or the workspace does not exist.
pub fn resolve_workspace_path_for_cd(name: &str) -> Result<PathBuf> {
    let root = repo_root()?;
    let flavor = LayoutFlavor::detect_with_env(&root);
    let config = MawConfig::load_or_warn(&root);
    let default = config.default_workspace().to_owned();
    let path = if name == default || name == DEFAULT_WORKSPACE {
        flavor.default_target_path(&root, &default)
    } else {
        validate_workspace_name(name)?;
        flavor.workspace_path(&root, name)
    };
    if !path.exists() {
        bail!(
            "Workspace path does not exist: {}\n  Check available workspaces: maw ws list",
            path.display()
        );
    }
    Ok(path)
}

/// Load the manifold `config.toml` layered with `.maw.toml` (bn-ila3).
///
/// Warnings about `.maw.toml` settings without effect go to stderr.
///
/// # Errors
///
/// Returns an error if either config file cannot be read or parsed, or if one
/// that can be committed defines commands (bn-39cwb).
pub fn load_manifold_config_layered(root: &Path, manifold_dir: &Path) -> Result<ManifoldConfig> {
    let maw_toml = LayoutFlavor::detect_with_env(root)
        .maw_toml_search_paths(root, DEFAULT_WORKSPACE)
        .into_iter()
        .find(|p| p.exists());
    let layered = if LayoutFlavor::detect_with_env(root).manifold_dir(root) == manifold_dir {
        ManifoldConfig::load_layered_for_root(root, maw_toml.as_deref())
    } else {
        let config = manifold_dir.join("config.toml");
        maw_core::config::refuse_committed_commands(root, [Some(config.as_path())])
            .and_then(|()| ManifoldConfig::load_layered(&config, maw_toml.as_deref()))
    }
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    emit_config_warnings(&layered.warnings);
    Ok(layered.config)
}

/// Refuse a `maw ws sync` / `maw ws merge` operand that is a merge quarantine.
///
/// A quarantine (`merge-quarantine-<id>`, bn-2dyz) has a HEAD that is a merge
/// candidate anchored at the quarantine's recorded epoch; rebasing or
/// re-merging it would rewrite the candidate out from under
/// `maw merge promote`. The only ways out are promote and abandon.
///
/// # Errors
///
/// Returns the refusal when `name` is a quarantine workspace.
pub fn refuse_quarantine_operand(name: &str, command: &str) -> Result<()> {
    if let Some(id) = maw_core::merge::quarantine_id::merge_id_from_name(name) {
        bail!(
            "'{name}' is a merge quarantine (a merge that failed validation); \
             `{command}` does not operate on quarantines.\n  \
             To fix: repair it in place, then promote it: maw merge promote {id}\n  \
             Or discard it: maw merge abandon {id}"
        );
    }
    Ok(())
}

/// Load the manifold config for `root` from its single canonical location.
///
/// That is `LayoutFlavor::manifold_config_path`, with the deprecated
/// consolidated-layout `.maw/config.toml` as a per-key fallback (bn-2dyz).
/// Deprecation warnings go to stderr once per process.
///
/// # Errors
///
/// Returns the canonical file's read/parse error.
pub fn load_manifold_config(root: &Path) -> Result<ManifoldConfig, maw_core::config::ConfigError> {
    let resolved = ManifoldConfig::load_for_root(root)?;
    emit_config_warnings(&resolved.warnings);
    Ok(resolved.config)
}

/// Load the manifold config for a state-mutating command (bn-hcbc8).
///
/// An unparseable config is an error, never a silent fallback to defaults: a
/// typo could otherwise flip safety settings (`merge.auto_absorb_ff`,
/// `merge.auto_rebase_siblings`, `append_only`, the post-rebase sanity
/// check, …). Call this before taking any lock or mutating any state.
///
/// # Errors
///
/// Returns an actionable error naming the file and the parse error.
pub fn require_manifold_config(root: &Path, command: &str) -> Result<ManifoldConfig> {
    load_manifold_config(root).map_err(|e| invalid_manifold_config_error(&e, command))
}

/// The refusal for an unparseable manifold config (bn-hcbc8).
fn invalid_manifold_config_error(
    e: &maw_core::config::ConfigError,
    command: &str,
) -> anyhow::Error {
    anyhow::anyhow!(
        "invalid maw config: {e}\n  \
         `{command}` refuses to run with default settings instead: a typo there \
         could silently change safety settings (merge.auto_absorb_ff, \
         merge.append_only, merge.auto_rebase_siblings, validation, ...).\n  \
         To fix: correct the file (the line above names the problem), then retry."
    )
}

/// Load the manifold config for a read-only command (bn-hcbc8).
///
/// An unparseable config falls back to defaults so status/list keep working,
/// but warns loudly (once per process) with the file and the parse error.
#[must_use]
pub fn load_manifold_config_or_warn(root: &Path) -> ManifoldConfig {
    match load_manifold_config(root) {
        Ok(config) => config,
        Err(e) => {
            emit_config_warnings(&[format!(
                "invalid maw config: {e}\n  Using default settings for this read-only \
                 command; commands that change state (merge, sync, resolve, ...) will \
                 refuse until it is fixed.\n  To fix: correct the file."
            )]);
            ManifoldConfig::default()
        }
    }
}

/// Print config warnings to stderr, each distinct message at most once per
/// process (several code paths load the config during one merge).
fn emit_config_warnings(warnings: &[String]) {
    static SEEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for warning in warnings {
        if seen.insert(warning.clone()) {
            eprintln!("WARNING: {warning}");
        }
    }
}

/// Resolve the workspace backend from the manifold `config.toml` and platform capabilities.
///
/// Auto-selects the best backend for the current platform and repo size (§7.5).
/// Falls back to `git-worktree` if detection fails or no `CoW` backend is available.
///
/// # Errors
///
/// Returns an error if the repository root cannot be discovered or backend setup fails.
pub fn get_backend() -> Result<AnyBackend> {
    let root = repo_root()?;

    // Load the manifold config (missing file → all defaults) from its
    // canonical, layout-aware location (bn-2dyz).
    // bn-hcbc8: an invalid config warns loudly here (every command resolves
    // a backend); state-mutating commands refuse separately via
    // `require_manifold_config` before they touch anything.
    let manifold_config = load_manifold_config_or_warn(&root);
    let configured_kind = manifold_config.workspace.backend;

    // Detect platform capabilities (cached in .manifold/platform-capabilities).
    let caps = platform::detect_or_load(&root);

    // Estimate repo file count for threshold-based selection.
    let file_count = platform::estimate_repo_file_count(&root).unwrap_or(0);

    // Resolve the concrete backend kind (auto → specific).
    let resolved = platform::resolve_backend_kind(configured_kind, file_count, &caps);

    // Construct and return the backend.
    AnyBackend::from_kind(resolved, root).or_else(|e| {
        // If the resolved backend fails to initialize (e.g., overlay not
        // available despite detection), fall back to git-worktree and warn.
        tracing::warn!("Backend init failed ({e}), falling back to git-worktree");
        AnyBackend::from_kind(BackendKind::GitWorktree, repo_root()?)
    })
}

/// Returns `true` if `candidate` is `container` or a descendant of it, after
/// canonicalizing both (handles symlinks/`..`). Pure and side-effect-free —
/// unit-testable without touching the process's actual working directory.
fn path_is_within(container: &std::path::Path, candidate: &std::path::Path) -> bool {
    let container_canon = container
        .canonicalize()
        .unwrap_or_else(|_| container.to_path_buf());
    let candidate_canon = candidate
        .canonicalize()
        .unwrap_or_else(|_| candidate.to_path_buf());
    candidate_canon.starts_with(&container_canon)
}

/// Returns `true` if the process's current working directory is inside
/// `ws_path` (canonicalized comparison, handles symlinks/`..`).
///
/// Must be called BEFORE the workspace directory is deleted — once the
/// directory is gone, `std::env::current_dir()` can itself start failing
/// (bn-1aey / bn-38nz item 6). If `current_dir()` fails for any reason we
/// conservatively return `false` rather than propagate an error: this check
/// is advisory (it only gates a warning), never a reason to block destroy.
pub(crate) fn cwd_is_inside(ws_path: &std::path::Path) -> bool {
    let Ok(cwd) = std::env::current_dir() else {
        return false;
    };
    path_is_within(ws_path, &cwd)
}

/// Ensure CWD is the repo root. Mutation commands must run from root
/// to avoid agent confusion about which workspace context they're in.
fn ensure_repo_root() -> Result<PathBuf> {
    let root = repo_root()?;
    let cwd = std::env::current_dir().context(
        "Could not determine current directory \
         (current directory may have been deleted, e.g. by a workspace destroy — \
         cd to the project root and retry)",
    )?;

    // Canonicalize both for reliable comparison (handles symlinks, ..)
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.clone());
    let cwd_canon = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());

    // Allow running from repo root or any subdirectory (e.g. ws/default/).
    // This lets agents use `maw exec default -- maw ws create <name>` or
    // run maw commands from inside a workspace directory.
    if !cwd_canon.starts_with(&root_canon) {
        bail!(
            "This command must be run from within the repo.\n\
             \n  You are in: {}\n  Repo root:  {}\n\
             \n  Run from repo root, or use: maw exec <workspace> -- <command>",
            cwd.display(),
            root.display()
        );
    }

    Ok(root)
}

/// Directory where individual workspace worktrees live.
///
/// Dispatched on layout flavor (v2 → `<root>/ws/`, consolidated →
/// `<root>/.maw/workspaces/`).
fn workspaces_dir() -> Result<PathBuf> {
    let root = repo_root()?;
    let flavor = LayoutFlavor::detect_with_env(&root);
    Ok(flavor.workspaces_dir(&root))
}

/// # Errors
///
/// Returns an error if `name` is invalid or the repository root cannot be discovered.
pub fn workspace_path(name: &str) -> Result<PathBuf> {
    validate_workspace_name(name)?;
    Ok(workspaces_dir()?.join(name))
}

/// Validate workspace name using the canonical rules in [`WorkspaceId`].
///
/// This delegates to `WorkspaceId::new()` so that the CLI and core layers
/// enforce identical rules: lowercase alphanumeric with hyphens, 1–64
/// characters, no leading/trailing/consecutive hyphens.
fn validate_workspace_name(name: &str) -> Result<()> {
    WorkspaceId::new(name)
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Format a Unix timestamp in milliseconds as ISO-8601 UTC, millisecond
/// precision (e.g. `2026-08-15T12:34:56.789Z`).
///
/// Shared by [`now_timestamp_iso8601`] (the current time) and any caller
/// rendering an already-recorded millisecond timestamp — e.g. `maw merge
/// last-conflict`, which used to print the raw `ts_unix_ms` integer
/// (bn-34wr). Reuse this instead of adding another ad hoc formatter.
pub(crate) fn format_timestamp_millis_iso8601(total_millis: u64) -> String {
    let millis = total_millis % 1000;
    let secs = total_millis / 1000;

    let sec = secs % 60;
    let min = (secs / 60) % 60;
    let hour = (secs / 3_600) % 24;
    let days = secs / 86_400;

    let (year, month, day) = maw_git::days_to_ymd(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

pub(crate) fn now_timestamp_iso8601() -> String {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();

    let total_millis = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX);
    format_timestamp_millis_iso8601(total_millis)
}

/// Drop the records of workspaces whose directory is gone. What only they had is
/// kept, and named (bn-2rwzt), as is what the caller has `kept` before.
fn prune_worktree_records(root: &Path, kept: Option<maw_git::KeptCommit>) {
    use maw_git::GitRepo as _;
    let pruned = maw_git::GixRepo::open(root).and_then(|repo| repo.worktree_prune());
    match pruned {
        Ok(mut pruned) => {
            pruned.extend(kept);
            pruned.sort_by(|a, b| a.ref_name.cmp(&b.ref_name));
            pruned.dedup();
            note_kept_commits(&pruned);
        }
        Err(e) => tracing::warn!(error = %e, "could not prune worktree records"),
    }
}

/// Tell the user about commits that would have been lost with a worktree.
pub(crate) fn note_kept_commits(kept: &[maw_git::KeptCommit]) {
    for commit in kept {
        eprintln!(
            "NOTE: the directory of workspace '{ws}' was gone; its last commit {oid} is kept. \
             See: maw ws recover {ws}",
            ws = commit.worktree,
            oid = &commit.commit.to_string()[..12]
        );
    }
}

/// Nanosecond-precision variant of `now_timestamp_iso8601`.
///
/// Use this when the timestamp is embedded in a filename or git ref name
/// that must be unique across rapid back-to-back calls (e.g., destroy
/// records and recovery refs). Standard millisecond precision is not
/// sufficient for tests or scripts that create two artifacts in quick
/// succession (bn-2dy4).
pub(crate) fn now_timestamp_iso8601_precise() -> String {
    maw_git::utc_timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

/// Open `$EDITOR` / `$VISUAL` / `vi` to collect a merge commit message,
/// exactly like `git commit` does when invoked without `-m`.
///
/// Returns the first non-blank, non-comment line (the subject). Lines
/// starting with `#` are stripped (editor hint comments).
fn edit_merge_message(workspaces: &[String]) -> Result<String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());

    let dir = std::env::temp_dir();
    let msg_path = dir.join("MAW_MERGE_MSG");

    // Seed the file with a comment template.
    let template = format!(
        "\n\
         # Enter a merge commit message. Lines starting with '#' are ignored.\n\
         # Merging workspace(s): {}\n\
         #\n\
         # An empty message aborts the merge.\n",
        workspaces.join(", ")
    );
    std::fs::write(&msg_path, &template)
        .with_context(|| format!("write merge message template to {}", msg_path.display()))?;

    let status = Command::new(&editor)
        .arg(&msg_path)
        .status()
        .with_context(|| format!("launch editor '{editor}'"))?;

    if !status.success() {
        bail!("Editor exited with non-zero status — merge aborted.");
    }

    let content = std::fs::read_to_string(&msg_path)
        .with_context(|| format!("read merge message from {}", msg_path.display()))?;
    let _ = std::fs::remove_file(&msg_path);

    let message: String = content
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();

    if message.is_empty() {
        bail!("Empty merge message — merge aborted.");
    }

    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::{format_timestamp_millis_iso8601, metadata, path_is_within, resolve_merge_target};
    use crate::changes::store::{
        ChangeGit, ChangeRecord, ChangeSource, ChangeState, ChangeWorkspaces, ChangesStore,
    };
    use tempfile::tempdir;

    // -----------------------------------------------------------------------
    // bn-34wr: format_timestamp_millis_iso8601 (shared by last-conflict, etc.)
    // -----------------------------------------------------------------------

    #[test]
    fn format_timestamp_millis_iso8601_epoch_zero() {
        assert_eq!(
            format_timestamp_millis_iso8601(0),
            "1970-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn format_timestamp_millis_iso8601_known_instant() {
        // 1786825008840 ms — the exact raw value bn-34wr's field report saw
        // printed unformatted by `maw merge last-conflict`.
        assert_eq!(
            format_timestamp_millis_iso8601(1_786_825_008_840),
            "2026-08-15T20:16:48.840Z"
        );
    }

    // -----------------------------------------------------------------------
    // bn-1aey: path_is_within (destroy-cwd-warning containment helper)
    // -----------------------------------------------------------------------

    #[test]
    fn path_is_within_true_for_direct_child() {
        let dir = tempdir().expect("operation should succeed");
        let container = dir.path().join("ws");
        let child = container.join("sub").join("deep");
        std::fs::create_dir_all(&child).expect("operation should succeed");

        assert!(path_is_within(&container, &child));
    }

    #[test]
    fn path_is_within_true_for_equal_paths() {
        let dir = tempdir().expect("operation should succeed");
        let container = dir.path().join("ws");
        std::fs::create_dir_all(&container).expect("operation should succeed");

        assert!(path_is_within(&container, &container));
    }

    #[test]
    fn path_is_within_false_for_sibling() {
        let dir = tempdir().expect("operation should succeed");
        let container = dir.path().join("ws-a");
        let sibling = dir.path().join("ws-b");
        std::fs::create_dir_all(&container).expect("operation should succeed");
        std::fs::create_dir_all(&sibling).expect("operation should succeed");

        assert!(!path_is_within(&container, &sibling));
    }

    #[test]
    fn path_is_within_false_for_parent_of_container() {
        // The repo root is never "within" a workspace subdirectory of itself.
        let dir = tempdir().expect("operation should succeed");
        let container = dir.path().join("ws").join("bn-1aey");
        std::fs::create_dir_all(&container).expect("operation should succeed");

        assert!(!path_is_within(&container, dir.path()));
    }

    #[cfg(unix)]
    #[test]
    fn path_is_within_resolves_symlinks() {
        let dir = tempdir().expect("operation should succeed");
        let real_ws = dir.path().join("real-ws");
        std::fs::create_dir_all(&real_ws).expect("operation should succeed");
        let link = dir.path().join("link-to-ws");
        std::os::unix::fs::symlink(&real_ws, &link).expect("operation should succeed");

        // Candidate reached via the symlink still canonicalizes into the
        // same real directory as the container.
        assert!(path_is_within(&real_ws, &link));
        assert!(path_is_within(&link, &real_ws));
    }

    fn sample_change(change_id: &str, branch: &str, primary: &str) -> ChangeRecord {
        ChangeRecord {
            schema_version: 1,
            change_id: change_id.to_string(),
            title: "sample".to_string(),
            state: ChangeState::Open,
            created_at: "2026-03-01T00:00:00.000Z".to_string(),
            source: ChangeSource {
                from: "origin/main".to_string(),
                from_oid: "abc".to_string(),
            },
            git: ChangeGit {
                base_branch: "main".to_string(),
                change_branch: branch.to_string(),
            },
            workspaces: ChangeWorkspaces {
                primary: primary.to_string(),
                linked: vec![primary.to_string()],
            },
            tracker: None,
            pr: None,
        }
    }

    #[test]
    fn resolve_merge_target_uses_default_workspace_branch() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        std::fs::create_dir_all(root.join("ws/default")).expect("operation should succeed");
        std::fs::write(
            root.join("ws/default/.maw.toml"),
            "[repo]\nbranch = \"trunk\"\ndefault_workspace = \"default\"\n",
        )
        .expect("operation should succeed");

        let target = resolve_merge_target(root, "default").expect("operation should succeed");
        assert_eq!(target.workspace, "default");
        assert_eq!(target.branch, "trunk");
        assert!(target.change_id.is_none());
        assert!(target.updates_epoch);
    }

    #[test]
    fn resolve_merge_target_from_change_id_uses_change_branch() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        std::fs::create_dir_all(root.join("ws/default")).expect("operation should succeed");

        let store = ChangesStore::open(root);
        let record = sample_change("ch-1aa", "changes/ch-1aa-topic", "agent-7");
        store
            .with_lock("test write", |locked| locked.write_active_record(&record))
            .expect("operation should succeed");

        let target = resolve_merge_target(root, "ch-1aa").expect("operation should succeed");
        assert_eq!(target.workspace, "agent-7");
        assert_eq!(target.branch, "changes/ch-1aa-topic");
        assert_eq!(target.change_id.as_deref(), Some("ch-1aa"));
        assert!(!target.updates_epoch);
    }

    #[test]
    fn resolve_merge_target_workspace_without_branch_attachment_fails() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        std::fs::create_dir_all(root.join("ws/default")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("ws/agent-2")).expect("operation should succeed");

        let err = resolve_merge_target(root, "agent-2")
            .expect_err("operation should fail")
            .to_string();
        assert!(
            err.contains("not attached to a branch"),
            "unexpected error: {err}"
        );
        assert!(
            err.contains("maw ws attach-branch agent-2 <branch>"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_merge_target_from_workspace_branch_attachment() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        std::fs::create_dir_all(root.join("ws/default")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("ws/crib2")).expect("operation should succeed");
        metadata::write(
            root,
            "crib2",
            &metadata::WorkspaceMetadata {
                branch: Some("crib-graph".to_string()),
                ..metadata::WorkspaceMetadata::default()
            },
        )
        .expect("operation should succeed");

        let target = resolve_merge_target(root, "crib2").expect("operation should succeed");
        assert_eq!(target.workspace, "crib2");
        assert_eq!(target.branch, "crib-graph");
        assert!(target.change_id.is_none());
        assert!(!target.updates_epoch);
    }

    #[test]
    fn resolve_merge_target_ambiguous_bare_target_requires_prefix() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        std::fs::create_dir_all(root.join("ws/default")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("ws/ch-1aa")).expect("operation should succeed");

        let store = ChangesStore::open(root);
        let record = sample_change("ch-1aa", "changes/ch-1aa-topic", "agent-7");
        store
            .with_lock("test write", |locked| locked.write_active_record(&record))
            .expect("operation should succeed");

        let err = resolve_merge_target(root, "ch-1aa")
            .expect_err("operation should fail")
            .to_string();
        assert!(err.contains("Ambiguous merge target 'ch-1aa'"));
        assert!(err.contains("--into change:ch-1aa"));
        assert!(err.contains("--into ws:ch-1aa"));
    }

    #[test]
    fn resolve_merge_target_prefixes_disambiguate() {
        let dir = tempdir().expect("operation should succeed");
        let root = dir.path();
        std::fs::create_dir_all(root.join("ws/default")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("ws/ch-1aa")).expect("operation should succeed");
        metadata::write(
            root,
            "ch-1aa",
            &metadata::WorkspaceMetadata {
                branch: Some("workspace-branch".to_string()),
                ..metadata::WorkspaceMetadata::default()
            },
        )
        .expect("operation should succeed");

        let store = ChangesStore::open(root);
        let record = sample_change("ch-1aa", "changes/ch-1aa-topic", "agent-7");
        store
            .with_lock("test write", |locked| locked.write_active_record(&record))
            .expect("operation should succeed");

        let ws_target = resolve_merge_target(root, "ws:ch-1aa").expect("operation should succeed");
        assert_eq!(ws_target.workspace, "ch-1aa");
        assert_eq!(ws_target.branch, "workspace-branch");
        assert!(ws_target.change_id.is_none());

        let change_target =
            resolve_merge_target(root, "change:ch-1aa").expect("operation should succeed");
        assert_eq!(change_target.workspace, "agent-7");
        assert_eq!(change_target.branch, "changes/ch-1aa-topic");
        assert_eq!(change_target.change_id.as_deref(), Some("ch-1aa"));
    }
}
