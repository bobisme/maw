//! BUILD phase of the epoch advancement state machine.
//!
//! Orchestrates the full collect → partition → resolve → build pipeline,
//! operating on frozen inputs from PREPARE. Produces a candidate git commit
//! and records its OID in the merge-state file.
//!
//! # Crash safety
//!
//! - The merge-state file is advanced from `Prepare` to `Build` **before**
//!   any work begins. If a crash occurs during BUILD, recovery sees the
//!   `Build` phase and aborts — safe because no refs were moved.
//! - Git objects written during BUILD (blobs, trees, the candidate commit)
//!   are harmless orphans until COMMIT moves the refs. `git gc` eventually
//!   collects them.
//! - The candidate commit OID is persisted to merge-state with fsync before
//!   returning, so downstream phases can always find it.
//!
//! # Pipeline
//!
//! 1. **Collect** — snapshot each source workspace via the backend.
//! 2. **Partition** — group changed paths into unique (single workspace) vs
//!    shared (multiple workspaces).
//! 3. **Resolve** — auto-merge shared paths via hash equality / diff3.
//! 4. **Drivers** — apply deterministic merge drivers (`regenerate`, `ours`,
//!    `theirs`) for configured path globs.
//!
//!    Drivers are conflict-resolution strategies, not rewrite hooks
//!    (bn-1du0):
//!    - **no driver fires on a unique path** — one workspace touched it, so
//!      there is nothing to arbitrate and its content is taken verbatim;
//!    - **`regenerate` additionally never fires on a shared path that
//!      diff3/AST merged cleanly** — it runs only as the resolution of a real
//!      textual conflict;
//!    - `ours` / `theirs` still override cleanly merged *shared* paths: they
//!      are explicit "do not merge this file, pick a side" declarations.
//!
//!    Regeneration is lossy: `cargo generate-lockfile` re-resolves every
//!    dependency to the newest compatible version, so firing it on a path
//!    that both sides already agreed on silently discards deliberate pins.
//!
//!    Every path a driver actually rewrote is reported: a `NOTE:` line on
//!    stderr and a [`DriverRewrite`] entry in [`BuildPhaseOutput`].
//! 5. **Build** — apply resolved changes to the epoch tree, produce a new
//!    git tree + commit.

#![allow(clippy::missing_errors_doc)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use glob::Pattern;
use maw_git::GitRepo as _;
use tempfile::Builder;

use crate::backend::WorkspaceBackend;
use crate::config::{ConfigError, ManifoldConfig, MergeConfig, MergeDriver, MergeDriverKind};
use crate::merge::build::{BuildError, ResolvedChange, build_merge_commit};
use crate::merge::collect::{
    CollectError, ReplayedSources, collect_snapshots, collect_snapshots_replayed,
};
use crate::merge::partition::{PartitionResult, PathEntry, partition_by_path};
use crate::merge::resolve::{ConflictReason, ConflictRecord, ResolveError, ResolveResult};
use crate::merge::types::{ChangeKind, FileChange, PatchSet};
use crate::merge_state::{MergePhase, MergeStateError, MergeStateFile};
use crate::model::types::{EpochId, GitOid, WorkspaceId};

// ---------------------------------------------------------------------------
// BuildPhaseOutput
// ---------------------------------------------------------------------------

/// Output of a successful BUILD phase.
#[derive(Clone, Debug)]
pub struct BuildPhaseOutput {
    /// The candidate commit OID produced by the merge engine.
    pub candidate: GitOid,
    /// Conflict records for paths that could not be auto-resolved.
    /// Empty if the merge was fully clean.
    pub conflicts: Vec<ConflictRecord>,
    /// Number of changes that were resolved and applied to the tree.
    pub resolved_count: usize,
    /// Number of unique paths (touched by only one workspace).
    pub unique_count: usize,
    /// Number of shared paths (touched by multiple workspaces).
    pub shared_count: usize,
    /// Paths that were resolved and applied to the candidate tree.
    ///
    /// Used by `update_default_workspace` to detect overlap with local
    /// uncommitted edits in the target workspace, preventing silent data
    /// loss during stash replay (see bn-43bc / bn-23zf).
    pub resolved_paths: Vec<PathBuf>,
    /// bn-1du0: paths whose merged content a deterministic merge driver
    /// replaced, in path order. Empty when no driver changed the outcome.
    ///
    /// Driver rewrites discard the textually merged content, so they are
    /// always reported rather than applied silently.
    pub driver_rewrites: Vec<DriverRewrite>,
    /// bn-39zu: pure-rewind detections — source changes that restore a path
    /// to a byte-identical older blob from the epoch's own first-parent
    /// history. Warn-only: never blocks the merge (see [`RewindWarning`]).
    pub rewind_warnings: Vec<RewindWarning>,
}

/// One path whose merged content a deterministic merge driver replaced.
///
/// Recorded only when the driver actually changed the merge outcome — a
/// driver whose output matches the textual resolution produces no entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverRewrite {
    /// Path (relative to repo root) the driver rewrote.
    pub path: PathBuf,
    /// Driver kind that fired (`regenerate`, `ours`, `theirs`).
    pub kind: MergeDriverKind,
    /// Command that produced the content (`regenerate` drivers only).
    pub command: Option<String>,
    /// Why the driver fired.
    pub reason: DriverRewriteReason,
}

impl DriverRewrite {
    /// Label shown to the user: the command for `regenerate` drivers, the
    /// driver kind otherwise.
    #[must_use]
    pub fn label(&self) -> String {
        self.command
            .clone()
            .unwrap_or_else(|| self.kind.to_string())
    }

    /// Verb describing what the driver did to the path.
    #[must_use]
    pub const fn verb(&self) -> &'static str {
        match self.kind {
            MergeDriverKind::Regenerate => "regenerated",
            MergeDriverKind::Ours | MergeDriverKind::Theirs => "rewrote",
        }
    }

    /// Human-readable one-line `NOTE:` describing this rewrite.
    #[must_use]
    pub fn note_line(&self) -> String {
        format!(
            "NOTE: merge driver '{}' {} {} ({})",
            self.label(),
            self.verb(),
            self.path.display(),
            self.reason.as_str()
        )
    }
}

/// Why a merge driver replaced the textually merged content for a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverRewriteReason {
    /// Textual resolution (diff3/AST) could not merge the path.
    TextualConflict,
    /// The path merged cleanly; the driver overrode it by configuration
    /// (`ours` / `theirs`).
    DriverOverride,
}

impl DriverRewriteReason {
    /// Short human-readable form used in `NOTE:` lines and JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TextualConflict => "textual conflict",
            Self::DriverOverride => "driver override",
        }
    }
}

impl fmt::Display for DriverRewriteReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// RewindWarning (bn-39zu)
// ---------------------------------------------------------------------------

/// A detected **pure rewind**: a source workspace's new content for `path`
/// is byte-identical to an older blob the same path already had.
///
/// The match comes from some earlier commit in the merge base's first-parent
/// history, even though the path's content at the merge base itself is
/// different.
///
/// This is the hardening called for by continuum field report bn-39zu: an
/// agent inside a workspace accidentally rewrote an append-only file back to
/// a stale copy and committed it; `maw ws merge` faithfully replayed the
/// rewind into trunk, silently deleting the appends made since. maw did
/// nothing wrong mechanically, but a merge that restores a path to
/// already-superseded content is almost always an accident, and the merge
/// engine is the last chokepoint that can catch it before it lands in trunk.
///
/// Warn-only: this never blocks a merge. It surfaces as a loud `WARNING:`
/// line in text output and as an entry in `MergeSuccessOutput.warnings[]` in
/// JSON output, so an orchestrator scraping either mode sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindWarning {
    /// The source workspace whose change is the rewind.
    pub workspace: WorkspaceId,
    /// The path being rewound.
    pub path: PathBuf,
    /// Hex OID of the ancestor commit whose blob for `path` matches the
    /// workspace's new content.
    pub ancestor_oid: String,
    /// How many first-parent commits behind the merge base `ancestor_oid`
    /// is. `1` means "the immediately preceding commit" — i.e. the source
    /// change reverts the *last* edit to this path, which is still flagged
    /// (a legitimate revert looks identical to an accidental one from here).
    pub commits_behind: usize,
}

impl RewindWarning {
    /// Render the loud, human-readable warning message (no `WARNING:`
    /// prefix — callers add whatever prefix suits their output mode).
    #[must_use]
    pub fn message(&self) -> String {
        let short = &self.ancestor_oid[..self.ancestor_oid.len().min(12)];
        let plural = if self.commits_behind == 1 { "" } else { "s" };
        format!(
            "{} rewinds {} to its content at {short} ({} commit{plural} behind the epoch). If this is unintentional, the workspace holds a stale copy.",
            self.workspace,
            self.path.display(),
            self.commits_behind,
        )
    }
}

// ---------------------------------------------------------------------------
// BuildPhaseError
// ---------------------------------------------------------------------------

/// Errors that can occur during the BUILD phase.
#[derive(Debug)]
pub enum BuildPhaseError {
    /// The merge-state file is not in the expected phase.
    WrongPhase {
        expected: MergePhase,
        actual: MergePhase,
    },
    /// Merge-state I/O or serialization error.
    State(MergeStateError),
    /// Repository config load/parse failure.
    Config(ConfigError),
    /// Workspace snapshot collection failed.
    Collect(CollectError),
    /// Path resolution (hash equality / diff3) failed.
    Resolve(ResolveError),
    /// Git tree/commit construction failed.
    Build(BuildError),
    /// Failed to read base file content from the epoch tree.
    ReadBase { path: PathBuf, detail: String },
    /// Merge driver error (invalid config, unsupported shape, or failed command).
    Driver(String),
    /// A source workspace carries a reserved synthetic workspace id
    /// (`epoch-delta`) while the merge needs to inject that synthetic side,
    /// so the two would be indistinguishable (bn-2l63).
    ReservedWorkspaceId(String),
}

impl fmt::Display for BuildPhaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongPhase { expected, actual } => {
                write!(
                    f,
                    "BUILD: merge-state in wrong phase (expected {expected}, got {actual})"
                )
            }
            Self::State(e) => write!(f, "BUILD: merge-state error: {e}"),
            Self::Config(e) => write!(f, "BUILD: config error: {e}"),
            Self::Collect(e) => write!(f, "BUILD: collect failed: {e}"),
            Self::Resolve(e) => write!(f, "BUILD: resolve failed: {e}"),
            Self::Build(e) => write!(f, "BUILD: build failed: {e}"),
            Self::ReadBase { path, detail } => {
                write!(
                    f,
                    "BUILD: failed to read base content for {}: {detail}",
                    path.display()
                )
            }
            Self::Driver(detail) => write!(f, "BUILD: merge driver failed: {detail}"),
            Self::ReservedWorkspaceId(name) => write!(
                f,
                "BUILD: source workspace '{name}' uses the reserved id of the synthetic \
                 epoch-delta side; this merge includes a stale workspace, so the two sides \
                 would be indistinguishable. Recreate the workspace under another name \
                 (e.g. `maw ws recover {name} --to <new-name>` after destroying it) and merge that"
            ),
        }
    }
}

impl std::error::Error for BuildPhaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(e) => Some(e),
            Self::Collect(e) => Some(e),
            Self::Resolve(e) => Some(e),
            Self::Build(e) => Some(e),
            _ => None,
        }
    }
}

impl From<MergeStateError> for BuildPhaseError {
    fn from(e: MergeStateError) -> Self {
        Self::State(e)
    }
}

impl From<ConfigError> for BuildPhaseError {
    fn from(e: ConfigError) -> Self {
        Self::Config(e)
    }
}

impl From<CollectError> for BuildPhaseError {
    fn from(e: CollectError) -> Self {
        Self::Collect(e)
    }
}

impl From<ResolveError> for BuildPhaseError {
    fn from(e: ResolveError) -> Self {
        Self::Resolve(e)
    }
}

impl From<BuildError> for BuildPhaseError {
    fn from(e: BuildError) -> Self {
        Self::Build(e)
    }
}

// ---------------------------------------------------------------------------
// run_build_phase
// ---------------------------------------------------------------------------

/// Execute the BUILD phase of the merge state machine.
///
/// Reads the merge-state file (which must be in `Prepare` phase), then
/// orchestrates the full merge pipeline:
///
/// 1. Advance merge-state to `Build` (fsync).
/// 2. Collect workspace snapshots via the backend.
/// 3. Partition changed paths (unique vs shared).
/// 4. Read base content from the epoch tree for shared paths.
/// 5. Resolve shared paths (hash equality, then diff3).
/// 6. Apply deterministic merge drivers (`regenerate` / `ours` / `theirs`).
/// 7. Build the candidate git tree + commit.
/// 8. Record the candidate OID in merge-state (fsync).
///
/// # Arguments
///
/// * `repo_root` — Path to the git repository root.
/// * `manifold_dir` — Path to the `.manifold/` directory.
/// * `backend` — Workspace backend for snapshot collection.
///
/// # Returns
///
/// A [`BuildPhaseOutput`] containing the candidate commit OID and any
/// unresolved conflicts.
///
/// # Errors
///
/// Returns [`BuildPhaseError`] if the merge-state is in the wrong phase,
/// any pipeline step fails, or the merge-state cannot be persisted.
pub fn run_build_phase<B: WorkspaceBackend>(
    repo_root: &Path,
    manifold_dir: &Path,
    backend: &B,
) -> Result<BuildPhaseOutput, BuildPhaseError> {
    run_build_phase_replayed(repo_root, manifold_dir, backend, &ReplayedSources::new())
}

/// [`run_build_phase`] for a preflight: the sources in `replayed` are merged
/// as they would be after `maw ws sync`, without moving them there.
///
/// # Errors
///
/// See [`run_build_phase`].
pub fn run_build_phase_replayed<B: WorkspaceBackend>(
    repo_root: &Path,
    manifold_dir: &Path,
    backend: &B,
    replayed: &ReplayedSources,
) -> Result<BuildPhaseOutput, BuildPhaseError> {
    // 1. Read and validate merge-state
    let state_path = MergeStateFile::default_path(manifold_dir);
    let mut state = MergeStateFile::read(&state_path)?;

    if state.phase != MergePhase::Prepare {
        return Err(BuildPhaseError::WrongPhase {
            expected: MergePhase::Prepare,
            actual: state.phase.clone(),
        });
    }

    // Load merge configuration (defaults if file missing).
    // bn-2dyz: same resolution as every other manifold-config reader
    // (canonical `<manifold_dir>/config.toml` + deprecated-location fallback).
    let config = ManifoldConfig::load_for_manifold_dir(repo_root, manifold_dir)?.config;

    // 2. Advance to BUILD (fsync — crash after this means recovery aborts)
    let now = now_secs();
    crate::fp!("FP_BUILD_BEFORE_WORKTREE_ADD")
        .map_err(|e| BuildPhaseError::Driver(e.to_string()))?;
    state.advance(MergePhase::Build, now)?;
    state.write_atomic(&state_path)?;
    crate::fp!("FP_BUILD_AFTER_WORKTREE_ADD")
        .map_err(|e| BuildPhaseError::Driver(e.to_string()))?;

    // Run the pipeline and capture the result. On error, the merge-state
    // stays in Build phase — recovery will abort it.
    crate::fp!("FP_BUILD_BEFORE_MERGE_COMPUTE")
        .map_err(|e| BuildPhaseError::Driver(e.to_string()))?;
    let output = run_pipeline(repo_root, backend, &state, &config.merge, replayed)?;
    crate::fp!("FP_BUILD_AFTER_MERGE_COMPUTE")
        .map_err(|e| BuildPhaseError::Driver(e.to_string()))?;

    // 8. Record candidate OID in merge-state (fsync)
    state.epoch_candidate = Some(output.candidate.clone());
    state.updated_at = now_secs();
    state.write_atomic(&state_path)?;

    Ok(output)
}

/// Execute the BUILD phase with explicit inputs (for testing).
///
/// Does not read or write merge-state. Runs the full pipeline on the
/// provided inputs and returns the result.
///
/// # Arguments
///
/// * `repo_root` — Path to the git repository root.
/// * `backend` — Workspace backend for snapshot collection.
/// * `epoch` — The epoch commit to use as the merge base.
/// * `sources` — Workspace IDs to merge.
pub fn run_build_phase_with_inputs<B: WorkspaceBackend>(
    repo_root: &Path,
    backend: &B,
    epoch: &EpochId,
    sources: &[WorkspaceId],
) -> Result<BuildPhaseOutput, BuildPhaseError> {
    // 1. Collect snapshots (enriched with FileId + blob OID)
    let patch_sets = collect_snapshots(repo_root, backend, sources)?;

    // bn-39zu: pure-rewind detection, before any synthetic patch sets exist
    // and using the true source workspaces for attribution.
    let rewind_warnings = detect_rewind_warnings(repo_root, epoch, &patch_sets);

    // 2. Partition
    let partition = partition_by_path(&patch_sets);
    let unique_count = partition.unique_count();
    let shared_count = partition.shared_count();

    // 3. Read base contents for shared paths
    let base_contents = read_base_contents(repo_root, epoch, &partition)?;

    // Merge settings used by resolve + deterministic drivers.
    let merge_config = MergeConfig::default();

    // Load .gitattributes at the merge base for merge-driver selection.
    let attrs = load_attrs_at_epoch(repo_root, epoch);

    // 4. Resolve shared paths via hash equality / diff3 / AST merge fallback
    let resolve_result =
        resolve_partition_for_build(&partition, &base_contents, &merge_config, Some(&attrs))?;

    // 5. Apply deterministic merge drivers
    let (resolved, conflicts, driver_rewrites) = apply_merge_drivers(
        repo_root,
        epoch,
        sources,
        &partition,
        &base_contents,
        resolve_result,
        &merge_config,
    )?;

    // 6. Build candidate commit
    let mut repo = open_gix_repo(repo_root)?;
    set_pending_attrs_from_resolved(&mut repo, &resolved);
    let resolved_paths: Vec<PathBuf> = resolved.iter().map(|c| c.path().clone()).collect();
    let modes = modes_from_partition(&partition);
    let candidate = build_merge_commit(&repo, epoch, sources, &resolved, &modes, None)?;

    Ok(BuildPhaseOutput {
        candidate,
        conflicts,
        resolved_count: resolved.len(),
        unique_count,
        shared_count,
        resolved_paths,
        driver_rewrites,
        rewind_warnings,
    })
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// If the resolved changes include a `.gitattributes` modification,
/// extract the new content and set it as the pending attrs override on
/// the repo. This ensures `write_blob_with_path` uses the INCOMING
/// `.gitattributes` instead of HEAD's stale version.
///
/// When the `lfs` feature is not compiled into maw-git,
/// `set_pending_gitattributes` doesn't exist and this is a no-op.
fn set_pending_attrs_from_resolved(repo: &mut maw_git::GixRepo, resolved: &[ResolvedChange]) {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for change in resolved {
        if let ResolvedChange::Upsert { path, content } = change {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == ".gitattributes" {
                let prefix = path
                    .parent()
                    .map(|p| {
                        let s = p.to_string_lossy().replace('\\', "/");
                        if s.is_empty() { s } else { format!("{s}/") }
                    })
                    .unwrap_or_default();
                entries.push((prefix, content.clone()));
            }
        }
    }
    if !entries.is_empty() {
        repo.set_pending_gitattributes(entries);
    }
}

/// Open a concrete `GixRepo` (needed when callers must call
/// `set_pending_gitattributes` before upcasting to the trait).
fn open_gix_repo(root: &Path) -> Result<maw_git::GixRepo, BuildPhaseError> {
    maw_git::GixRepo::open(root).map_err(|e| {
        BuildPhaseError::Build(BuildError::GitCommand {
            command: format!("open repo at {}", root.display()),
            stderr: e.to_string(),
            exit_code: None,
        })
    })
}

/// Build a `path -> git EntryMode` map from the partitioned patch sets.
///
/// bn-1tl6: `ResolvedChange` does not carry a mode, so the executable bit /
/// symlink mode captured by `collect.rs` into `FileChange.mode` (and threaded
/// into `PathEntry.mode` by `partition_by_path`) would be lost before
/// `build_merge_commit` constructs the tree. This recovers it out-of-band:
/// every non-deleted entry whose mode is known contributes a `path -> mode`
/// pair, which `build_merge_commit` then applies verbatim to the committed
/// tree.
///
/// Determinism on collision: a unique path has exactly one entry. A shared
/// path has its entries pre-sorted by workspace id (by `partition_by_path`);
/// we take the first entry's mode, a deterministic choice. Mode-only
/// disagreement between two workspaces on the same path is rare (it already
/// surfaces as a content conflict in the resolve step) and any deterministic
/// pick keeps the build reproducible. Deletions carry no meaningful new-side
/// mode and are skipped (the path is removed from the tree anyway).
fn modes_from_partition(partition: &PartitionResult) -> BTreeMap<PathBuf, maw_git::EntryMode> {
    let mut modes = BTreeMap::new();
    let mut record = |path: &Path, entry: &PathEntry| {
        if matches!(entry.kind, ChangeKind::Deleted) {
            return;
        }
        if let Some(m) = entry.mode {
            modes
                .entry(path.to_path_buf())
                .or_insert_with(|| maw_git::EntryMode::from(m));
        }
    };
    for (path, entry) in &partition.unique {
        record(path, entry);
    }
    for (path, entries) in &partition.shared {
        if let Some(first) = entries.first() {
            record(path, first);
        }
    }
    modes
}

// ---------------------------------------------------------------------------
// Internal: epoch-delta injection for stale workspaces
// ---------------------------------------------------------------------------

/// Compute the merge-base of a workspace epoch and the current epoch.
///
/// When an agent commits inside a workspace, the workspace HEAD advances
/// beyond the original creation epoch. `git merge-base` finds the fork point
/// (i.e., the epoch the workspace was originally created from).
///
/// Falls back to `ws_epoch` if merge-base fails or if the two OIDs are equal.
fn workspace_merge_base(repo_root: &Path, ws_epoch: &EpochId, current_epoch: &EpochId) -> EpochId {
    // Fast path: if they're already equal, no need to query gix.
    if ws_epoch.as_str() == current_epoch.as_str() {
        return current_epoch.clone();
    }
    let fallback = ws_epoch.clone();
    let Ok(repo) = maw_git::GixRepo::open(repo_root) else {
        return fallback;
    };
    let Ok(a) = ws_epoch.as_str().parse::<maw_git::GitOid>() else {
        return fallback;
    };
    let Ok(b) = current_epoch.as_str().parse::<maw_git::GitOid>() else {
        return fallback;
    };
    match repo.merge_base(a, b) {
        Ok(Some(base)) => EpochId::new(&base.to_string()).unwrap_or(fallback),
        _ => fallback,
    }
}

/// Compute the set of file paths that changed between two epoch commits.
///
/// Resolves each epoch commit to its tree OID via `read_commit`, then diffs
/// the two trees with gix `diff_trees`. Returns a set of relative paths.
fn epoch_delta_paths(
    repo_root: &Path,
    old_epoch: &EpochId,
    new_epoch: &EpochId,
) -> Result<BTreeSet<PathBuf>, BuildPhaseError> {
    let cmd_label = || format!("diff-tree {} {}", old_epoch.as_str(), new_epoch.as_str());
    let mk_err = |stderr: String| {
        BuildPhaseError::Build(BuildError::GitCommand {
            command: cmd_label(),
            stderr,
            exit_code: None,
        })
    };
    let repo = maw_git::GixRepo::open(repo_root).map_err(|e| mk_err(e.to_string()))?;
    let old_commit: maw_git::GitOid = old_epoch
        .as_str()
        .parse()
        .map_err(|e: maw_git::OidParseError| mk_err(e.to_string()))?;
    let new_commit: maw_git::GitOid = new_epoch
        .as_str()
        .parse()
        .map_err(|e: maw_git::OidParseError| mk_err(e.to_string()))?;
    let old_tree = repo
        .read_commit(old_commit)
        .map_err(|e| mk_err(e.to_string()))?
        .tree_oid;
    let new_tree = repo
        .read_commit(new_commit)
        .map_err(|e| mk_err(e.to_string()))?
        .tree_oid;
    let entries = repo
        .diff_trees(Some(old_tree), new_tree)
        .map_err(|e| mk_err(e.to_string()))?;
    let mut paths = BTreeSet::new();
    for entry in entries {
        paths.insert(PathBuf::from(entry.path));
    }
    Ok(paths)
}

/// Result of epoch-delta injection.
///
/// Contains the (possibly modified) `PatchSets` and any base-content overrides
/// needed for correct three-way merge resolution.
struct EpochDeltaResult {
    /// Base content overrides: for overlapping paths, the base content should
    /// be read from the stale workspace's base epoch (not the current epoch)
    /// so that diff3 sees the correct common ancestor.
    base_overrides: BTreeMap<PathBuf, Vec<u8>>,
}

/// Inject a synthetic epoch-delta [`PatchSet`] when stale workspaces are present.
///
/// For each workspace whose base epoch differs from `current_epoch`, computes
/// the set of files that changed in the epoch delta (between the workspace's
/// base epoch and the current epoch). Files that overlap with any workspace's
/// changes are added to a synthetic `PatchSet` with workspace ID `epoch-delta`.
///
/// This causes `partition_by_path` to classify those overlapping files as
/// "shared" (touched by 2+ sources), routing them through the normal diff3
/// conflict resolution instead of silently applying the workspace's version.
///
/// Also returns base-content overrides so that `read_base_contents` results
/// can be patched: for overlapping paths, the base must be the stale workspace's
/// base epoch version (the true common ancestor), not the current epoch version.
///
/// If no workspace is stale, this is a no-op.
fn inject_epoch_delta(
    repo_root: &Path,
    current_epoch: &EpochId,
    patch_sets: &mut Vec<PatchSet>,
) -> Result<EpochDeltaResult, BuildPhaseError> {
    // Collect all workspace-touched paths and find stale base epochs.
    //
    // NOTE: `ps.epoch` is the workspace HEAD from `status().base_epoch`, NOT
    // the original creation epoch. When an agent has committed inside the
    // workspace, HEAD advances beyond the creation epoch. To determine whether
    // a workspace is truly stale, we compute `merge-base(ps.epoch, current_epoch)`.
    // If the merge-base equals `current_epoch`, the workspace was created from
    // the current epoch (not stale). If it differs, the workspace is stale and
    // the merge-base is the actual creation epoch.
    let mut stale_base_epochs: BTreeSet<String> = BTreeSet::new();
    let mut all_ws_paths: BTreeSet<PathBuf> = BTreeSet::new();

    for ps in patch_sets.iter() {
        let creation_epoch = workspace_merge_base(repo_root, &ps.epoch, current_epoch);
        if creation_epoch.as_str() != current_epoch.as_str() {
            stale_base_epochs.insert(creation_epoch.as_str().to_owned());
        }
        for change in &ps.changes {
            all_ws_paths.insert(change.path.clone());
        }
    }

    // No stale workspaces → nothing to inject.
    if stale_base_epochs.is_empty() {
        return Ok(EpochDeltaResult {
            base_overrides: BTreeMap::new(),
        });
    }

    // bn-2l63: `epoch-delta` is reserved at creation time, but a legacy
    // workspace could still carry it. Injecting the synthetic side next to a
    // real source with the same id would make them indistinguishable in
    // partition/resolve, so refuse instead of guessing.
    if let Some(ps) = patch_sets
        .iter()
        .find(|ps| ps.workspace_id.is_epoch_delta())
    {
        return Err(BuildPhaseError::ReservedWorkspaceId(
            ps.workspace_id.as_str().to_owned(),
        ));
    }

    // Compute the union of epoch-delta paths across all distinct stale base epochs.
    // Also track the oldest stale base epoch for base-content overrides.
    let mut delta_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut oldest_base_epoch: Option<EpochId> = None;
    for base_hex in &stale_base_epochs {
        let base_epoch = EpochId::new(base_hex).map_err(|e| {
            BuildPhaseError::Build(BuildError::GitCommand {
                command: "parse stale base epoch".to_string(),
                stderr: e.to_string(),
                exit_code: None,
            })
        })?;
        let paths = epoch_delta_paths(repo_root, &base_epoch, current_epoch)?;
        delta_paths.extend(paths);
        // Track the oldest (first seen) base epoch for base overrides.
        // In practice there's usually just one stale base epoch.
        if oldest_base_epoch.is_none() {
            oldest_base_epoch = Some(base_epoch);
        }
    }

    // Intersect with workspace-touched paths — only overlapping files matter.
    let overlapping: BTreeSet<PathBuf> = delta_paths.intersection(&all_ws_paths).cloned().collect();

    if overlapping.is_empty() {
        return Ok(EpochDeltaResult {
            base_overrides: BTreeMap::new(),
        });
    }

    let oldest_base = oldest_base_epoch.expect("at least one stale epoch");

    // Build synthetic FileChange entries for each overlapping file.
    // Read the current epoch's version of each file (this is the epoch-delta side).
    let mut changes = Vec::with_capacity(overlapping.len());
    let mut base_overrides = BTreeMap::new();
    for path in &overlapping {
        match read_file_at_epoch(repo_root, current_epoch, path) {
            Ok(content) => {
                // File exists at current epoch — it was modified (or added).
                changes.push(FileChange::new(
                    path.clone(),
                    ChangeKind::Modified,
                    Some(content),
                ));
            }
            Err(ReadBaseError::NotFound) => {
                // File was deleted in the epoch delta — represent as deletion.
                changes.push(FileChange::new(path.clone(), ChangeKind::Deleted, None));
            }
            Err(ReadBaseError::GitError(detail)) => {
                return Err(BuildPhaseError::ReadBase {
                    path: path.clone(),
                    detail,
                });
            }
        }

        // Read the stale base epoch's version as the true common ancestor.
        match read_file_at_epoch(repo_root, &oldest_base, path) {
            Ok(content) => {
                base_overrides.insert(path.clone(), content);
            }
            Err(ReadBaseError::NotFound) => {
                // File didn't exist at the stale base — no override needed.
                // The file was added in the epoch delta AND by the workspace.
                // This will be an add/add conflict handled normally (no base).
            }
            Err(ReadBaseError::GitError(detail)) => {
                return Err(BuildPhaseError::ReadBase {
                    path: path.clone(),
                    detail,
                });
            }
        }
    }

    // Create the synthetic PatchSet and append it.
    let synthetic = PatchSet::new(WorkspaceId::epoch_delta(), current_epoch.clone(), changes);
    patch_sets.push(synthetic);

    Ok(EpochDeltaResult { base_overrides })
}

// ---------------------------------------------------------------------------
// Internal: pipeline execution
// ---------------------------------------------------------------------------

/// The core pipeline logic shared by both `run_build_phase` and
/// `run_build_phase_with_inputs`.
fn run_pipeline<B: WorkspaceBackend>(
    repo_root: &Path,
    backend: &B,
    state: &MergeStateFile,
    merge_config: &MergeConfig,
    replayed: &ReplayedSources,
) -> Result<BuildPhaseOutput, BuildPhaseError> {
    // Collect snapshots from all source workspaces (enriched with FileId + blob OID)
    let mut patch_sets = collect_snapshots_replayed(repo_root, backend, &state.sources, replayed)?;

    // bn-39zu: pure-rewind detection. Runs against the real source
    // PatchSets only — before the synthetic epoch-delta PatchSet (below) is
    // injected, so attribution always names a real workspace, and before
    // partition/resolve so it sees each source's own claimed content
    // independent of how conflicts get resolved.
    let rewind_warnings = detect_rewind_warnings(repo_root, &state.epoch_before, &patch_sets);

    // Inject a synthetic epoch-delta PatchSet for stale workspaces.
    // If any workspace's base epoch differs from the current epoch, files that
    // changed in the epoch delta AND overlap with workspace changes must go
    // through conflict resolution instead of being silently overwritten.
    let epoch_delta = inject_epoch_delta(repo_root, &state.epoch_before, &mut patch_sets)?;

    // Partition changed paths into unique vs shared
    let partition = partition_by_path(&patch_sets);
    let unique_count = partition.unique_count();
    let shared_count = partition.shared_count();

    // Read base (epoch) content for all shared paths
    let mut base_contents = read_base_contents(repo_root, &state.epoch_before, &partition)?;

    // Apply epoch-delta base overrides: for paths where the epoch-delta
    // synthetic PatchSet overlaps with a stale workspace, the base must be
    // the stale workspace's base epoch version (common ancestor), not the
    // current epoch version.
    for (path, content) in epoch_delta.base_overrides {
        base_contents.insert(path, content);
    }

    // Load .gitattributes at the merge base for merge-driver selection.
    let attrs = load_attrs_at_epoch(repo_root, &state.epoch_before);

    // Resolve shared paths via hash equality / diff3 / AST merge fallback
    let resolve_result =
        resolve_partition_for_build(&partition, &base_contents, merge_config, Some(&attrs))?;

    // Apply deterministic merge drivers
    let (resolved, conflicts, driver_rewrites) = apply_merge_drivers(
        repo_root,
        &state.epoch_before,
        &state.sources,
        &partition,
        &base_contents,
        resolve_result,
        merge_config,
    )?;

    // Build the candidate git tree + commit from resolved changes
    let mut repo = open_gix_repo(repo_root)?;
    set_pending_attrs_from_resolved(&mut repo, &resolved);
    let resolved_paths: Vec<PathBuf> = resolved.iter().map(|c| c.path().clone()).collect();
    let modes = modes_from_partition(&partition);
    let candidate = build_merge_commit(
        &repo,
        &state.epoch_before,
        &state.sources,
        &resolved,
        &modes,
        state.commit_message.as_deref(),
    )?;

    Ok(BuildPhaseOutput {
        candidate,
        conflicts,
        resolved_count: resolved.len(),
        unique_count,
        shared_count,
        resolved_paths,
        driver_rewrites,
        rewind_warnings,
    })
}

fn resolve_partition_for_build(
    partition: &PartitionResult,
    base_contents: &BTreeMap<PathBuf, Vec<u8>>,
    merge_config: &MergeConfig,
    attrs: Option<&maw_lfs::AttrsMatcher>,
) -> Result<ResolveResult, BuildPhaseError> {
    #[cfg(feature = "ast-merge")]
    {
        use crate::merge::resolve::resolve_partition_with_ast_and_attrs;
        let ast_config = crate::merge::ast_merge::AstMergeConfig::from_config(&merge_config.ast);
        resolve_partition_with_ast_and_attrs(partition, base_contents, &ast_config, attrs)
            .map_err(BuildPhaseError::from)
    }

    #[cfg(not(feature = "ast-merge"))]
    {
        use crate::merge::resolve::resolve_partition_with_attrs;
        let _ = merge_config;
        resolve_partition_with_attrs(partition, base_contents, attrs).map_err(BuildPhaseError::from)
    }
}

/// Load a `.gitattributes` matcher at the given epoch commit.
///
/// The matcher reflects the `.gitattributes` state *at the merge base*, which
/// is what git uses to decide merge drivers during `git merge`. If the merge
/// itself modifies `.gitattributes`, the incoming attrs are NOT applied to
/// this merge (matching git's semantics — you'd have to merge `.gitattributes`
/// first, then re-merge the other files).
///
/// Returns an empty matcher on any error — a failed attrs load should never
/// break a merge, just degrade to the default diff3 behavior.
fn load_attrs_at_epoch(repo_root: &Path, epoch: &EpochId) -> maw_lfs::AttrsMatcher {
    let repo = match maw_git::GixRepo::open(repo_root) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("load_attrs_at_epoch: failed to open repo: {e}");
            return maw_lfs::AttrsMatcher::empty();
        }
    };
    repo.load_gitattributes_at_commit(epoch.as_str())
        .unwrap_or_else(maw_lfs::AttrsMatcher::empty)
}

// ---------------------------------------------------------------------------
// Internal: deterministic merge drivers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CompiledDriver {
    index: usize,
    pattern: Pattern,
    driver: MergeDriver,
}

/// Result of the merge-driver pass: resolved changes, remaining conflicts,
/// and the paths a driver rewrote.
type DriverOutcome = (Vec<ResolvedChange>, Vec<ConflictRecord>, Vec<DriverRewrite>);

/// What a merge driver is allowed to do for one path (bn-1du0).
///
/// A merge driver is a *conflict-resolution strategy*, not a rewrite hook.
/// The scope encodes how much the textual resolution already achieved, which
/// decides how destructive a driver is allowed to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriverScope {
    /// Exactly one workspace touched the path. There is nothing to arbitrate,
    /// so no driver fires and the sole side's content is taken verbatim.
    Unique,
    /// Several workspaces touched the path and diff3/AST merged them cleanly.
    /// `ours` / `theirs` still apply (they are explicit "do not merge this
    /// file, pick a side" declarations); `regenerate` does not — the merged
    /// content is already correct and regenerating would discard it.
    SharedResolved,
    /// Several workspaces touched the path and textual resolution failed.
    /// Every driver kind may fire, as the conflict resolution.
    SharedConflict,
}

/// Apply deterministic merge drivers on top of the textual resolution.
///
/// bn-1du0: drivers fire only where there is something to arbitrate.
///
/// - **Unique paths never run a driver.** One workspace touched the path;
///   its content is taken verbatim. Previously `ours` replaced it with the
///   epoch version and `regenerate` rebuilt it from scratch — both silently
///   discarded the only side's work.
/// - **Cleanly merged shared paths never `regenerate`.** Regeneration is
///   lossy: `cargo generate-lockfile` re-resolves every dependency to the
///   newest compatible version, so firing it on a lockfile both sides already
///   agreed on silently drops deliberate pins.
/// - **Conflicting shared paths run the driver as the resolution.** This is
///   the case merge drivers exist for.
///
/// D/F clash paths (`ConflictReason::FileDirectory`) are excluded entirely:
/// resolving one with a driver would drop the directory side's files.
fn apply_merge_drivers(
    repo_root: &Path,
    epoch: &EpochId,
    sources: &[WorkspaceId],
    partition: &PartitionResult,
    base_contents: &BTreeMap<PathBuf, Vec<u8>>,
    resolve_result: ResolveResult,
    merge_config: &MergeConfig,
) -> Result<DriverOutcome, BuildPhaseError> {
    let effective_drivers = merge_config.effective_drivers();
    if effective_drivers.is_empty() {
        return Ok((
            resolve_result.resolved,
            resolve_result.conflicts,
            Vec::new(),
        ));
    }

    let mut compiled = Vec::with_capacity(effective_drivers.len());
    for (index, driver) in effective_drivers.into_iter().enumerate() {
        let pattern = Pattern::new(&driver.match_glob).map_err(|e| {
            BuildPhaseError::Driver(format!(
                "invalid merge driver glob '{}': {e}",
                driver.match_glob
            ))
        })?;
        compiled.push(CompiledDriver {
            index,
            pattern,
            driver,
        });
    }

    let mut resolved_by_path: BTreeMap<PathBuf, ResolvedChange> = BTreeMap::new();
    for change in resolve_result.resolved {
        resolved_by_path.insert(change.path().clone(), change);
    }
    let conflicts = resolve_result.conflicts;

    // Paths the textual resolution could NOT merge. This is the gate that lets
    // a destructive `regenerate` driver fire at all (bn-1du0).
    //
    // D/F clashes are excluded: their "conflict" is structural (a file on one
    // side, a directory on the other), and letting a driver resolve it would
    // publish the file side while silently dropping the directory side.
    let df_clash_paths = partition.df_clash_paths();
    let conflicted_paths: BTreeSet<PathBuf> = conflicts
        .iter()
        .filter(|c| !matches!(c.reason, ConflictReason::FileDirectory { .. }))
        .map(|c| c.path.clone())
        .collect();

    let mut ctx = DriverPass {
        resolved_by_path,
        conflicts,
        regenerate_by_driver: BTreeMap::new(),
        regenerate_conflicts: BTreeMap::new(),
        rewrites: BTreeMap::new(),
    };

    // Unique paths: exactly one workspace touched them, so there is nothing to
    // arbitrate. No driver fires — the sole side's content is taken verbatim.
    for (path, entry) in &partition.unique {
        if df_clash_paths.contains(path) {
            continue;
        }
        maybe_apply_driver(
            path,
            std::slice::from_ref(entry),
            base_contents,
            &compiled,
            DriverScope::Unique,
            &mut ctx,
        )?;
    }

    // Shared paths: `ours`/`theirs` always apply, `regenerate` only where
    // diff3/AST actually conflicted.
    for (path, entries) in &partition.shared {
        if df_clash_paths.contains(path) {
            continue;
        }
        let scope = if conflicted_paths.contains(path) {
            DriverScope::SharedConflict
        } else {
            DriverScope::SharedResolved
        };
        maybe_apply_driver(path, entries, base_contents, &compiled, scope, &mut ctx)?;
    }

    run_pending_regenerations(repo_root, epoch, sources, partition, &compiled, &mut ctx)?;

    let DriverPass {
        resolved_by_path,
        mut conflicts,
        rewrites,
        ..
    } = ctx;

    conflicts.sort_by(|a, b| a.path.cmp(&b.path));

    let rewrites: Vec<DriverRewrite> = rewrites.into_values().collect();
    report_driver_rewrites(&rewrites);

    Ok((
        resolved_by_path.into_values().collect(),
        conflicts,
        rewrites,
    ))
}

/// Run the `regenerate` commands queued by the per-path driver pass.
///
/// Builds a provisional candidate commit, checks it out into a temp worktree,
/// runs each driver command there, and folds the results back into `ctx`.
///
/// A driver whose command failed with `required = false` falls back to the
/// normal merge: the conflict record it displaced is restored, so the merge
/// reports the conflict instead of quietly publishing the base content.
fn run_pending_regenerations(
    repo_root: &Path,
    epoch: &EpochId,
    sources: &[WorkspaceId],
    partition: &PartitionResult,
    compiled: &[CompiledDriver],
    ctx: &mut DriverPass,
) -> Result<(), BuildPhaseError> {
    if ctx.regenerate_by_driver.is_empty() {
        return Ok(());
    }

    let provisional_resolved: Vec<ResolvedChange> =
        ctx.resolved_by_path.values().cloned().collect();
    let mut repo = open_gix_repo(repo_root)?;
    set_pending_attrs_from_resolved(&mut repo, &provisional_resolved);
    let provisional_modes = modes_from_partition(partition);
    let provisional_candidate = build_merge_commit(
        &repo,
        epoch,
        sources,
        &provisional_resolved,
        &provisional_modes,
        None,
    )?;

    let regenerated = run_regenerate_drivers(
        repo_root,
        &provisional_candidate,
        compiled,
        &ctx.regenerate_by_driver,
    )?;

    let regenerated_paths: BTreeSet<PathBuf> =
        regenerated.iter().map(|c| c.path().clone()).collect();

    for change in regenerated {
        let path = change.path().clone();
        let command = compiled
            .iter()
            .find(|d| {
                ctx.regenerate_by_driver
                    .get(&d.index)
                    .is_some_and(|paths| paths.contains(&path))
            })
            .and_then(|d| d.driver.command.clone());
        let previous = ctx.resolved_by_path.insert(path.clone(), change.clone());
        if previous.as_ref() != Some(&change) {
            ctx.rewrites.insert(
                path.clone(),
                DriverRewrite {
                    path,
                    kind: MergeDriverKind::Regenerate,
                    command,
                    reason: DriverRewriteReason::TextualConflict,
                },
            );
        }
    }

    // A non-required regenerate driver that failed falls back to normal merge.
    // Restore the conflict record it displaced — dropping it would publish the
    // base content and silently lose both sides (bn-1du0).
    let requested: Vec<PathBuf> = ctx
        .regenerate_by_driver
        .values()
        .flat_map(|paths| paths.iter().cloned())
        .collect();
    for path in requested {
        if regenerated_paths.contains(&path) {
            continue;
        }
        if let Some(record) = ctx.regenerate_conflicts.remove(&path) {
            ctx.conflicts.push(record);
        }
    }

    Ok(())
}

/// Mutable state threaded through the per-path driver pass.
struct DriverPass {
    resolved_by_path: BTreeMap<PathBuf, ResolvedChange>,
    conflicts: Vec<ConflictRecord>,
    regenerate_by_driver: BTreeMap<usize, BTreeSet<PathBuf>>,
    /// Conflict records displaced by a pending regenerate driver, keyed by
    /// path. Restored when the driver fails and `required = false`.
    regenerate_conflicts: BTreeMap<PathBuf, ConflictRecord>,
    /// Paths a driver actually changed, keyed by path for stable ordering.
    rewrites: BTreeMap<PathBuf, DriverRewrite>,
}

/// Print one `NOTE:` line per path a merge driver rewrote.
///
/// Driver rewrites discard textually merged content, so they are never
/// silent. Goes to stderr so `--format json` output stays parseable.
fn report_driver_rewrites(rewrites: &[DriverRewrite]) {
    for rewrite in rewrites {
        eprintln!("  {}", rewrite.note_line());
    }
}

fn maybe_apply_driver(
    path: &Path,
    entries: &[PathEntry],
    base_contents: &BTreeMap<PathBuf, Vec<u8>>,
    compiled: &[CompiledDriver],
    scope: DriverScope,
    ctx: &mut DriverPass,
) -> Result<(), BuildPhaseError> {
    let Some(driver) = select_driver(path, compiled) else {
        return Ok(());
    };

    // A misconfigured driver is an error even for paths it will not touch, so
    // validation runs before the scope gate.
    if driver.driver.kind == MergeDriverKind::Regenerate {
        let has_command = driver
            .driver
            .command
            .as_deref()
            .map(str::trim)
            .is_some_and(|cmd| !cmd.is_empty());
        if !has_command {
            return Err(BuildPhaseError::Driver(format!(
                "regenerate driver for '{}' must set a non-empty command",
                path.display()
            )));
        }
    }

    // bn-1du0: only one workspace touched this path, so there is nothing for a
    // driver to arbitrate. Applying one here would discard the only side's
    // work (`ours` reverts to the epoch version, `regenerate` rebuilds from
    // scratch) — exactly the silent data loss this gate exists to prevent.
    if scope == DriverScope::Unique {
        return Ok(());
    }

    let had_conflict = ctx.conflicts.iter().any(|c| c.path.as_path() == path);
    let reason = if had_conflict {
        DriverRewriteReason::TextualConflict
    } else {
        DriverRewriteReason::DriverOverride
    };

    match driver.driver.kind {
        MergeDriverKind::Ours => {
            let change = ours_change(path, base_contents.get(path));
            apply_direct_driver(
                path,
                change,
                MergeDriverKind::Ours,
                reason,
                had_conflict,
                ctx,
            );
        }
        MergeDriverKind::Theirs => {
            let change = theirs_change(path, entries)?;
            apply_direct_driver(
                path,
                change,
                MergeDriverKind::Theirs,
                reason,
                had_conflict,
                ctx,
            );
        }
        MergeDriverKind::Regenerate => {
            // bn-1du0: regeneration is lossy — it rebuilds the file from
            // scratch and drops whatever both sides agreed on. Only a real
            // textual conflict justifies throwing the merged content away.
            if scope != DriverScope::SharedConflict {
                return Ok(());
            }

            ctx.regenerate_by_driver
                .entry(driver.index)
                .or_default()
                .insert(path.to_path_buf());
            if let Some(record) = take_conflict_path(&mut ctx.conflicts, path) {
                ctx.regenerate_conflicts.insert(path.to_path_buf(), record);
            }
        }
    }

    Ok(())
}

/// Apply an `ours` / `theirs` driver result and record it if it changed the
/// merge outcome.
fn apply_direct_driver(
    path: &Path,
    change: ResolvedChange,
    kind: MergeDriverKind,
    reason: DriverRewriteReason,
    had_conflict: bool,
    ctx: &mut DriverPass,
) {
    let previous = ctx.resolved_by_path.insert(path.to_path_buf(), change);
    let changed = had_conflict || previous.as_ref() != ctx.resolved_by_path.get(path);
    if changed {
        ctx.rewrites.insert(
            path.to_path_buf(),
            DriverRewrite {
                path: path.to_path_buf(),
                kind,
                command: None,
                reason,
            },
        );
    }
    remove_conflict_path(&mut ctx.conflicts, path);
}

fn select_driver<'a>(path: &Path, compiled: &'a [CompiledDriver]) -> Option<&'a CompiledDriver> {
    compiled
        .iter()
        .find(|driver| driver.pattern.matches_path(path))
}

fn remove_conflict_path(conflicts: &mut Vec<ConflictRecord>, path: &Path) {
    conflicts.retain(|conflict| conflict.path.as_path() != path);
}

/// Remove the conflict record for `path` and return it, so a driver that
/// fails can put it back instead of publishing base content silently.
fn take_conflict_path(conflicts: &mut Vec<ConflictRecord>, path: &Path) -> Option<ConflictRecord> {
    let index = conflicts
        .iter()
        .position(|conflict| conflict.path.as_path() == path)?;
    Some(conflicts.remove(index))
}

fn ours_change(path: &Path, base: Option<&Vec<u8>>) -> ResolvedChange {
    base.map_or_else(
        || ResolvedChange::Delete {
            path: path.to_path_buf(),
        },
        |content| ResolvedChange::Upsert {
            path: path.to_path_buf(),
            content: content.clone(),
        },
    )
}

fn theirs_change(path: &Path, entries: &[PathEntry]) -> Result<ResolvedChange, BuildPhaseError> {
    if entries.len() != 1 {
        return Err(BuildPhaseError::Driver(format!(
            "theirs driver for '{}' requires exactly one workspace change (found {})",
            path.display(),
            entries.len()
        )));
    }

    let entry = &entries[0];
    if entry.is_deletion() {
        return Ok(ResolvedChange::Delete {
            path: path.to_path_buf(),
        });
    }

    let Some(content) = &entry.content else {
        return Err(BuildPhaseError::Driver(format!(
            "theirs driver for '{}' is missing file content from workspace {}",
            path.display(),
            entry.workspace_id.as_str()
        )));
    };

    Ok(ResolvedChange::Upsert {
        path: path.to_path_buf(),
        content: content.clone(),
    })
}

fn run_regenerate_drivers(
    repo_root: &Path,
    candidate: &GitOid,
    compiled: &[CompiledDriver],
    regenerate_by_driver: &BTreeMap<usize, BTreeSet<PathBuf>>,
) -> Result<Vec<ResolvedChange>, BuildPhaseError> {
    let tmp_dir = Builder::new()
        .prefix("maw-build-regenerate")
        .tempdir()
        .map_err(|e| BuildPhaseError::Driver(format!("failed to create temp dir: {e}")))?;
    let worktree_path = tmp_dir.path();

    create_temp_worktree(repo_root, candidate, worktree_path)?;

    let result = (|| -> Result<Vec<ResolvedChange>, BuildPhaseError> {
        let mut succeeded_indices: BTreeSet<usize> = BTreeSet::new();

        for (index, paths) in regenerate_by_driver {
            let Some(driver) = compiled.iter().find(|d| d.index == *index) else {
                return Err(BuildPhaseError::Driver(format!(
                    "internal error: missing compiled regenerate driver #{index}"
                )));
            };

            let Some(command) = driver
                .driver
                .command
                .as_deref()
                .map(str::trim)
                .filter(|cmd| !cmd.is_empty())
            else {
                return Err(BuildPhaseError::Driver(format!(
                    "regenerate driver '{}' has no command",
                    driver.driver.match_glob
                )));
            };

            let output = Command::new("sh")
                .args(["-c", command])
                .current_dir(worktree_path)
                .output()
                .map_err(|e| {
                    BuildPhaseError::Driver(format!(
                        "failed to spawn regenerate command `{command}`: {e}"
                    ))
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let touched = paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");

                if driver.driver.required {
                    return Err(BuildPhaseError::Driver(format!(
                        "regenerate command failed for [{}]: `{command}` (exit {:?}){}\n  To skip: set required = false on this merge driver",
                        touched,
                        output.status.code(),
                        if stderr.is_empty() {
                            String::new()
                        } else {
                            format!(": {stderr}")
                        }
                    )));
                }

                eprintln!(
                    "  WARNING: regenerate driver `{command}` failed for [{}] (exit {:?}), falling back to normal merge",
                    touched,
                    output.status.code(),
                );
                continue;
            }

            succeeded_indices.insert(*index);
        }

        let mut regenerated = Vec::new();
        for (index, paths) in regenerate_by_driver {
            if !succeeded_indices.contains(index) {
                continue;
            }
            for path in paths {
                let full = worktree_path.join(path);
                if full.is_file() {
                    let content = fs::read(&full).map_err(|e| {
                        BuildPhaseError::Driver(format!(
                            "failed to read regenerated file '{}': {e}",
                            path.display()
                        ))
                    })?;
                    regenerated.push(ResolvedChange::Upsert {
                        path: path.clone(),
                        content,
                    });
                } else {
                    regenerated.push(ResolvedChange::Delete { path: path.clone() });
                }
            }
        }

        regenerated.sort_by(|a, b| a.path().cmp(b.path()));
        Ok(regenerated)
    })();

    let cleanup_result = remove_temp_worktree(repo_root, worktree_path);

    match (result, cleanup_result) {
        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
        (Ok(changes), Ok(())) => Ok(changes),
    }
}

/// Build a worktree admin-dir name from the tempdir path's basename.
///
/// `worktree_add` rejects names containing `/`, so we use the final path
/// component (which `tempfile::Builder` already makes unique via random
/// suffix). Falls back to a generic name when the path has no basename.
fn temp_worktree_admin_name(worktree_path: &Path) -> String {
    worktree_path
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(
            || "maw-build-regenerate".to_owned(),
            std::borrow::ToOwned::to_owned,
        )
}

fn create_temp_worktree(
    repo_root: &Path,
    candidate: &GitOid,
    worktree_path: &Path,
) -> Result<(), BuildPhaseError> {
    let repo = maw_git::GixRepo::open(repo_root)
        .map_err(|e| BuildPhaseError::Driver(format!("open repo: {e}")))?;
    let name = temp_worktree_admin_name(worktree_path);
    let admin_dir = repo.common_dir().join("worktrees").join(&name);
    if admin_dir.exists() {
        let _ = std::fs::remove_dir_all(&admin_dir);
    }
    let target: maw_git::GitOid =
        candidate
            .as_str()
            .parse()
            .map_err(|e: maw_git::OidParseError| {
                BuildPhaseError::Driver(format!("parse candidate oid: {e}"))
            })?;
    repo.worktree_add(&name, target, worktree_path)
        .map_err(|e| {
            BuildPhaseError::Driver(format!(
                "git worktree add for regenerate driver failed: {e}"
            ))
        })?;

    Ok(())
}

fn remove_temp_worktree(repo_root: &Path, worktree_path: &Path) -> Result<(), BuildPhaseError> {
    let repo = maw_git::GixRepo::open(repo_root)
        .map_err(|e| BuildPhaseError::Driver(format!("open repo: {e}")))?;
    let name = temp_worktree_admin_name(worktree_path);
    let admin_dir = repo.common_dir().join("worktrees").join(&name);
    if !admin_dir.exists() {
        return Ok(());
    }
    repo.worktree_remove(&name).map_err(|e| {
        BuildPhaseError::Driver(format!(
            "git worktree remove for regenerate driver failed: {e}"
        ))
    })?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Internal: read base contents from epoch tree
// ---------------------------------------------------------------------------

/// Read file contents from the epoch tree for all touched paths.
///
/// For each path that appears in either `partition.unique` or
/// `partition.shared`, reads file content from the epoch commit via
/// `git show <epoch>:<path>`. Paths that don't exist at the epoch are omitted
/// from the result.
fn read_base_contents(
    repo_root: &Path,
    epoch: &EpochId,
    partition: &PartitionResult,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, BuildPhaseError> {
    let mut base_contents = BTreeMap::new();

    let touched_paths = partition
        .unique
        .iter()
        .map(|(path, _)| path)
        .chain(partition.shared.iter().map(|(path, _)| path));

    for path in touched_paths {
        match read_file_at_epoch(repo_root, epoch, path) {
            Ok(content) => {
                base_contents.insert(path.clone(), content);
            }
            Err(ReadBaseError::NotFound) => {
                // Path doesn't exist at epoch — it's a new file.
            }
            Err(ReadBaseError::GitError(detail)) => {
                return Err(BuildPhaseError::ReadBase {
                    path: path.clone(),
                    detail,
                });
            }
        }
    }

    Ok(base_contents)
}

#[derive(Debug)]
enum ReadBaseError {
    /// File doesn't exist at the epoch commit.
    NotFound,
    /// Git command failed.
    GitError(String),
}

/// Read a single file's content from the epoch commit.
///
/// Resolves the path inside the epoch's tree via gix `read_file_at_commit`.
/// Returns [`ReadBaseError::NotFound`] when the path is missing from the
/// tree, matching the prior `git show <epoch>:<path>` semantics.
fn read_file_at_epoch(
    repo_root: &Path,
    epoch: &EpochId,
    path: &Path,
) -> Result<Vec<u8>, ReadBaseError> {
    let repo = maw_git::GixRepo::open(repo_root)
        .map_err(|e| ReadBaseError::GitError(format!("open repo: {e}")))?;
    match repo.read_file_at_commit(epoch.as_str(), path) {
        Ok(Some(content)) => Ok(content),
        Ok(None) => Err(ReadBaseError::NotFound),
        Err(e) => Err(ReadBaseError::GitError(format!(
            "read {}:{}: {e}",
            epoch.as_str(),
            path.display()
        ))),
    }
}

// ---------------------------------------------------------------------------
// Internal: pure-rewind detection (bn-39zu)
// ---------------------------------------------------------------------------

/// The most first-parent commits behind the merge base the ancestor scan
/// will look. Bounds the cost of a merge that touches many long-unmodified
/// paths; a rewind past this depth is not flagged.
const REWIND_MAX_ANCESTOR_WALK: usize = 100;

/// One path whose new blob still needs to be checked against the ancestor
/// walk (see [`detect_rewind_warnings`]).
struct RewindCandidate<'a> {
    workspace: &'a WorkspaceId,
    path: &'a Path,
    blob: maw_git::GitOid,
}

/// Detect pure-rewind changes across a set of source `PatchSet`s (bn-39zu).
///
/// For every non-deletion change whose new blob (S) differs from the blob
/// that path has at `epoch_before` (B) — i.e. a real change, `S != B` —
/// walks `epoch_before`'s first-parent history (capped at
/// [`REWIND_MAX_ANCESTOR_WALK`] commits) looking for the closest ancestor
/// commit whose blob for that path is `S`. A match means the workspace's
/// "new" content is actually old content the path already held before it
/// was changed away from — almost always a stale in-workspace copy, not
/// intentional new work.
///
/// Paths that don't exist at `epoch_before` (genuinely new files) and
/// deletions are skipped — there is no `B` to compare against, and a
/// deletion is not a rewind (per the bone's spec: only exact-match to an
/// older blob counts). Changes whose blob OID was not captured at collect
/// time (`change.blob.is_none()`, e.g. a git-object-store failure) are also
/// skipped — this guard is advisory and best-effort, never worth blocking
/// or content-hashing to recover.
///
/// Never fails the merge: any git-read error degrades to "no warning" for
/// that path rather than propagating, since this guard is advisory.
///
/// # Performance
///
/// Detection is OID-only throughout — every comparison is a 20-byte blob
/// OID equality check via [`GitRepo::blob_oid_at_commit`], which resolves
/// only tree objects and never reads blob content. No file bytes are ever
/// loaded, so cost is independent of file size (the previous approach,
/// which compared bytes via `read_file_at_commit`, would re-read a large
/// append-only log's full content at every ancestor commit it scanned).
///
/// The scan only runs for paths a source actually changed (never the whole
/// tree). The first-parent ancestor chain is walked once and shared across
/// every candidate path (walking commit-major, not path-major): at each
/// ancestor commit, every path still without a match is checked once, and
/// matched paths drop out of the candidate set immediately, so the walk
/// also stops the moment nothing is left to check — an ordinary merge with
/// no rewinds costs at most `REWIND_MAX_ANCESTOR_WALK` commit steps, each
/// doing one cheap tree lookup per still-unresolved path.
fn detect_rewind_warnings(
    repo_root: &Path,
    epoch_before: &EpochId,
    patch_sets: &[PatchSet],
) -> Vec<RewindWarning> {
    let Ok(repo) = maw_git::GixRepo::open(repo_root) else {
        return Vec::new();
    };
    let Ok(epoch_oid) = epoch_before.as_str().parse::<maw_git::GitOid>() else {
        return Vec::new();
    };

    // Build the candidate set: one entry per non-deletion change whose new
    // blob OID differs from the path's blob OID at the merge base. Every
    // comparison here is OID-only (bn-39zu spec: "cheap OID comparisons
    // only — no content diffing for detection").
    let mut remaining: Vec<RewindCandidate<'_>> = Vec::new();
    for ps in patch_sets {
        for change in &ps.changes {
            if matches!(change.kind, ChangeKind::Deleted) {
                continue;
            }
            let Some(new_blob) = change.blob.as_ref().and_then(|b| b.as_str().parse().ok()) else {
                // No blob OID captured at collect time — skip (best-effort).
                continue;
            };
            let epoch_blob = repo
                .blob_oid_at_commit(epoch_oid, &change.path)
                .ok()
                .flatten();
            if epoch_blob == Some(new_blob) {
                // Identical to the epoch tip already — not a change at all.
                continue;
            }
            remaining.push(RewindCandidate {
                workspace: &ps.workspace_id,
                path: &change.path,
                blob: new_blob,
            });
        }
    }

    if remaining.is_empty() {
        return Vec::new();
    }

    let mut warnings = Vec::new();
    let mut current = epoch_oid;
    for commits_behind in 1..=REWIND_MAX_ANCESTOR_WALK {
        if remaining.is_empty() {
            break;
        }
        let Ok(info) = repo.read_commit(current) else {
            break;
        };
        let Some(parent) = info.parents.first().copied() else {
            break;
        };

        let mut still_remaining = Vec::with_capacity(remaining.len());
        for cand in remaining {
            match repo.blob_oid_at_commit(parent, cand.path) {
                Ok(Some(blob)) if blob == cand.blob => {
                    warnings.push(RewindWarning {
                        workspace: cand.workspace.clone(),
                        path: cand.path.to_path_buf(),
                        ancestor_oid: parent.to_string(),
                        commits_behind,
                    });
                }
                _ => still_remaining.push(cand),
            }
        }
        remaining = still_remaining;
        current = parent;
    }

    warnings
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::all, clippy::pedantic, clippy::nursery)]
mod tests {
    use super::*;
    use crate::backend::{SnapshotResult, WorkspaceStatus};
    use crate::merge_state::{
        CasLanding, JournalRecovery, clear_merge_journal, decide_journal_recovery,
    };
    use crate::model::types::WorkspaceInfo;
    use std::fs;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    // -----------------------------------------------------------------------
    // Test git helpers
    // -----------------------------------------------------------------------

    fn run_git(root: &Path, args: &[&str]) -> String {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("operation should succeed");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Create a test git repo with initial epoch commit.
    /// Returns (`TempDir`, `epoch_oid`).
    /// Epoch tree contains: README.md, lib.rs, src/main.rs.
    fn setup_epoch_repo() -> (TempDir, EpochId) {
        let dir = TempDir::new().expect("operation should succeed");
        let root = dir.path();

        run_git(root, &["init"]);
        run_git(root, &["config", "user.name", "Test"]);
        run_git(root, &["config", "user.email", "test@test.com"]);
        run_git(root, &["config", "commit.gpgsign", "false"]);

        fs::write(root.join("README.md"), "# Test Project\n").expect("operation should succeed");
        fs::write(root.join("lib.rs"), "pub fn lib() {}\n").expect("operation should succeed");
        fs::create_dir_all(root.join("src")).expect("operation should succeed");
        fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("operation should succeed");

        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "epoch: initial"]);

        let hex = run_git(root, &["rev-parse", "HEAD"]);
        let epoch = EpochId::new(&hex).expect("operation should succeed");
        run_git(
            root,
            &["update-ref", "refs/manifold/epoch/current", epoch.as_str()],
        );

        (dir, epoch)
    }

    /// Create a merge-state in PREPARE phase and write it.
    fn write_prepare_state(
        manifold_dir: &Path,
        sources: &[WorkspaceId],
        epoch: &EpochId,
    ) -> PathBuf {
        fs::create_dir_all(manifold_dir).expect("operation should succeed");
        let mut state = MergeStateFile::new(sources.to_vec(), epoch.clone(), 1000);
        for ws in sources {
            state.frozen_heads.insert(ws.clone(), epoch.oid().clone());
        }
        let state_path = MergeStateFile::default_path(manifold_dir);
        state
            .write_atomic(&state_path)
            .expect("operation should succeed");
        state_path
    }

    // -----------------------------------------------------------------------
    // Mock backend
    // -----------------------------------------------------------------------

    /// A mock workspace backend that returns pre-configured snapshots.
    /// Files must actually exist on disk at the workspace path for
    /// `collect_one` to read their content.
    struct MockBackend {
        snapshots: BTreeMap<String, SnapshotResult>,
        statuses: BTreeMap<String, WorkspaceStatus>,
        paths: BTreeMap<String, PathBuf>,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                snapshots: BTreeMap::new(),
                statuses: BTreeMap::new(),
                paths: BTreeMap::new(),
            }
        }

        /// Register a workspace with a snapshot and status.
        /// The caller must create the workspace directory and populate
        /// files before calling `collect_snapshots`.
        fn add_workspace(
            &mut self,
            name: &str,
            epoch: EpochId,
            snapshot: SnapshotResult,
            ws_path: PathBuf,
        ) {
            self.snapshots.insert(name.to_owned(), snapshot);
            self.statuses.insert(
                name.to_owned(),
                WorkspaceStatus::new(epoch.into(), vec![], false),
            );
            self.paths.insert(name.to_owned(), ws_path);
        }
    }

    #[derive(Debug)]
    struct MockError(String);

    impl fmt::Display for MockError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "mock: {}", self.0)
        }
    }

    impl std::error::Error for MockError {}

    impl WorkspaceBackend for MockBackend {
        type Error = MockError;

        fn create(
            &self,
            _name: &WorkspaceId,
            _epoch: &EpochId,
        ) -> Result<WorkspaceInfo, Self::Error> {
            Err(MockError("not implemented".into()))
        }

        fn destroy(&self, _name: &WorkspaceId) -> Result<(), Self::Error> {
            Err(MockError("not implemented".into()))
        }

        fn list(&self) -> Result<Vec<WorkspaceInfo>, Self::Error> {
            Ok(vec![])
        }

        fn status(&self, name: &WorkspaceId) -> Result<WorkspaceStatus, Self::Error> {
            self.statuses
                .get(name.as_str())
                .cloned()
                .ok_or_else(|| MockError(format!("workspace {name} not found")))
        }

        fn snapshot(&self, name: &WorkspaceId) -> Result<SnapshotResult, Self::Error> {
            self.snapshots
                .get(name.as_str())
                .cloned()
                .ok_or_else(|| MockError(format!("workspace {name} not found")))
        }

        fn workspace_path(&self, name: &WorkspaceId) -> PathBuf {
            self.paths
                .get(name.as_str())
                .cloned()
                .unwrap_or_else(|| PathBuf::from(format!("/tmp/ws/{name}")))
        }

        fn exists(&self, name: &WorkspaceId) -> bool {
            self.snapshots.contains_key(name.as_str())
        }
    }

    /// Create the workspace directory and isolate it from the outer test repo.
    ///
    /// The test repos created by [`setup_repo`] put their workspaces under
    /// `<root>/ws/<name>/`, which is a subdirectory of the outer git repo.
    /// Without isolation, `git rev-parse HEAD` inside the workspace walks up
    /// and finds the OUTER repo's HEAD — which `collect_one` then interprets
    /// as "the workspace has committed changes", causing it to read file
    /// content from `HEAD:<path>` in the outer repo instead of from the
    /// workspace's working tree.
    ///
    /// Dropping an empty `git init` inside the workspace path stops the
    /// upward discovery: `HEAD` becomes unborn, `rev-parse HEAD` fails,
    /// and the collect path correctly falls through to reading the
    /// working-tree bytes we wrote.
    fn isolate_ws_dir(ws_path: &Path) {
        fs::create_dir_all(ws_path).expect("operation should succeed");
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(ws_path)
            .output()
            .expect("git init for ws isolation");
    }

    /// Helper: create a workspace directory with files and return the
    /// appropriate `SnapshotResult`.
    fn make_workspace_with_added_file(
        base: &Path,
        ws_name: &str,
        file_name: &str,
        content: &[u8],
    ) -> (PathBuf, SnapshotResult) {
        let ws_path = base.join(format!("ws/{ws_name}"));
        isolate_ws_dir(&ws_path);
        let full_path = ws_path.join(file_name);
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).expect("operation should succeed");
        }
        fs::write(&full_path, content).expect("operation should succeed");
        let snapshot = SnapshotResult::new(
            vec![PathBuf::from(file_name)], // added
            vec![],                         // modified
            vec![],                         // deleted
        );
        (ws_path, snapshot)
    }

    /// Helper: create a workspace directory with a modified file.
    fn make_workspace_with_modified_file(
        base: &Path,
        ws_name: &str,
        file_name: &str,
        content: &[u8],
    ) -> (PathBuf, SnapshotResult) {
        let ws_path = base.join(format!("ws/{ws_name}"));
        isolate_ws_dir(&ws_path);
        let full_path = ws_path.join(file_name);
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).expect("operation should succeed");
        }
        fs::write(&full_path, content).expect("operation should succeed");
        let snapshot = SnapshotResult::new(
            vec![],                         // added
            vec![PathBuf::from(file_name)], // modified
            vec![],                         // deleted
        );
        (ws_path, snapshot)
    }

    /// Helper: create a workspace directory for a deletion.
    fn make_workspace_with_deleted_file(
        base: &Path,
        ws_name: &str,
        file_name: &str,
    ) -> (PathBuf, SnapshotResult) {
        let ws_path = base.join(format!("ws/{ws_name}"));
        isolate_ws_dir(&ws_path);
        let snapshot = SnapshotResult::new(
            vec![],                         // added
            vec![],                         // modified
            vec![PathBuf::from(file_name)], // deleted
        );
        (ws_path, snapshot)
    }

    fn write_merge_config(manifold_dir: &Path, contents: &str) {
        fs::create_dir_all(manifold_dir).expect("operation should succeed");
        fs::write(manifold_dir.join("config.toml"), contents).expect("operation should succeed");
    }

    fn commit_epoch_file(root: &Path, rel_path: &str, content: &str, message: &str) -> EpochId {
        let full = root.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("operation should succeed");
        }
        fs::write(&full, content).expect("operation should succeed");
        run_git(root, &["add", rel_path]);
        run_git(root, &["commit", "-m", message]);
        let hex = run_git(root, &["rev-parse", "HEAD"]);
        let epoch = EpochId::new(&hex).expect("operation should succeed");
        run_git(
            root,
            &["update-ref", "refs/manifold/epoch/current", epoch.as_str()],
        );
        epoch
    }

    // -----------------------------------------------------------------------
    // read_file_at_epoch tests
    // -----------------------------------------------------------------------

    #[test]
    fn read_file_at_epoch_returns_content() {
        let (dir, epoch) = setup_epoch_repo();
        let content = read_file_at_epoch(dir.path(), &epoch, Path::new("README.md"))
            .expect("operation should succeed");
        assert_eq!(content, b"# Test Project\n");
    }

    #[test]
    fn read_file_at_epoch_returns_not_found_for_missing_path() {
        let (dir, epoch) = setup_epoch_repo();
        let result = read_file_at_epoch(dir.path(), &epoch, Path::new("nonexistent.txt"));
        assert!(matches!(result, Err(ReadBaseError::NotFound)));
    }

    #[test]
    fn read_file_at_epoch_nested_path() {
        let (dir, epoch) = setup_epoch_repo();
        let content = read_file_at_epoch(dir.path(), &epoch, Path::new("src/main.rs"))
            .expect("operation should succeed");
        assert_eq!(content, b"fn main() {}\n");
    }

    // -----------------------------------------------------------------------
    // read_base_contents tests
    // -----------------------------------------------------------------------

    #[test]
    fn read_base_contents_returns_shared_paths() {
        let (dir, epoch) = setup_epoch_repo();

        // Create patch sets where both workspaces modify README.md
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");

        use crate::merge::types::{ChangeKind, FileChange, PatchSet};

        let patch_sets = vec![
            PatchSet::new(
                ws_a,
                epoch.clone(),
                vec![FileChange::new(
                    PathBuf::from("README.md"),
                    ChangeKind::Modified,
                    Some(b"# Modified by A\n".to_vec()),
                )],
            ),
            PatchSet::new(
                ws_b,
                epoch.clone(),
                vec![FileChange::new(
                    PathBuf::from("README.md"),
                    ChangeKind::Modified,
                    Some(b"# Modified by B\n".to_vec()),
                )],
            ),
        ];

        let partition = partition_by_path(&patch_sets);
        assert_eq!(partition.shared_count(), 1);

        let base =
            read_base_contents(dir.path(), &epoch, &partition).expect("operation should succeed");
        assert_eq!(base.len(), 1);
        assert_eq!(base[&PathBuf::from("README.md")], b"# Test Project\n");
    }

    #[test]
    fn read_base_contents_omits_new_files() {
        let (dir, epoch) = setup_epoch_repo();

        use crate::merge::types::{ChangeKind, FileChange, PatchSet};
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");

        let patch_sets = vec![
            PatchSet::new(
                ws_a,
                epoch.clone(),
                vec![FileChange::new(
                    PathBuf::from("new_file.txt"),
                    ChangeKind::Added,
                    Some(b"from A\n".to_vec()),
                )],
            ),
            PatchSet::new(
                ws_b,
                epoch.clone(),
                vec![FileChange::new(
                    PathBuf::from("new_file.txt"),
                    ChangeKind::Added,
                    Some(b"from B\n".to_vec()),
                )],
            ),
        ];

        let partition = partition_by_path(&patch_sets);
        assert_eq!(partition.shared_count(), 1);

        let base =
            read_base_contents(dir.path(), &epoch, &partition).expect("operation should succeed");
        assert!(base.is_empty(), "new files not in epoch should be omitted");
    }

    // -----------------------------------------------------------------------
    // run_build_phase tests
    // -----------------------------------------------------------------------

    #[test]
    fn build_phase_wrong_state_rejected() {
        let dir = TempDir::new().expect("operation should succeed");
        let manifold_dir = dir.path().join(".manifold");
        fs::create_dir_all(&manifold_dir).expect("operation should succeed");

        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        let epoch = EpochId::new(&"a".repeat(40)).expect("operation should succeed");

        let mut state = MergeStateFile::new(vec![ws], epoch, 1000);
        state
            .advance(MergePhase::Build, 1001)
            .expect("operation should succeed");
        let state_path = MergeStateFile::default_path(&manifold_dir);
        state
            .write_atomic(&state_path)
            .expect("operation should succeed");

        let backend = MockBackend::new();
        let result = run_build_phase(dir.path(), &manifold_dir, &backend);
        assert!(matches!(
            result,
            Err(BuildPhaseError::WrongPhase {
                expected: MergePhase::Prepare,
                actual: MergePhase::Build,
            })
        ));
    }

    #[test]
    fn build_phase_merge_state_not_found() {
        let dir = TempDir::new().expect("operation should succeed");
        let manifold_dir = dir.path().join(".manifold");
        fs::create_dir_all(&manifold_dir).expect("operation should succeed");

        let backend = MockBackend::new();
        let result = run_build_phase(dir.path(), &manifold_dir, &backend);
        assert!(matches!(result, Err(BuildPhaseError::State(_))));
    }

    #[test]
    fn build_phase_advances_state_and_records_candidate() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        let state_path = write_prepare_state(&manifold_dir, &[ws], &epoch);

        // Empty workspace — no changes
        let ws_path = dir.path().join("ws/ws-1");
        fs::create_dir_all(&ws_path).expect("operation should succeed");
        let mut backend = MockBackend::new();
        backend.add_workspace(
            "ws-1",
            epoch,
            SnapshotResult::new(vec![], vec![], vec![]),
            ws_path,
        );

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        // Merge-state advanced to Build with candidate OID recorded
        let final_state = MergeStateFile::read(&state_path).expect("operation should succeed");
        assert_eq!(final_state.phase, MergePhase::Build);
        assert_eq!(final_state.epoch_candidate, Some(output.candidate));
    }

    #[test]
    fn build_phase_crash_recovery_aborts_without_moving_refs() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        let state_path = write_prepare_state(&manifold_dir, &[ws], &epoch);

        let (ws_path, snapshot) = make_workspace_with_added_file(
            dir.path(),
            "ws-1",
            "feature.rs",
            b"pub fn feature() {}\n",
        );
        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch, snapshot, ws_path.clone());

        let head_before = run_git(dir.path(), &["rev-parse", "HEAD"]);
        let epoch_before = run_git(dir.path(), &["rev-parse", "refs/manifold/epoch/current"]);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        // Production recovery (bn-1fcox): decide over the journal's phase
        // (no ref landing to observe pre-COMMIT), then clear it.
        let phase = MergeStateFile::read(&state_path)
            .expect("operation should succeed")
            .phase;
        assert_eq!(
            decide_journal_recovery(&phase, CasLanding::Unknown),
            JournalRecovery::ClearPreCommit {
                phase: MergePhase::Build
            }
        );
        clear_merge_journal(&manifold_dir).expect("operation should succeed");
        assert!(!state_path.exists());

        let head_after = run_git(dir.path(), &["rev-parse", "HEAD"]);
        let epoch_after = run_git(dir.path(), &["rev-parse", "refs/manifold/epoch/current"]);
        assert_eq!(head_after, head_before, "BUILD recovery must not move HEAD");
        assert_eq!(
            epoch_after, epoch_before,
            "BUILD recovery must not move epoch ref"
        );

        // Candidate object may exist as an orphan, which is safe.
        run_git(
            dir.path(),
            &[
                "cat-file",
                "-e",
                &format!("{}^{{commit}}", output.candidate.as_str()),
            ],
        );

        assert_eq!(
            fs::read_to_string(ws_path.join("feature.rs")).expect("operation should succeed"),
            "pub fn feature() {}\n"
        );

        run_git(dir.path(), &["fsck", "--no-progress"]);
    }

    #[test]
    fn build_phase_no_changes_produces_valid_commit() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws], &epoch);

        let ws_path = dir.path().join("ws/ws-1");
        fs::create_dir_all(&ws_path).expect("operation should succeed");
        let mut backend = MockBackend::new();
        backend.add_workspace(
            "ws-1",
            epoch,
            SnapshotResult::new(vec![], vec![], vec![]),
            ws_path,
        );

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        assert!(!output.candidate.as_str().is_empty());
        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 0);
        assert_eq!(output.unique_count, 0);
        assert_eq!(output.shared_count, 0);
    }

    #[test]
    fn build_phase_adds_new_file() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws], &epoch);

        let (ws_path, snapshot) = make_workspace_with_added_file(
            dir.path(),
            "ws-1",
            "feature.rs",
            b"pub fn feature() {}\n",
        );
        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch, snapshot, ws_path);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 1);
        assert_eq!(output.unique_count, 1);
        assert_eq!(output.shared_count, 0);

        // Verify file is in the candidate tree
        let tree = run_git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", output.candidate.as_str()],
        );
        assert!(tree.contains("feature.rs"));
        // Original files still present
        assert!(tree.contains("README.md"));
        assert!(tree.contains("lib.rs"));
    }

    #[test]
    fn build_phase_disjoint_two_workspaces() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        let (path_a, snap_a) =
            make_workspace_with_added_file(dir.path(), "ws-a", "feature_a.rs", b"pub fn a() {}\n");
        let (path_b, snap_b) =
            make_workspace_with_added_file(dir.path(), "ws-b", "feature_b.rs", b"pub fn b() {}\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 2);
        assert_eq!(output.unique_count, 2);
        assert_eq!(output.shared_count, 0);

        let tree = run_git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", output.candidate.as_str()],
        );
        assert!(tree.contains("feature_a.rs"));
        assert!(tree.contains("feature_b.rs"));
        assert!(tree.contains("README.md"));
    }

    #[test]
    fn build_phase_identical_modifications_resolve_cleanly() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        let new_content = b"# Updated README\n";
        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "README.md", new_content);
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "README.md", new_content);

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        // Hash equality short-circuit: identical changes = no conflict
        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 1);
        assert_eq!(output.shared_count, 1);

        // Verify content
        let content = run_git(
            dir.path(),
            &["show", &format!("{}:README.md", output.candidate.as_str())],
        );
        assert_eq!(content, "# Updated README");
    }

    #[test]
    fn build_phase_delete_removes_file_from_tree() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws], &epoch);

        let (ws_path, snapshot) = make_workspace_with_deleted_file(dir.path(), "ws-1", "lib.rs");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch, snapshot, ws_path);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        assert!(output.conflicts.is_empty());

        let tree = run_git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", output.candidate.as_str()],
        );
        assert!(!tree.contains("lib.rs"), "deleted file must be removed");
        assert!(tree.contains("README.md"), "other files preserved");
    }

    #[test]
    fn build_phase_candidate_parent_is_epoch() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws], &epoch);

        let (ws_path, snapshot) =
            make_workspace_with_added_file(dir.path(), "ws-1", "test.txt", b"test content\n");
        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch.clone(), snapshot, ws_path);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        let parent = run_git(
            dir.path(),
            &["rev-parse", &format!("{}^", output.candidate.as_str())],
        );
        assert_eq!(parent, epoch.as_str());
    }

    #[test]
    fn build_phase_is_deterministic() {
        let (dir, epoch) = setup_epoch_repo();
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");

        let mut tree_oids = vec![];
        for _ in 0..2 {
            let manifold_dir = dir.path().join(".manifold");
            // Clean up merge-state between runs
            let state_path = MergeStateFile::default_path(&manifold_dir);
            if state_path.exists() {
                fs::remove_file(&state_path).expect("operation should succeed");
            }
            write_prepare_state(&manifold_dir, &[ws.clone()], &epoch);

            let (ws_path, snapshot) = make_workspace_with_added_file(
                dir.path(),
                "ws-1",
                "new.txt",
                b"deterministic content\n",
            );
            let mut backend = MockBackend::new();
            backend.add_workspace("ws-1", epoch.clone(), snapshot, ws_path);

            let output = run_build_phase(dir.path(), &manifold_dir, &backend)
                .expect("operation should succeed");
            let tree_oid = run_git(
                dir.path(),
                &[
                    "rev-parse",
                    &format!("{}^{{tree}}", output.candidate.as_str()),
                ],
            );
            tree_oids.push(tree_oid);
        }

        assert_eq!(
            tree_oids[0], tree_oids[1],
            "same inputs must produce same tree OID"
        );
    }

    #[test]
    fn build_phase_three_way_disjoint() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        let ws_c = WorkspaceId::new("ws-c").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b, ws_c], &epoch);

        let (pa, sa) = make_workspace_with_added_file(dir.path(), "ws-a", "a.txt", b"aaa\n");
        let (pb, sb) = make_workspace_with_added_file(dir.path(), "ws-b", "b.txt", b"bbb\n");
        let (pc, sc) = make_workspace_with_added_file(dir.path(), "ws-c", "c.txt", b"ccc\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), sa, pa);
        backend.add_workspace("ws-b", epoch.clone(), sb, pb);
        backend.add_workspace("ws-c", epoch, sc, pc);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 3);
        assert_eq!(output.unique_count, 3);

        let tree = run_git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", output.candidate.as_str()],
        );
        assert!(tree.contains("a.txt"));
        assert!(tree.contains("b.txt"));
        assert!(tree.contains("c.txt"));
    }

    #[test]
    fn build_phase_with_inputs_bypasses_state_file() {
        let (dir, epoch) = setup_epoch_repo();
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");

        let (ws_path, snapshot) =
            make_workspace_with_added_file(dir.path(), "ws-1", "hello.txt", b"hello world\n");
        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch.clone(), snapshot, ws_path);

        // No merge-state file at all — with_inputs doesn't need one
        let output = run_build_phase_with_inputs(dir.path(), &backend, &epoch, &[ws])
            .expect("operation should succeed");

        assert!(!output.candidate.as_str().is_empty());
        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 1);
    }

    #[test]
    fn build_phase_error_display() {
        let err = BuildPhaseError::WrongPhase {
            expected: MergePhase::Prepare,
            actual: MergePhase::Validate,
        };
        let msg = format!("{err}");
        assert!(msg.contains("wrong phase"));
        assert!(msg.contains("prepare"));
        assert!(msg.contains("validate"));

        let err = BuildPhaseError::ReadBase {
            path: PathBuf::from("src/main.rs"),
            detail: "not found".to_owned(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("src/main.rs"));
        assert!(msg.contains("not found"));
    }

    #[test]
    fn build_phase_mixed_add_modify_delete() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws], &epoch);

        // Create workspace with all three change types
        let ws_path = dir.path().join("ws/ws-1");
        fs::create_dir_all(&ws_path).expect("operation should succeed");

        // Added file
        fs::write(ws_path.join("new.txt"), "new content\n").expect("operation should succeed");
        // Modified file — write new content at workspace path
        fs::write(ws_path.join("README.md"), "# Updated\n").expect("operation should succeed");
        // Deleted file — lib.rs (no need to create on disk for delete)

        let snapshot = SnapshotResult::new(
            vec![PathBuf::from("new.txt")],
            vec![PathBuf::from("README.md")],
            vec![PathBuf::from("lib.rs")],
        );

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch, snapshot, ws_path);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");

        assert!(output.conflicts.is_empty());
        assert_eq!(output.resolved_count, 3); // add + modify + delete

        let tree = run_git(
            dir.path(),
            &["ls-tree", "-r", "--name-only", output.candidate.as_str()],
        );
        assert!(tree.contains("new.txt"), "added file present");
        assert!(tree.contains("README.md"), "modified file present");
        assert!(!tree.contains("lib.rs"), "deleted file removed");

        // Verify modified content
        let readme = run_git(
            dir.path(),
            &["show", &format!("{}:README.md", output.candidate.as_str())],
        );
        assert_eq!(readme, "# Updated");
    }

    #[test]
    fn build_phase_regenerate_driver_resolves_cargo_lock_conflict() {
        let (dir, _epoch0) = setup_epoch_repo();
        let _ = commit_epoch_file(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            "epoch: add Cargo.toml",
        );
        let epoch = commit_epoch_file(
            dir.path(),
            "Cargo.lock",
            "# base lock\n",
            "epoch: add Cargo.lock",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "printf 're-generated lockfile\n' > Cargo.lock"
"#,
        );

        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "Cargo.lock", b"from ws-a\n");
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "Cargo.lock", b"from ws-b\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert!(output.conflicts.is_empty());

        let lock = run_git(
            dir.path(),
            &["show", &format!("{}:Cargo.lock", output.candidate.as_str())],
        );
        assert_eq!(lock, "re-generated lockfile");
    }

    #[test]
    fn build_phase_regenerate_driver_resolves_generated_artifact_glob() {
        let (dir, _epoch0) = setup_epoch_repo();
        let epoch = commit_epoch_file(
            dir.path(),
            "src/gen/schema.json",
            "{\"version\":0}\n",
            "epoch: add generated artifact",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "src/gen/**"
kind = "regenerate"
command = "mkdir -p src/gen && printf '{\"version\":42}\n' > src/gen/schema.json"
"#,
        );

        let (path_a, snap_a) = make_workspace_with_modified_file(
            dir.path(),
            "ws-a",
            "src/gen/schema.json",
            b"{\"version\":1}\n",
        );
        let (path_b, snap_b) = make_workspace_with_modified_file(
            dir.path(),
            "ws-b",
            "src/gen/schema.json",
            b"{\"version\":2}\n",
        );

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert!(output.conflicts.is_empty());

        let generated = run_git(
            dir.path(),
            &[
                "show",
                &format!("{}:src/gen/schema.json", output.candidate.as_str()),
            ],
        );
        assert_eq!(generated, "{\"version\":42}");
    }

    #[test]
    fn build_phase_ours_driver_keeps_epoch_version() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "README.md"
kind = "ours"
"#,
        );

        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "README.md", b"# ws-a\n");
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "README.md", b"# ws-b\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert!(output.conflicts.is_empty());

        let readme = run_git(
            dir.path(),
            &["show", &format!("{}:README.md", output.candidate.as_str())],
        );
        assert_eq!(readme, "# Test Project");
    }

    #[test]
    fn build_phase_theirs_driver_requires_single_workspace() {
        let (dir, epoch) = setup_epoch_repo();
        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "README.md"
kind = "theirs"
"#,
        );

        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "README.md", b"# ws-a\n");
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "README.md", b"# ws-b\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let err = run_build_phase(dir.path(), &manifold_dir, &backend)
            .expect_err("operation should fail");
        let msg = format!("{err}");
        assert!(msg.contains("requires exactly one workspace"));
    }

    #[test]
    fn build_phase_regenerate_failure_reported_as_validation_failure() {
        // bn-1du0: the driver now only fires on a real textual conflict, so
        // this test needs two workspaces editing the same line. Previously a
        // single workspace (unique path) was enough.
        let (dir, _epoch0) = setup_epoch_repo();
        let epoch = commit_epoch_file(
            dir.path(),
            "Cargo.lock",
            "# base lock\n",
            "epoch: add Cargo.lock",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "exit 19"
"#,
        );

        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "Cargo.lock", b"from ws-a\n");
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "Cargo.lock", b"from ws-b\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let err = run_build_phase(dir.path(), &manifold_dir, &backend)
            .expect_err("operation should fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("regenerate command failed"),
            "expected regenerate failure error, got: {msg}"
        );
        assert!(
            msg.contains("required = false"),
            "expected hint about required = false, got: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // bn-1du0: regenerate drivers are last-resort only
    // -----------------------------------------------------------------------

    /// A `regenerate` driver must NOT fire for a path only one workspace
    /// touched. There is no conflict to resolve, so regenerating would throw
    /// the workspace's content away (the continuum Cargo.lock field report).
    #[test]
    fn build_phase_regenerate_driver_skips_unique_path() {
        let (dir, _epoch0) = setup_epoch_repo();
        let epoch = commit_epoch_file(
            dir.path(),
            "Cargo.lock",
            "# base lock\n",
            "epoch: add Cargo.lock",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws = WorkspaceId::new("ws-1").expect("operation should succeed");
        write_prepare_state(&manifold_dir, std::slice::from_ref(&ws), &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "printf 'REGENERATED\n' > Cargo.lock"
"#,
        );

        let (ws_path, snapshot) = make_workspace_with_modified_file(
            dir.path(),
            "ws-1",
            "Cargo.lock",
            b"pinned = \"1.8.5\"\n",
        );

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-1", epoch, snapshot, ws_path);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert!(output.conflicts.is_empty());
        assert!(
            output.driver_rewrites.is_empty(),
            "no driver should have rewritten anything: {:?}",
            output.driver_rewrites
        );

        let lock = run_git(
            dir.path(),
            &["show", &format!("{}:Cargo.lock", output.candidate.as_str())],
        );
        assert_eq!(
            lock, "pinned = \"1.8.5\"",
            "unique-path content must survive verbatim"
        );
    }

    /// A `regenerate` driver must NOT fire when two workspaces edit disjoint
    /// regions and diff3 merges them cleanly.
    #[test]
    fn build_phase_regenerate_driver_skips_clean_shared_merge() {
        let (dir, _epoch0) = setup_epoch_repo();
        let epoch = commit_epoch_file(
            dir.path(),
            "Cargo.lock",
            "top\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nbottom\n",
            "epoch: add Cargo.lock",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "printf 'REGENERATED\n' > Cargo.lock"
"#,
        );

        let (path_a, snap_a) = make_workspace_with_modified_file(
            dir.path(),
            "ws-a",
            "Cargo.lock",
            b"TOP-A\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nbottom\n",
        );
        let (path_b, snap_b) = make_workspace_with_modified_file(
            dir.path(),
            "ws-b",
            "Cargo.lock",
            b"top\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nBOTTOM-B\n",
        );

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert!(output.conflicts.is_empty());
        assert!(
            output.driver_rewrites.is_empty(),
            "clean diff3 must not trigger regeneration: {:?}",
            output.driver_rewrites
        );

        let lock = run_git(
            dir.path(),
            &["show", &format!("{}:Cargo.lock", output.candidate.as_str())],
        );
        assert!(lock.contains("TOP-A"), "lost ws-a's edit: {lock}");
        assert!(lock.contains("BOTTOM-B"), "lost ws-b's edit: {lock}");
        assert!(!lock.contains("REGENERATED"), "driver fired: {lock}");
    }

    /// On a real textual conflict the driver DOES fire and the rewrite is
    /// reported in `driver_rewrites`.
    #[test]
    fn build_phase_regenerate_driver_reports_rewrite_on_conflict() {
        let (dir, _epoch0) = setup_epoch_repo();
        let epoch = commit_epoch_file(
            dir.path(),
            "Cargo.lock",
            "# base lock\n",
            "epoch: add Cargo.lock",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "printf 'REGENERATED\n' > Cargo.lock"
"#,
        );

        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "Cargo.lock", b"from ws-a\n");
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "Cargo.lock", b"from ws-b\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert!(output.conflicts.is_empty());

        let lock = run_git(
            dir.path(),
            &["show", &format!("{}:Cargo.lock", output.candidate.as_str())],
        );
        assert_eq!(lock, "REGENERATED");

        assert_eq!(
            output.driver_rewrites.len(),
            1,
            "{:?}",
            output.driver_rewrites
        );
        let rewrite = &output.driver_rewrites[0];
        assert_eq!(rewrite.path, PathBuf::from("Cargo.lock"));
        assert_eq!(rewrite.kind, MergeDriverKind::Regenerate);
        assert_eq!(rewrite.reason, DriverRewriteReason::TextualConflict);
        let note = rewrite.note_line();
        assert!(note.starts_with("NOTE: merge driver "), "{note}");
        assert!(note.contains("regenerated Cargo.lock"), "{note}");
        assert!(note.contains("textual conflict"), "{note}");
    }

    /// A failed non-required regenerate driver must restore the conflict it
    /// displaced instead of silently publishing the base content.
    #[test]
    fn build_phase_regenerate_failure_restores_conflict_when_not_required() {
        let (dir, _epoch0) = setup_epoch_repo();
        let epoch = commit_epoch_file(
            dir.path(),
            "Cargo.lock",
            "# base lock\n",
            "epoch: add Cargo.lock",
        );

        let manifold_dir = dir.path().join(".manifold");
        let ws_a = WorkspaceId::new("ws-a").expect("operation should succeed");
        let ws_b = WorkspaceId::new("ws-b").expect("operation should succeed");
        write_prepare_state(&manifold_dir, &[ws_a, ws_b], &epoch);

        write_merge_config(
            &manifold_dir,
            r#"[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "exit 19"
required = false
"#,
        );

        let (path_a, snap_a) =
            make_workspace_with_modified_file(dir.path(), "ws-a", "Cargo.lock", b"from ws-a\n");
        let (path_b, snap_b) =
            make_workspace_with_modified_file(dir.path(), "ws-b", "Cargo.lock", b"from ws-b\n");

        let mut backend = MockBackend::new();
        backend.add_workspace("ws-a", epoch.clone(), snap_a, path_a);
        backend.add_workspace("ws-b", epoch, snap_b, path_b);

        let output =
            run_build_phase(dir.path(), &manifold_dir, &backend).expect("operation should succeed");
        assert_eq!(
            output.conflicts.len(),
            1,
            "failed non-required driver must leave the conflict standing: {:?}",
            output.conflicts
        );
        assert_eq!(output.conflicts[0].path, PathBuf::from("Cargo.lock"));
        assert!(output.driver_rewrites.is_empty());
    }

    // -----------------------------------------------------------------------
    // Stale workspace epoch-delta conflict detection tests
    // -----------------------------------------------------------------------

    /// Helper: advance the epoch by committing a file change, returning the
    /// new `EpochId`. Does NOT update the `refs/manifold/epoch/current` ref
    /// (the caller decides when to update it).
    fn advance_epoch(root: &Path, path: &str, content: &str, msg: &str) -> EpochId {
        commit_epoch_file(root, path, content, msg)
    }

    /// bn-2l63: a (legacy) source workspace literally named `epoch-delta`
    /// must not be merged alongside the synthetic epoch-delta side — the two
    /// would share one id. BUILD refuses with a typed error instead.
    #[test]
    fn stale_merge_refuses_source_named_epoch_delta() {
        let dir = TempDir::new().expect("operation should succeed");
        let root = dir.path();

        run_git(root, &["init"]);
        run_git(root, &["config", "user.name", "Test"]);
        run_git(root, &["config", "user.email", "test@test.com"]);
        run_git(root, &["config", "commit.gpgsign", "false"]);

        fs::write(root.join("README.md"), "line 1\n").expect("operation should succeed");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "epoch: initial"]);
        let initial_hex = run_git(root, &["rev-parse", "HEAD"]);
        let initial_epoch = EpochId::new(&initial_hex).expect("operation should succeed");
        run_git(
            root,
            &[
                "update-ref",
                "refs/manifold/epoch/current",
                initial_epoch.as_str(),
            ],
        );
        let current_epoch =
            advance_epoch(root, "README.md", "line 1 (merged)\n", "epoch: merge ws-a");

        let (ws_path, snapshot) = make_workspace_with_modified_file(
            root,
            WorkspaceId::EPOCH_DELTA,
            "README.md",
            b"line 1 (stale edit)\n",
        );
        let mut backend = MockBackend::new();
        backend.add_workspace(
            WorkspaceId::EPOCH_DELTA,
            initial_epoch.clone(),
            snapshot,
            ws_path,
        );

        let manifold_dir = root.join(".manifold");
        let sources = vec![WorkspaceId::epoch_delta()];
        write_prepare_state(&manifold_dir, &sources, &current_epoch);

        let err = run_build_phase(root, &manifold_dir, &backend)
            .expect_err("a source named epoch-delta must be refused when injecting");
        assert!(
            matches!(err, BuildPhaseError::ReservedWorkspaceId(ref n) if n == "epoch-delta"),
            "unexpected error: {err}"
        );
    }

    /// Stale workspace modifies a file that was ALSO changed in the epoch
    /// delta → should produce a conflict (not silently overwrite).
    #[test]
    fn stale_workspace_overlapping_change_produces_conflict() {
        // Setup: initial epoch with README.md = "line 1\n"
        let dir = TempDir::new().expect("operation should succeed");
        let root = dir.path();

        run_git(root, &["init"]);
        run_git(root, &["config", "user.name", "Test"]);
        run_git(root, &["config", "user.email", "test@test.com"]);
        run_git(root, &["config", "commit.gpgsign", "false"]);

        fs::write(root.join("README.md"), "line 1\n").expect("operation should succeed");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "epoch: initial"]);
        let initial_hex = run_git(root, &["rev-parse", "HEAD"]);
        let initial_epoch = EpochId::new(&initial_hex).expect("operation should succeed");
        run_git(
            root,
            &[
                "update-ref",
                "refs/manifold/epoch/current",
                initial_epoch.as_str(),
            ],
        );

        // Simulate a previous merge that changed README.md.
        // This creates a NEW epoch.
        let current_epoch =
            advance_epoch(root, "README.md", "line 1 (merged)\n", "epoch: merge ws-a");

        // Now create a stale workspace based on the INITIAL epoch that also
        // modifies README.md.
        let (ws_path, snapshot) = make_workspace_with_modified_file(
            root,
            "ws-stale",
            "README.md",
            b"line 1 (stale edit)\n",
        );
        let mut backend = MockBackend::new();
        // The stale workspace's status reports the initial epoch as its base.
        backend.add_workspace("ws-stale", initial_epoch.clone(), snapshot, ws_path);

        // Write merge-state with current epoch and the stale source.
        let manifold_dir = root.join(".manifold");
        let sources = vec![WorkspaceId::new("ws-stale").expect("operation should succeed")];
        write_prepare_state(&manifold_dir, &sources, &current_epoch);

        // Run the build phase.
        let result =
            run_build_phase(root, &manifold_dir, &backend).expect("operation should succeed");

        // The overlapping file should produce a conflict.
        assert!(
            !result.conflicts.is_empty(),
            "Expected conflict for overlapping stale edit, but got none. \
             unique_count={}, shared_count={}",
            result.unique_count,
            result.shared_count
        );

        // Verify the conflict is for README.md.
        let readme_conflict = result
            .conflicts
            .iter()
            .find(|c| c.path == PathBuf::from("README.md"));
        assert!(
            readme_conflict.is_some(),
            "Expected a conflict on README.md, conflicts: {:?}",
            result.conflicts.iter().map(|c| &c.path).collect::<Vec<_>>()
        );

        // Verify one side is the epoch-delta.
        let conflict = readme_conflict.expect("operation should succeed");
        let has_epoch_side = conflict
            .sides
            .iter()
            .any(|s| s.workspace_id.is_epoch_delta());
        assert!(
            has_epoch_side,
            "Expected an epoch-delta side in the conflict, sides: {:?}",
            conflict
                .sides
                .iter()
                .map(|s| s.workspace_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// Stale workspace modifies a file that was NOT changed in the epoch
    /// delta → should merge cleanly (no conflict).
    #[test]
    fn stale_workspace_non_overlapping_change_merges_cleanly() {
        let dir = TempDir::new().expect("operation should succeed");
        let root = dir.path();

        run_git(root, &["init"]);
        run_git(root, &["config", "user.name", "Test"]);
        run_git(root, &["config", "user.email", "test@test.com"]);
        run_git(root, &["config", "commit.gpgsign", "false"]);

        fs::write(root.join("README.md"), "readme\n").expect("operation should succeed");
        fs::write(root.join("lib.rs"), "pub fn lib() {}\n").expect("operation should succeed");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "epoch: initial"]);
        let initial_hex = run_git(root, &["rev-parse", "HEAD"]);
        let initial_epoch = EpochId::new(&initial_hex).expect("operation should succeed");
        run_git(
            root,
            &[
                "update-ref",
                "refs/manifold/epoch/current",
                initial_epoch.as_str(),
            ],
        );

        // Previous merge changed README.md (epoch delta).
        let current_epoch =
            advance_epoch(root, "README.md", "readme (merged)\n", "epoch: merge ws-a");

        // Stale workspace modifies lib.rs (no overlap with epoch delta).
        let (ws_path, snapshot) = make_workspace_with_modified_file(
            root,
            "ws-stale",
            "lib.rs",
            b"pub fn lib() { /* edited */ }\n",
        );
        let mut backend = MockBackend::new();
        backend.add_workspace("ws-stale", initial_epoch.clone(), snapshot, ws_path);

        let manifold_dir = root.join(".manifold");
        let sources = vec![WorkspaceId::new("ws-stale").expect("operation should succeed")];
        write_prepare_state(&manifold_dir, &sources, &current_epoch);

        let result =
            run_build_phase(root, &manifold_dir, &backend).expect("operation should succeed");

        assert!(
            result.conflicts.is_empty(),
            "Expected no conflicts for non-overlapping stale edit, got {} conflict(s): {:?}",
            result.conflicts.len(),
            result.conflicts.iter().map(|c| &c.path).collect::<Vec<_>>()
        );
    }

    /// Stale workspace and epoch delta edit DIFFERENT lines of the same file
    /// → diff3 should auto-resolve (no conflict).
    #[test]
    fn stale_workspace_diff3_auto_resolve() {
        let dir = TempDir::new().expect("operation should succeed");
        let root = dir.path();

        run_git(root, &["init"]);
        run_git(root, &["config", "user.name", "Test"]);
        run_git(root, &["config", "user.email", "test@test.com"]);
        run_git(root, &["config", "commit.gpgsign", "false"]);

        // Create a multi-line file so diff3 can resolve non-overlapping edits.
        let original = "line 1\nline 2\nline 3\nline 4\nline 5\n";
        fs::write(root.join("multi.txt"), original).expect("operation should succeed");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "epoch: initial"]);
        let initial_hex = run_git(root, &["rev-parse", "HEAD"]);
        let initial_epoch = EpochId::new(&initial_hex).expect("operation should succeed");
        run_git(
            root,
            &[
                "update-ref",
                "refs/manifold/epoch/current",
                initial_epoch.as_str(),
            ],
        );

        // Previous merge changed line 1 only.
        let epoch_version = "LINE 1 CHANGED\nline 2\nline 3\nline 4\nline 5\n";
        let current_epoch = advance_epoch(root, "multi.txt", epoch_version, "epoch: merge ws-a");

        // Stale workspace changes line 5 only (non-overlapping).
        let ws_version = b"line 1\nline 2\nline 3\nline 4\nLINE 5 CHANGED\n";
        let (ws_path, snapshot) =
            make_workspace_with_modified_file(root, "ws-stale", "multi.txt", ws_version);
        let mut backend = MockBackend::new();
        backend.add_workspace("ws-stale", initial_epoch.clone(), snapshot, ws_path);

        let manifold_dir = root.join(".manifold");
        let sources = vec![WorkspaceId::new("ws-stale").expect("operation should succeed")];
        write_prepare_state(&manifold_dir, &sources, &current_epoch);

        let result =
            run_build_phase(root, &manifold_dir, &backend).expect("operation should succeed");

        assert!(
            result.conflicts.is_empty(),
            "Expected diff3 auto-resolve (no conflicts), got {} conflict(s): {:?}",
            result.conflicts.len(),
            result
                .conflicts
                .iter()
                .map(|c| format!("{}: {}", c.path.display(), c.reason))
                .collect::<Vec<_>>()
        );
    }
}
