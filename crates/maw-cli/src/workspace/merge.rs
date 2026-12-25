use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use maw_core::merge::ff_plan::{
    AbsorbVerdict, SiblingDecision, SiblingHead, SiblingProbe, absorb_verdict, classify_sibling,
};
use maw_git::GitRepo as _;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::working_copy::DiskSide;
use crate::changes::store::ChangesStore;
use crate::format::OutputFormat;
use maw::merge::build_phase::{BuildPhaseOutput, RewindWarning, run_build_phase};
use maw::merge::collect::collect_snapshots;
use maw::merge::commit::{
    CommitRecovery, CommitResult, recover_partial_commit_with_branch_base,
    run_commit_phase_with_branch_base,
};
use maw::merge::events::{self as merge_events, MergeEventKind};
use maw::merge::last_conflict::{self as merge_last_conflict, LastConflict, LastConflictEntry};
use maw::merge::prepare::run_prepare_phase;
use maw::merge::quarantine::create_quarantine_workspace;
use maw::merge::resolve::{ConflictReason, ConflictRecord};
use maw::merge::validate::{ValidateOutcome, run_validate_phase, write_validation_artifact};
use maw_core::backend::WorkspaceBackend;
use maw_core::config::{ManifoldConfig, MergeDriverKind};
use maw_core::merge::partition::partition_by_path;
use maw_core::merge::plan::{
    DriverInfo, MergePlan, PredictedConflict, ValidationInfo, WorkspaceChange, WorkspaceReport,
    compute_merge_id, write_plan_artifact, write_workspace_report_artifact,
};
use maw_core::merge::types::{ChangeKind, PatchSet as CollectedPatchSet};
use maw_core::merge_state::{MergePhase, MergeStateFile};
use maw_core::model::conflict::ConflictAtom;
use maw_core::model::conflict::Region;
use maw_core::model::patch::{FileId, PatchSet as ModelPatchSet, PatchValue};
use maw_core::model::types::{EpochId, GitOid, WorkspaceId};
use maw_core::oplog::read::read_head;
use maw_core::oplog::types::{OpPayload, Operation};
use tracing::instrument;

/// bn-1fcox: crash recovery for an unfinished merge journal.
mod recover;

/// bn-15fzo: durable intent for the target checkout, so a crash between the
/// checkout and the epoch-ref write resumes from the real pre-merge state.
mod checkout_intent;

use super::capture::capture_before_destroy;
use super::destroy_record::{DestroyReason, write_destroy_record};
use super::{
    MawConfig, get_backend, oplog_runtime::append_operation_with_runtime_checkpoint, repo_root,
};

// ---------------------------------------------------------------------------
// JSON output types for agent-friendly conflict presentation
// ---------------------------------------------------------------------------

/// One side of a conflict — which workspace contributed what content.
///
/// Agents use this to understand who made what change and what the content
/// looks like before deciding on a resolution strategy.
#[derive(Debug, Clone, Serialize)]
pub struct ConflictSideJson {
    /// Workspace that produced this side.
    pub workspace: String,
    /// Change kind: "added", "modified", or "deleted".
    pub change: String,
    /// File content from this workspace as a UTF-8 string.
    ///
    /// `None` for deletions or binary files. Check `is_binary` to
    /// distinguish between a deletion and a binary file.
    pub content: Option<String>,
    /// `true` if the content could not be decoded as UTF-8 (binary file).
    pub is_binary: bool,
}

/// Structured conflict information for one file — agent-parseable.
///
/// Each field gives an agent the information needed to understand and resolve
/// the conflict without prior context. The `suggested_resolution` field
/// provides a plain-language description of the recommended approach.
///
/// # Example JSON
///
/// ```json
/// {
///   "type": "content",
///   "path": "src/main.rs",
///   "reason": "content",
///   "reason_description": "overlapping edits (diff3 conflict)",
///   "workspaces": ["alice", "bob"],
///   "base_content": "original content...",
///   "base_is_binary": false,
///   "sides": [
///     { "workspace": "alice", "change": "modified", "content": "...", "is_binary": false },
///     { "workspace": "bob",   "change": "modified", "content": "...", "is_binary": false }
///   ],
///   "atoms": [
///     { "base_region": {"kind": "lines", "start": 10, "end": 20}, "edits": [...], "reason": {...} }
///   ],
///   "resolution_strategies": ["edit_file_manually", "keep_one_side", "combine_changes"],
///   "suggested_resolution": "Edit the file to resolve overlapping changes from each workspace"
/// }
/// ```
#[derive(Debug, Clone, Serialize)]
pub struct ConflictJson {
    /// Short deterministic conflict ID, e.g. "cf-k7mx".
    ///
    /// Use this ID with `--resolve cf-k7mx=WORKSPACE` to resolve the conflict inline.
    /// Atom-level IDs (e.g. "cf-k7mx.0") are listed in the `atom_ids` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// Conflict type tag: "content", "`add_add`", "`modify_delete`", or "`missing_base`".
    #[serde(rename = "type")]
    pub conflict_type: String,

    /// Path to the conflicted file (relative to repo root).
    pub path: String,

    /// Conflict reason variant name (`snake_case`).
    ///
    /// One of: "content", "`add_add`", "`modify_delete`", "`missing_base`", "`missing_content`".
    pub reason: String,

    /// Human-readable description of why this conflict occurred.
    pub reason_description: String,

    /// All workspace names involved in this conflict.
    pub workspaces: Vec<String>,

    /// The common ancestor (base) content as a UTF-8 string.
    ///
    /// `None` when there is no common base (add/add conflicts) or when the
    /// base content is binary. Check `base_is_binary` to distinguish.
    pub base_content: Option<String>,

    /// `true` if the base content is binary (not representable as UTF-8).
    pub base_is_binary: bool,

    /// Each workspace's contribution to the conflict.
    pub sides: Vec<ConflictSideJson>,

    /// Localized conflict regions within the file.
    ///
    /// Non-empty for content conflicts where region-level analysis was
    /// possible. Each atom identifies the exact region and the divergent edits.
    /// Empty for add/add and modify/delete conflicts.
    pub atoms: Vec<ConflictAtom>,

    /// Atom-level conflict IDs, one per entry in `atoms`.
    ///
    /// Use these with `--resolve cf-k7mx.0=WORKSPACE` for per-region resolution.
    /// Only workspace name strategies are supported at atom level (not content:).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub atom_ids: Vec<String>,

    /// Suggested resolution strategies for this conflict type.
    ///
    /// Ordered from most to least recommended. Agents should try the first
    /// strategy unless they have specific context suggesting another.
    pub resolution_strategies: Vec<String>,

    /// Plain-language description of the recommended resolution approach.
    pub suggested_resolution: String,
}

/// JSON output when `maw ws merge` succeeds.
#[derive(Debug, Serialize)]
pub struct MergeSuccessOutput {
    /// Always "success".
    pub status: String,
    /// Workspaces that were merged.
    pub workspaces: Vec<String>,
    /// Branch that was updated.
    pub branch: String,
    /// New epoch OID (git commit hash) after the merge.
    pub epoch: String,
    /// Number of unique (non-conflicting) changes applied.
    pub unique_count: usize,
    /// Number of shared paths that were resolved.
    pub shared_count: usize,
    /// Number of shared paths that were auto-resolved.
    pub resolved_count: usize,
    /// Always 0 for a successful merge.
    pub conflict_count: usize,
    /// Always empty for a successful merge.
    pub conflicts: Vec<ConflictJson>,
    /// Human-readable summary.
    pub message: String,
    /// What to do next.
    pub next: String,
    /// Structured guidance for agents (warnings, follow-up actions).
    pub advice: Vec<MergeAdvice>,
    /// bn-mq6j: names of sibling workspaces that ended this merge's
    /// auto-rebase pass in a conflicted state. Empty when auto-rebase was
    /// disabled, found no siblings to rebase, or none of them conflicted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sibling_conflicts: Vec<String>,
    /// bn-2rnq: Prime-Invariant audit result — `{ siblings_checked, orphaned }`.
    /// Omitted when the audit is disabled (`invariant.audit = false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant: Option<super::invariant_audit::AuditReport>,
    /// bn-1lhb: per-sibling `post_sync` hook outcomes for siblings replayed by
    /// this merge's auto-rebase pass. Empty when no `post_sync` hook is
    /// configured or no sibling was replayed.
    ///
    /// bn-20fp: RETAINED for backward compatibility (a flat, sibling-agnostic
    /// list). The authoritative per-sibling location is `siblings[].post_sync_hook`
    /// — this top-level field carries the same entries, folded up, so existing
    /// consumers keep working.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_sync_hooks: Vec<SiblingPostSyncHook>,
    /// bn-20fp: the new-epoch commit OID this merge produced. Same value as
    /// `epoch` / `epoch_after`; named `merged_sha` for orchestrators that key
    /// on the merge commit rather than the epoch concept.
    pub merged_sha: String,
    /// bn-20fp: the epoch OID before this merge (the merge base).
    pub epoch_before: String,
    /// bn-20fp: the epoch OID after this merge (== `merged_sha` == `epoch`).
    pub epoch_after: String,
    /// bn-20fp: source workspaces merged (same list as `workspaces`, named
    /// `sources` for orchestrators that distinguish sources from the target).
    pub sources: Vec<String>,
    /// bn-20fp: workspaces destroyed by this merge (`--destroy`). Empty when
    /// `--destroy` was not passed or nothing was destroyed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destroyed: Vec<String>,
    /// bn-20fp: full per-sibling auto-rebase outcomes — the rich rows an
    /// orchestrator loses when it greps the text output for `[OK]`. Empty when
    /// auto-rebase was disabled or found no siblings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub siblings: Vec<SiblingMergeJson>,
    /// bn-20fp: every WARNING/NOTE the text path prints (dirty-trunk
    /// preservation, absorbed trunk commits, conflicted siblings, failed
    /// post-sync hooks). Empty when the merge was fully quiet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// bn-20fp (item 4): `true` when the caller's cwd was inside a workspace
    /// that this merge destroyed — the tail-visible destroy-cwd signal in
    /// machine-readable form.
    pub cwd_destroyed: bool,
    /// bn-20fp: recovery refs pinned during this merge (e.g. destroy snapshots).
    pub recovery: MergeRecoveryJson,
    /// bn-1du0: paths whose merged content a deterministic merge driver
    /// replaced (`regenerate` / `ours` / `theirs`). Empty when no driver
    /// changed the outcome. The text path prints the same information as
    /// `NOTE: merge driver ...` lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub driver_rewrites: Vec<DriverRewriteJson>,
}

/// bn-1du0: one path a deterministic merge driver rewrote during a merge.
#[derive(Debug, Clone, Serialize)]
pub struct DriverRewriteJson {
    /// Path (relative to repo root) the driver rewrote.
    pub path: PathBuf,
    /// Driver kind that fired: `regenerate`, `ours`, or `theirs`.
    pub kind: String,
    /// Command that produced the content (`regenerate` drivers only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Why the driver fired: `textual conflict` or `driver override`.
    pub reason: String,
}

impl From<&maw::merge::build_phase::DriverRewrite> for DriverRewriteJson {
    fn from(rewrite: &maw::merge::build_phase::DriverRewrite) -> Self {
        Self {
            path: rewrite.path.clone(),
            kind: rewrite.kind.to_string(),
            command: rewrite.command.clone(),
            reason: rewrite.reason.as_str().to_owned(),
        }
    }
}

/// bn-20fp: one sibling's full auto-rebase outcome in `maw ws merge --format
/// json`. Nests the bn-1lhb `post_sync_hook` and the bn-2cvx `overlap_hint`.
#[derive(Debug, Clone, Serialize)]
pub struct SiblingMergeJson {
    /// Sibling workspace name.
    pub name: String,
    /// Outcome tag. One of: `replayed`, `conflicted`, `up_to_date`,
    /// `skipped_dirty`, `skipped_in_progress`, `skipped_in_use`,
    /// `skipped_quarantine`, `failed`.
    pub action: &'static str,
    /// Number of commits replayed onto the new epoch (0 for skips / up-to-date).
    pub replayed_commits: usize,
    /// `true` when the replay left conflict-as-data markers in the sibling.
    pub conflicted: bool,
    /// Paths carrying unresolved conflict markers after the replay (best-effort;
    /// empty unless `conflicted`). Field-name-consistent intent with sync's
    /// `conflicted_paths` (see the module note on the naming divergence).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_files: Vec<String>,
    /// bn-2cvx semantic-risk hint: `{count, sample_paths}` when the replay rode
    /// over paths the sibling itself also touches. Absent when there is no
    /// overlap or the sibling was not replayed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap_hint: Option<super::sync::auto_rebase::OverlapHint>,
    /// bn-1lhb post-sync hook result for this sibling, present only when a hook
    /// was configured AND this sibling was replayed. `{ran, exit_code, timed_out}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_sync_hook: Option<SiblingPostSyncHook>,
    /// Short diagnostic for `failed` / refs-only outcomes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// bn-20fp: recovery refs pinned during a merge.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MergeRecoveryJson {
    /// Recovery refs pinned during this merge (destroy snapshots, etc.).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_refs: Vec<String>,
}

/// bn-1lhb: one sibling's post-sync hook result in `maw ws merge --format
/// json`. `{workspace, ran, exit_code, timed_out}` — deliberately simple and
/// additive so the bn-20fp merge-JSON completeness bone can fold it in.
#[derive(Debug, Clone, Serialize)]
pub struct SiblingPostSyncHook {
    /// Sibling workspace the hook ran in.
    pub workspace: String,
    /// Always `true` — an entry is only emitted when the hook actually ran.
    pub ran: bool,
    /// Exit code of the determining command (`-1` on timeout / no code).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the hook timed out.
    pub timed_out: bool,
}

/// Structured advice entry for merge JSON output.
#[derive(Debug, Clone, Serialize)]
pub struct MergeAdvice {
    /// Severity level (`info`, `warn`, `error`).
    pub level: &'static str,
    /// Programmatic advice identifier (kebab-case).
    #[serde(rename = "type")]
    pub advice_type: &'static str,
    /// Human-readable recommendation.
    pub message: String,
    /// Optional machine-parseable details.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<MergeAdviceDetails>,
}

/// Optional details attached to a merge advice entry.
#[derive(Debug, Clone, Serialize)]
pub struct MergeAdviceDetails {
    /// The auto-generated merge commit subject used.
    pub commit_subject: String,
    /// Exact command to amend the commit message.
    pub amend_command: String,
}

/// JSON output when `maw ws merge` is blocked by conflicts.
#[derive(Debug, Serialize)]
pub struct MergeConflictOutput {
    /// Always "conflict".
    pub status: String,
    /// Workspaces involved in the failed merge.
    pub workspaces: Vec<String>,
    /// Number of conflicts found.
    pub conflict_count: usize,
    /// Structured conflict details — one entry per conflicted file.
    pub conflicts: Vec<ConflictJson>,
    /// Human-readable error message.
    pub message: String,
    /// Exact command to retry once conflicts are resolved.
    pub to_fix: String,
    /// Template resolve command with all conflict IDs defaulting to the first workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolve_command: Option<String>,
}

/// JSON output for `maw ws merge --dry-run --format json`.
#[derive(Debug, Serialize)]
pub struct MergeDryRunOutput {
    /// Always "dry-run".
    pub status: String,
    /// Always true for this payload.
    pub dry_run: bool,
    /// Source workspaces that would be merged.
    pub workspaces: Vec<String>,
    /// Merge destination (`--into` target).
    pub into: String,
    /// Per-workspace change summaries.
    pub workspace_changes: Vec<DryRunWorkspaceChanges>,
    /// Files changed in more than one workspace.
    pub potential_conflicts: Vec<DryRunPotentialConflict>,
    /// Human-readable summary.
    pub message: String,
    /// Exact command to run the real merge.
    pub to_fix: String,
}

/// Change summary for one workspace in dry-run mode.
#[derive(Debug, Serialize)]
pub struct DryRunWorkspaceChanges {
    pub workspace: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub change_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Potential conflict discovered during dry-run (same path changed by multiple workspaces).
#[derive(Debug, Serialize)]
pub struct DryRunPotentialConflict {
    pub path: String,
    pub workspaces: Vec<String>,
}

// ---------------------------------------------------------------------------
// Conflict IDs (terseid-based, stateless)
// ---------------------------------------------------------------------------

/// A conflict record annotated with a deterministic short ID.
#[derive(Debug)]
struct ConflictWithId {
    /// File-level conflict ID, e.g. "cf-k7mx".
    id: String,
    /// The underlying conflict record from the merge engine.
    record: ConflictRecord,
    /// Atom-level IDs, e.g. `["cf-k7mx.0", "cf-k7mx.1"]`.
    atom_ids: Vec<String>,
}

/// Assign deterministic terseid-based IDs to each conflict.
///
/// File-level ID: `cf-{hash(path, 4)}`.
/// Atom-level ID: `cf-{hash}.{index}`.
///
/// Same path always produces the same ID within a merge attempt.
fn assign_conflict_ids(conflicts: &[ConflictRecord]) -> Vec<ConflictWithId> {
    conflicts
        .iter()
        .map(|record| {
            let path_str = record.path.to_string_lossy();
            let hash = terseid::hash(path_str.as_bytes(), 4);
            let file_id = format!("cf-{hash}");
            let atom_ids: Vec<String> = (0..record.atoms.len())
                .map(|i| {
                    let idx = u32::try_from(i).unwrap_or(u32::MAX);
                    terseid::child_id(&file_id, idx)
                })
                .collect();
            ConflictWithId {
                id: file_id,
                record: record.clone(),
                atom_ids,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Resolution parsing and application
// ---------------------------------------------------------------------------

/// A resolution strategy for a conflict.
#[derive(Debug, Clone)]
enum Resolution {
    /// Keep a specific workspace's version (by name).
    Workspace(String),
    /// Use file content from the given path.
    Content(PathBuf),
}

/// Parse `--resolve ID=STRATEGY` strings into a map.
///
/// Valid formats:
/// - `cf-k7mx=alice` (use alice's version)
/// - `cf-k7mx=content:/path/to/file` (use file content)
/// - `cf-k7mx.0=alice` (atom-level: use alice's version for this region)
///
/// Any value that doesn't start with `content:` is treated as a workspace name.
/// Workspace name validation happens later in `apply_resolutions`.
fn parse_resolutions(raw: &[String]) -> Result<BTreeMap<String, Resolution>> {
    let mut map = BTreeMap::new();
    for entry in raw {
        let (id, strategy) = entry.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid --resolve format: '{entry}'\n  \
                 Expected: ID=WORKSPACE or ID=content:PATH\n  \
                 Examples: cf-k7mx=alice, cf-k7mx=content:/path/to/file"
            )
        })?;

        let id = id.trim();
        let strategy = strategy.trim();

        if !id.starts_with("cf-") {
            bail!(
                "Invalid conflict ID: '{id}'\n  \
                 Conflict IDs start with 'cf-' (e.g., cf-k7mx)"
            );
        }

        if strategy.is_empty() {
            bail!(
                "Empty resolution for '{id}'\n  \
                 Expected: ID=WORKSPACE or ID=content:PATH"
            );
        }

        let resolution = strategy.strip_prefix("content:").map_or_else(
            || Resolution::Workspace(strategy.to_string()),
            |path| Resolution::Content(PathBuf::from(path)),
        );

        map.insert(id.to_string(), resolution);
    }
    Ok(map)
}

/// Apply resolutions to conflicts, returning resolved file contents and remaining unresolved conflicts.
///
/// For file-level IDs: resolves the entire file.
/// For atom-level IDs: only ours/theirs supported — splices resolved atoms into the file.
#[allow(clippy::type_complexity)]
fn apply_resolutions(
    conflicts: &[ConflictWithId],
    resolutions: &BTreeMap<String, Resolution>,
    workspace_dirs: &BTreeMap<WorkspaceId, PathBuf>,
) -> Result<(BTreeMap<PathBuf, Vec<u8>>, Vec<ConflictWithId>)> {
    let mut resolved_contents: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    let mut remaining: Vec<ConflictWithId> = Vec::new();

    for conflict in conflicts {
        // Check for file-level resolution first
        if let Some(resolution) = resolutions.get(&conflict.id) {
            let content = resolve_file_content(resolution, &conflict.record, workspace_dirs)?;
            resolved_contents.insert(conflict.record.path.clone(), content);
            continue;
        }

        // Check for atom-level resolutions (all atoms must be resolved for the file to count)
        if !conflict.atom_ids.is_empty() {
            let mut all_atoms_resolved = true;
            let mut atom_resolutions: Vec<Option<&Resolution>> = Vec::new();
            for atom_id in &conflict.atom_ids {
                if let Some(res) = resolutions.get(atom_id) {
                    atom_resolutions.push(Some(res));
                } else {
                    all_atoms_resolved = false;
                    atom_resolutions.push(None);
                }
            }

            if all_atoms_resolved {
                let content = resolve_atoms(&conflict.record, &atom_resolutions)?;
                resolved_contents.insert(conflict.record.path.clone(), content);
                continue;
            }

            // Partial atom resolution: check if *any* atoms were targeted
            if atom_resolutions.iter().any(Option::is_some) {
                bail!(
                    "Partial atom resolution for {}: all atoms must be resolved together.\n  \
                     Atoms: {}",
                    conflict.id,
                    conflict.atom_ids.join(", ")
                );
            }
        }

        // No resolution for this conflict — it remains unresolved
        remaining.push(ConflictWithId {
            id: conflict.id.clone(),
            record: conflict.record.clone(),
            atom_ids: conflict.atom_ids.clone(),
        });
    }

    // Check for resolution IDs that don't match any conflict
    for res_id in resolutions.keys() {
        let matches_any = conflicts
            .iter()
            .any(|c| c.id == *res_id || c.atom_ids.iter().any(|a| a == res_id));
        if !matches_any {
            bail!(
                "Unknown conflict ID in --resolve: '{res_id}'\n  \
                 Valid IDs for this merge: {}",
                conflicts
                    .iter()
                    .map(|c| c.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    Ok((resolved_contents, remaining))
}

/// Error for `--resolve ID=<ws>` naming a side that carries no content.
///
/// bn-2jml: only suggests sides that actually carry content (the old message
/// offered every other side, including content-less ones that would fail the
/// same way), and explains D/F conflicts, whose directory-side entries never
/// carry content.
fn no_content_side_error(
    name: &str,
    side: &maw::merge::resolve::ConflictSide,
    record: &ConflictRecord,
) -> anyhow::Error {
    let mut with_content: Vec<String> = record
        .sides
        .iter()
        .filter(|s| s.content.is_some())
        .map(|s| s.workspace_id.to_string())
        .collect();
    with_content.dedup();
    let path = record.path.display();
    let try_line = if with_content.is_empty() {
        "Try: content:PATH (no side carries file content)".to_owned()
    } else {
        format!("Try: {} or content:PATH", with_content.join(", "))
    };

    if let ConflictReason::FileDirectory {
        dir_child_example, ..
    } = &record.reason
    {
        return anyhow::anyhow!(
            "Workspace '{name}' is on the DIRECTORY side of this D/F clash at {path} \
             (it has files under it, e.g. '{}'), so it has no file content to keep.\n  \
             Resolving with a file-side workspace keeps FILE {path} and drops the \
             directory-side files under it.\n  \
             {try_line}\n  \
             To keep the directory instead, delete or rename {path} in the file-side \
             workspace(s), commit, and re-merge.",
            dir_child_example.display()
        );
    }

    let why = if matches!(side.kind, ChangeKind::Deleted) {
        "deleted it"
    } else {
        "has no content for it"
    };
    anyhow::anyhow!("Workspace '{name}' {why} ({path}).\n  {try_line}")
}

/// Resolve a whole file using the given strategy.
fn resolve_file_content(
    resolution: &Resolution,
    record: &ConflictRecord,
    workspace_dirs: &BTreeMap<WorkspaceId, PathBuf>,
) -> Result<Vec<u8>> {
    match resolution {
        Resolution::Workspace(name) => {
            let ws_id = WorkspaceId::new(name)
                .map_err(|e| anyhow::anyhow!("Invalid workspace name '{name}': {e}"))?;
            let side = record
                .sides
                .iter()
                .find(|s| s.workspace_id == ws_id)
                .ok_or_else(|| {
                    let available: Vec<_> = record
                        .sides
                        .iter()
                        .map(|s| s.workspace_id.to_string())
                        .collect();
                    anyhow::anyhow!(
                        "Workspace '{name}' is not a side in this conflict.\n  \
                         Available: {}",
                        available.join(", ")
                    )
                })?;
            if side.content.is_none() {
                return Err(no_content_side_error(name, side, record));
            }
            // bn-28os: the chosen side's file, folded with every bystander
            // workspace's non-conflicting edit to the same path.
            maw::merge::apply_resolution::resolve_record_to_side(record, name)
                .map_err(|e| {
                    anyhow::anyhow!("Cannot resolve {} to '{name}': {e}", record.path.display())
                })?
                .ok_or_else(|| no_content_side_error(name, side, record))
        }
        Resolution::Content(path) => {
            // If path is relative, try resolving against each workspace dir
            let abs_path = if path.is_absolute() {
                path.clone()
            } else {
                // Try workspace dirs
                let mut found = None;
                for ws_dir in workspace_dirs.values() {
                    let candidate = ws_dir.join(path);
                    if candidate.exists() {
                        found = Some(candidate);
                        break;
                    }
                }
                found.unwrap_or_else(|| path.clone())
            };
            let content = std::fs::read(&abs_path).with_context(|| {
                format!(
                    "Could not read resolution file: {}\n  \
                     For content: strategy, provide an absolute path or a path relative to a workspace.",
                    abs_path.display()
                )
            })?;
            // bn-28os: user-supplied content is the user's call, but say so
            // when it drops a bystander workspace's non-conflicting edit.
            let missing = maw::merge::apply_resolution::bystanders_missing_from(record, &content);
            if !missing.is_empty() {
                eprintln!(
                    "WARNING: content:{} for {} does not include the non-conflicting edit(s) \
                     of {} to this file; those edits will not be merged.",
                    path.display(),
                    record.path.display(),
                    missing.join(", ")
                );
            }
            Ok(content)
        }
    }
}

/// Resolve individual atoms within a file, reconstructing the complete content.
///
/// Only workspace name strategies are supported at atom level (content:
/// requires whole-file). bn-34zv: delegates to
/// [`maw::merge::apply_resolution::resolve_record_atoms`], which resolves
/// the diff3 conflict blocks byte-exactly and keeps every clean edit outside
/// the conflicted regions (the old base splice joined lines and reverted
/// clean edits).
fn resolve_atoms(
    record: &ConflictRecord,
    atom_resolutions: &[Option<&Resolution>],
) -> Result<Vec<u8>> {
    let mut choices: Vec<&str> = Vec::with_capacity(record.atoms.len());
    for (i, res) in atom_resolutions.iter().enumerate() {
        match res {
            Some(Resolution::Workspace(name)) => choices.push(name.as_str()),
            Some(Resolution::Content(_)) => bail!(
                "Atom-level resolution only supports workspace names, not content:PATH.\n  \
                 For content: strategy, use the file-level ID."
            ),
            None => bail!(
                "Missing resolution for atom {i} of {}",
                record.path.display()
            ),
        }
    }
    maw::merge::apply_resolution::resolve_record_atoms(record, &choices).map_err(|e| {
        anyhow::anyhow!(
            "Cannot apply atom-level resolution for {}: {e}\n  \
             Use the file-level ID (cf-XXXX=<workspace>) or content:PATH instead.",
            record.path.display()
        )
    })
}

/// Patch the candidate tree with resolved file contents, producing a new commit OID.
///
/// Pure-gix pipeline (no `read-tree`/`update-index`/`write-tree`):
/// 1. Open the repo and resolve `candidate` to its tree OID via `read_commit`.
/// 2. Write each resolved file as a blob with `write_blob_with_path` (so LFS
///    smudge/clean semantics match the rest of the merge engine).
/// 3. `edit_tree(candidate_tree, &[Upsert ...])` produces a new tree OID.
/// 4. `create_commit` writes the new commit with the candidate's parent.
fn patch_candidate_tree(
    root: &Path,
    candidate: &GitOid,
    resolved: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<GitOid> {
    if resolved.is_empty() {
        return Ok(candidate.clone());
    }

    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;

    // 1. Resolve candidate commit → tree OID + parent.
    let candidate_git_oid: maw_git::GitOid =
        candidate
            .as_str()
            .parse()
            .map_err(|e: maw_git::OidParseError| {
                anyhow::anyhow!("invalid candidate OID '{}': {e}", candidate.as_str())
            })?;
    let candidate_commit = repo
        .read_commit(candidate_git_oid)
        .map_err(|e| anyhow::anyhow!("failed to read candidate commit {candidate}: {e}"))?;
    let candidate_tree = candidate_commit.tree_oid;

    // 2. Hash resolved contents as blobs and build the TreeEdit list.
    //
    // bn-1tl6: preserve the resolved path's existing mode. The candidate tree
    // already carries the (correct) mode for this path — it was produced by
    // the build phase from the now-mode-aware collect path. Hardcoding
    // `EntryMode::Blob` here silently demoted conflict-resolved executables
    // (100755) and symlinks (120000) to regular files (100644) in the
    // committed merge tree. Look the entry up in the candidate tree and reuse
    // its mode; fall back to `Blob` only if the path is absent there (a
    // genuinely new resolved path, which conflict resolution does not
    // normally produce — every conflicting path existed on at least one side).
    let mut edits: Vec<maw_git::TreeEdit> = Vec::with_capacity(resolved.len());
    for (path, content) in resolved {
        let path_str = path.to_string_lossy().to_string();
        let blob_oid = repo.write_blob_with_path(content, &path_str).map_err(|e| {
            anyhow::anyhow!(
                "Failed to hash resolved content for {}: {e}",
                path.display()
            )
        })?;
        let mode = repo
            .find_entry_at_path(candidate_tree, &path_str)
            .ok()
            .flatten()
            .map_or(maw_git::EntryMode::Blob, |(m, _oid)| m);
        edits.push(maw_git::TreeEdit::Upsert {
            path: path_str,
            mode,
            oid: blob_oid,
        });
    }

    // 3. Apply the edits to the candidate tree to produce a new tree OID.
    let new_tree_oid = repo
        .edit_tree(candidate_tree, &edits)
        .map_err(|e| anyhow::anyhow!("edit_tree failed: {e}"))?;

    // 4. commit-tree with the same parent as the candidate.
    let parent_spec = format!("{candidate}^");
    let parent_git_oid = repo
        .rev_parse(&parent_spec)
        .map_err(|e| anyhow::anyhow!("Failed to get candidate parent: {e}"))?;

    let new_commit_git_oid = repo
        .create_commit(
            new_tree_oid,
            &[parent_git_oid],
            "epoch: merge with conflict resolutions",
            None,
        )
        .map_err(|e| anyhow::anyhow!("commit-tree failed: {e}"))?;

    let new_commit_oid = new_commit_git_oid.to_string();
    GitOid::new(&new_commit_oid)
        .map_err(|e| anyhow::anyhow!("Invalid patched commit OID '{new_commit_oid}': {e}"))
}

/// JSON output for `maw ws conflicts <workspaces>`.
#[derive(Debug, Serialize)]
pub struct ConflictsOutput {
    /// "conflict" if conflicts found, "clean" if no conflicts.
    pub status: String,
    /// Workspaces checked.
    pub workspaces: Vec<String>,
    /// `true` if any conflicts were found.
    pub has_conflicts: bool,
    /// Number of conflicting files found.
    pub conflict_count: usize,
    /// Structured conflict details — one entry per conflicted file.
    ///
    /// Empty when `has_conflicts` is false.
    pub conflicts: Vec<ConflictJson>,
    /// Human-readable summary.
    pub message: String,
    /// What to do next (only meaningful when `has_conflicts` is true).
    pub to_fix: Option<String>,
}

// ---------------------------------------------------------------------------
// ConflictRecord → ConflictJson conversion
// ---------------------------------------------------------------------------

/// Map a workspace ID to a display name.
///
/// The synthetic `epoch-delta` workspace (injected for stale-workspace
/// conflict detection) is shown as `"epoch (previous merge)"` so agents
/// and humans understand it represents content from a prior merge, not an
/// actual workspace.
fn workspace_display_name(ws_id: &WorkspaceId) -> String {
    if ws_id.is_epoch_delta() {
        "epoch (previous merge)".to_string()
    } else {
        ws_id.as_str().to_string()
    }
}

/// Convert a `ConflictRecord` from the merge engine into a `ConflictJson`
/// suitable for structured JSON output.
///
/// This bridges the internal merge engine representation to the agent-facing
/// JSON format defined in §6.4 of the design doc.
///
/// When `id_info` is provided, the JSON includes conflict and atom IDs for
/// use with `--resolve`.
#[cfg(test)]
fn conflict_record_to_json(record: &ConflictRecord) -> ConflictJson {
    conflict_record_to_json_with_id(record, None, &[])
}

/// Map a `ConflictReason` to its JSON output fields:
/// `(conflict_type, reason_key, resolution_strategies, suggested_resolution)`.
fn conflict_reason_json_fields(
    reason: &ConflictReason,
) -> (&'static str, &'static str, Vec<String>, String) {
    match reason {
        ConflictReason::AddAddDifferent => (
            "add_add",
            "add_add",
            vec![
                "keep_one_side".to_string(),
                "merge_content_manually".to_string(),
            ],
            "Review both versions and choose one, or manually combine them into the file. \
             Both workspaces independently created this file — pick the canonical version \
             or merge both contributions."
                .to_string(),
        ),
        ConflictReason::ModifyDelete => (
            "modify_delete",
            "modify_delete",
            vec!["keep_modified".to_string(), "accept_deletion".to_string()],
            "Decide whether to keep the modified version or accept the deletion. \
             One workspace modified this file while another deleted it — \
             choose which intent should win."
                .to_string(),
        ),
        ConflictReason::Diff3Conflict => (
            "content",
            "content",
            vec![
                "edit_file_manually".to_string(),
                "keep_one_side".to_string(),
                "combine_changes".to_string(),
            ],
            "Edit the file to resolve overlapping changes from each workspace. \
             The `atoms` field identifies the exact lines/regions that conflict — \
             review each atom and decide how to combine the edits."
                .to_string(),
        ),
        ConflictReason::MissingBase => (
            "content",
            "missing_base",
            vec!["manual_resolution".to_string(), "keep_one_side".to_string()],
            "Base content is unavailable — inspect each workspace's version and \
             manually combine them into the desired result."
                .to_string(),
        ),
        ConflictReason::MissingContent => (
            "content",
            "missing_content",
            vec!["manual_resolution".to_string()],
            "File content is missing from one or more sides — inspect each \
             workspace's version and manually produce the correct result."
                .to_string(),
        ),
        ConflictReason::FileDirectory {
            file_side,
            dir_child_example,
        } => (
            "file_directory",
            "file_directory",
            vec![
                "rename_file".to_string(),
                "rename_directory".to_string(),
                "keep_one_side".to_string(),
            ],
            format!(
                "D/F clash: workspace '{file_side}' has a FILE at this path while another \
                 workspace has files under it as a directory (e.g. '{}'). \
                 Rename either the file or the directory-side files to resolve.",
                dir_child_example.display()
            ),
        ),
    }
}

/// Convert with optional conflict ID and atom IDs.
fn conflict_record_to_json_with_id(
    record: &ConflictRecord,
    id: Option<&str>,
    atom_ids: &[String],
) -> ConflictJson {
    let (conflict_type, reason_key, resolution_strategies, suggested_resolution) =
        conflict_reason_json_fields(&record.reason);

    // Extract workspace names from sides (with epoch-delta display name)
    let workspaces: Vec<String> = record
        .sides
        .iter()
        .map(|s| workspace_display_name(&s.workspace_id))
        .collect();

    // Convert sides to JSON-friendly form
    let sides: Vec<ConflictSideJson> = record
        .sides
        .iter()
        .map(|s| {
            let (content, is_binary) = s.content.as_ref().map_or((None, false), |bytes| {
                std::str::from_utf8(bytes)
                    .map_or((None, true), |text| (Some(text.to_string()), false))
            });
            ConflictSideJson {
                workspace: workspace_display_name(&s.workspace_id),
                change: s.kind.to_string(),
                content,
                is_binary,
            }
        })
        .collect();

    // Convert base content
    let (base_content, base_is_binary) = record.base.as_ref().map_or((None, false), |bytes| {
        std::str::from_utf8(bytes).map_or((None, true), |text| (Some(text.to_string()), false))
    });

    ConflictJson {
        id: id.map(String::from),
        conflict_type: conflict_type.to_string(),
        path: record.path.display().to_string(),
        reason: reason_key.to_string(),
        reason_description: record.reason.to_string(),
        workspaces,
        base_content,
        base_is_binary,
        sides,
        atoms: record.atoms.clone(),
        atom_ids: atom_ids.to_vec(),
        resolution_strategies,
        suggested_resolution,
    }
}

// ---------------------------------------------------------------------------
// Conflict reporting
// ---------------------------------------------------------------------------

/// Convert a [`ConflictRecord`] from the merge engine into a [`ConflictInfo`]
/// suitable for JSON output in [`CheckResult`].
///
/// Extracts:
/// - `path`: the conflicting file path.
/// - `reason`: human-readable conflict classification.
/// - `sides`: sorted list of workspace IDs that contributed conflicting edits.
/// - `line_start`/`line_end`: line range from the first diff3 atom, if available.
fn conflict_record_to_info(record: &ConflictRecord) -> ConflictInfo {
    let path = record.path.display().to_string();
    let reason = format!("{}", record.reason);

    let mut sides: Vec<String> = record
        .sides
        .iter()
        .map(|s| workspace_display_name(&s.workspace_id))
        .collect();
    sides.sort();

    // Extract line range from the first ConflictAtom if the base_region is Lines.
    let (line_start, line_end) = record
        .atoms
        .first()
        .and_then(|atom| {
            if let Region::Lines { start, end } = atom.base_region {
                Some((Some(start), Some(end)))
            } else {
                None
            }
        })
        .unwrap_or((None, None));

    ConflictInfo {
        path,
        reason,
        sides,
        line_start,
        line_end,
    }
}

/// Print detailed conflict information with terseid IDs and resolve commands.
fn print_conflict_report(conflicts_with_ids: &[ConflictWithId], ws_names: &[String], into: &str) {
    print_conflict_report_with_resolve(conflicts_with_ids, ws_names, into, None);
}

/// bn-yyx: persist the conflict surface + emit a `ConflictDetected` event.
///
/// This is the *load-bearing* call for the `ws_merge_structured_conflict`
/// friction reduction. After invocation, the agent can recall everything the
/// scrollback showed via:
///
/// - `cat .manifold/artifacts/merge/last-conflict.json`
/// - `maw merge last-conflict`
/// - `maw merge events`
///
/// — without re-issuing `maw ws merge`, which is the wasted-turn this fix
/// targets.
///
/// Both side-channel writes are *best-effort*: a full-disk or permission
/// error here MUST NOT regress merge correctness (Prime Invariant), so we
/// `let _ =` the results and continue. Tracing-level warnings make the
/// failure visible without changing exit codes.
fn persist_merge_conflict_surface(
    manifold_dir: &Path,
    sources: &[String],
    into: &str,
    conflicts_with_ids: &[ConflictWithId],
) {
    let conflict_ids: Vec<String> = conflicts_with_ids.iter().map(|c| c.id.clone()).collect();
    let paths: Vec<String> = conflicts_with_ids
        .iter()
        .map(|c| c.record.path.display().to_string())
        .collect();

    // Append the event log entry first — even if last-conflict write fails,
    // the event log still records that something happened.
    if let Err(e) = merge_events::append_event(
        manifold_dir,
        MergeEventKind::ConflictDetected {
            sources: sources.to_vec(),
            into: into.to_string(),
            conflict_count: conflict_ids.len(),
            conflict_ids: conflict_ids.clone(),
            paths,
        },
    ) {
        tracing::warn!("merge event log write failed: {e}");
    }

    // Persist the snapshot.
    let default_resolve_ws = sources.first().cloned().unwrap_or_default();
    let entries: Vec<LastConflictEntry> = conflicts_with_ids
        .iter()
        .map(|c| LastConflictEntry {
            id: c.id.clone(),
            path: c.record.path.display().to_string(),
            sides: c
                .record
                .sides
                .iter()
                .map(|s| s.workspace_id.as_str().to_string())
                .collect(),
            reason: format!("{}", c.record.reason),
        })
        .collect();
    let recovery_commands = merge_last_conflict::build_recovery_commands(
        sources,
        into,
        &conflict_ids,
        &default_resolve_ws,
    );
    let snapshot = LastConflict {
        schema_version: merge_last_conflict::LAST_CONFLICT_SCHEMA_VERSION,
        ts_unix_ms: merge_events::now_unix_ms(),
        sources: sources.to_vec(),
        into: into.to_string(),
        conflicts: entries,
        recovery_commands,
    };
    if let Err(e) = merge_last_conflict::write(manifold_dir, &snapshot) {
        tracing::warn!("last-conflict snapshot write failed: {e}");
    }
}

/// bn-yyx: best-effort emit of an `IntegrationStarted` event.
fn emit_integration_started(manifold_dir: &Path, sources: &[String], into: &str, check_only: bool) {
    if let Err(e) = merge_events::append_event(
        manifold_dir,
        MergeEventKind::IntegrationStarted {
            sources: sources.to_vec(),
            into: into.to_string(),
            check_only,
        },
    ) {
        tracing::warn!("merge event log write failed: {e}");
    }
}

/// bn-1du0: best-effort emit of a `MergeDriversApplied` event.
///
/// A driver rewrite throws away the textually merged content, so it belongs in
/// the same recall surface as conflicts: an agent that reads the event log can
/// see why the merged file matches neither side. No-op when no driver fired.
fn emit_merge_drivers_applied(
    manifold_dir: &Path,
    sources: &[String],
    into: &str,
    rewrites: &[maw::merge::build_phase::DriverRewrite],
) {
    if rewrites.is_empty() {
        return;
    }
    let paths: Vec<String> = rewrites
        .iter()
        .map(|r| r.path.display().to_string())
        .collect();
    let kinds: Vec<String> = rewrites.iter().map(|r| r.kind.to_string()).collect();
    let reasons: Vec<String> = rewrites
        .iter()
        .map(|r| r.reason.as_str().to_owned())
        .collect();
    if let Err(e) = merge_events::append_event(
        manifold_dir,
        MergeEventKind::MergeDriversApplied {
            sources: sources.to_vec(),
            into: into.to_string(),
            paths,
            kinds,
            reasons,
        },
    ) {
        tracing::warn!("merge event log write failed: {e}");
    }
}

/// bn-yyx: best-effort emit of an `IntegrationCompleted` event + clear the
/// persisted last-conflict snapshot (the merge succeeded, so the prior
/// conflict is no longer the "latest").
fn emit_integration_completed(
    manifold_dir: &Path,
    sources: &[String],
    into: &str,
    merge_commit: &str,
) {
    if let Err(e) = merge_events::append_event(
        manifold_dir,
        MergeEventKind::IntegrationCompleted {
            sources: sources.to_vec(),
            into: into.to_string(),
            merge_commit: merge_commit.to_string(),
        },
    ) {
        tracing::warn!("merge event log write failed: {e}");
    }
    if let Err(e) = merge_last_conflict::clear(manifold_dir) {
        tracing::warn!("last-conflict clear failed: {e}");
    }
}

/// bn-yyx: best-effort emit of an `IntegrationAborted` event.
fn emit_integration_aborted(manifold_dir: &Path, sources: &[String], into: &str, reason: &str) {
    if let Err(e) = merge_events::append_event(
        manifold_dir,
        MergeEventKind::IntegrationAborted {
            sources: sources.to_vec(),
            into: into.to_string(),
            reason: reason.to_string(),
        },
    ) {
        tracing::warn!("merge event log write failed: {e}");
    }
}

fn print_conflict_report_with_resolve(
    conflicts_with_ids: &[ConflictWithId],
    ws_names: &[String],
    into: &str,
    prebuilt_resolve_args: Option<&[String]>,
) {
    println!();
    println!("BUILD: {} conflict(s) detected.", conflicts_with_ids.len());
    // bn-yyx: anti-retry cue — point the agent at the *recall* verbs FIRST
    // so the next call lands on `maw merge last-conflict` / `maw ws conflicts`
    // / `maw merge events` rather than another `maw ws merge`. Re-issuing the
    // same merge is the wasted-turn the friction cluster attributes; making
    // the alternative more visible than the doomed retry is the fix.
    println!();
    println!("IMPORTANT: do NOT re-run `maw ws merge` to re-discover this");
    println!("conflict — it is recorded out-of-band. Recall it via:");
    let ws_args_for_recall = ws_names.join(" ");
    println!("  maw merge last-conflict                    # full surface (text)");
    println!("  maw merge last-conflict --format json      # machine-parseable");
    println!("  maw merge events --since-last-attempt      # event log tail");
    println!("  maw ws conflicts {ws_args_for_recall} --format json   # re-derive via engine");
    println!();

    for c in conflicts_with_ids {
        let reason = format!("{}", c.record.reason);
        let ws_list: Vec<String> = c
            .record
            .sides
            .iter()
            .map(|s| workspace_display_name(&s.workspace_id))
            .collect();
        println!("  {:<10} {:<40} {}", c.id, c.record.path.display(), reason);
        println!("           Workspaces: {}", ws_list.join(", "));

        // Show content snippets from each side (up to 5 lines each)
        for side in &c.record.sides {
            if let Some(ref content) = side.content {
                let text = String::from_utf8_lossy(content);
                let lines: Vec<&str> = text.lines().collect();
                let preview_lines = 5;
                let truncated = lines.len() > preview_lines;
                let shown: Vec<&str> = lines.iter().take(preview_lines).copied().collect();
                let label = workspace_display_name(&side.workspace_id);
                println!("           [{label}]:");
                for line in &shown {
                    println!("             {line}");
                }
                if truncated {
                    println!(
                        "             ... ({} more lines)",
                        lines.len() - preview_lines
                    );
                }
            }
        }

        if !c.atom_ids.is_empty() {
            println!("           Atoms:");
            for (i, atom) in c.record.atoms.iter().enumerate() {
                let atom_id = &c.atom_ids[i];
                let region_desc = match atom.base_region {
                    Region::Lines { start, end } => format!("lines {start}-{end}"),
                    _ => "region".to_string(),
                };
                let reason_desc = atom.reason.description();
                println!("             {atom_id:<14} {region_desc:<16} {reason_desc}");
            }
        }
        println!();
    }

    // Build the resolve command template
    let ws_args = ws_names.join(" ");
    let default_ws = ws_names.first().map_or("WORKSPACE", |s| s.as_str());
    let resolve_args_owned: Vec<String> = if prebuilt_resolve_args.is_some() {
        Vec::new()
    } else {
        conflicts_with_ids
            .iter()
            .map(|c| format!("--resolve {}={default_ws}", c.id))
            .collect()
    };
    let resolve_args = prebuilt_resolve_args.unwrap_or(resolve_args_owned.as_slice());
    println!("To resolve, re-run with --resolve:");
    println!(
        "  maw ws merge {} --into {} {} --message {}",
        ws_args,
        into,
        resolve_args.join(" "),
        conflict_retry_message(into)
    );
    println!();
    let default_ws = ws_names.first().map_or("WORKSPACE", |s| s.as_str());
    println!("Or resolve all at once:");
    println!(
        "  maw ws merge {ws_args} --into {into} --resolve-all={default_ws} --message {}",
        conflict_retry_message(into)
    );
    println!();
    println!("Options:  ID=WORKSPACE | ID=content:PATH");
    println!();
    println!("To inspect full content:  maw ws conflicts {ws_args} --format json");
    println!("Or edit files in a workspace, commit, and re-merge.");
}

fn conflict_retry_message(into_target: &str) -> String {
    let sanitized: String = into_target
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("fix:resolve-merge-conflicts-into-{sanitized}")
}

/// Run pre-merge or post-merge hook commands from .maw.toml.
fn run_hooks(hooks: &[String], hook_type: &str, root: &Path, abort_on_failure: bool) -> Result<()> {
    if hooks.is_empty() {
        return Ok(());
    }

    println!("Running {hook_type} hooks...");

    for (i, cmd) in hooks.iter().enumerate() {
        println!("  [{}/{}] {cmd}", i + 1, hooks.len());

        let output = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(root)
            .output()
            .with_context(|| format!("Failed to execute hook command: {cmd}"))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stdout.trim().is_empty() {
            for line in stdout.lines() {
                println!("      {line}");
            }
        }
        if !stderr.trim().is_empty() {
            for line in stderr.lines() {
                eprintln!("      {line}");
            }
        }

        if !output.status.success() {
            let exit_code = output.status.code().unwrap_or(-1);
            if abort_on_failure {
                bail!(
                    "{hook_type} hook failed (exit code {exit_code}): {cmd}\n  \
                     Merge aborted. Fix the issue and try again."
                );
            }
            eprintln!("  WARNING: {hook_type} hook failed (exit code {exit_code}): {cmd}");
        }
    }

    println!("{hook_type} hooks complete.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Merge check (pre-flight)
// ---------------------------------------------------------------------------

/// Structured information about one conflict detected during a merge check.
///
/// Included in [`CheckResult::conflicts`] for JSON output. Each record
/// identifies the conflicting file, the reason, and the workspace sides
/// that produced incompatible edits. When diff3 atom data is available,
/// `line_start` and `line_end` narrow the conflict to a line range.
#[derive(Debug, Serialize)]
pub struct ConflictInfo {
    /// Path of the conflicting file, relative to the repo root.
    pub path: String,
    /// Human-readable conflict reason (e.g. "overlapping edits (diff3 conflict)").
    pub reason: String,
    /// Workspace IDs that contributed conflicting edits, sorted alphabetically.
    pub sides: Vec<String>,
    /// First line of the conflict region (1-indexed, inclusive), if known.
    pub line_start: Option<u32>,
    /// One past the last line of the conflict region (exclusive), if known.
    pub line_end: Option<u32>,
}

/// Result of a merge check — structured for JSON output.
#[derive(Debug, Serialize)]
pub struct CheckResult {
    pub ready: bool,
    /// Structured conflict records. One entry per conflicting path.
    pub conflicts: Vec<ConflictInfo>,
    pub stale: bool,
    pub workspace: CheckWorkspaceInfo,
    pub description: String,
    /// Number of commits on the target branch that are NOT in the maw epoch
    /// (out-of-maw commits made directly on trunk, e.g. a plain `git commit`
    /// or `git pull`). The epoch ref lags the branch tip by this many commits.
    /// The real merge absorbs them automatically, but `--check` surfaces the
    /// count so the divergence isn't silent (bn-1huu). `0` when the epoch is
    /// at the branch tip or the relationship isn't a clean fast-forward.
    #[serde(default)]
    pub trunk_ahead: u32,
    /// Uncommitted tracked files in the trunk/default workspace at check time.
    /// Informational only — never blocks the merge. Surfaced so a dirty-trunk
    /// merge (which preserves and replays these files, pinning a recovery
    /// snapshot) is not a silent surprise (bn-1xmk).
    #[serde(default)]
    pub dirty_trunk_files: Vec<String>,
    /// Epoch-vs-branch drift classification (kebab-case slug: `in-sync`,
    /// `ff-absorbable`, `ff-blocked`, `diverged`), computed via
    /// [`super::epoch_drift::classify_drift`] when this check would update
    /// the epoch. `None` when the check doesn't touch the epoch (a
    /// change-branch target) or classification wasn't available (e.g. the
    /// epoch ref is unset). Drives the `--check` NOTE wording (bn-3eew):
    /// `ff-absorbable` is informational (the merge auto-absorbs it safely);
    /// `ff-blocked` / `diverged` are a real warning pointing at
    /// `maw epoch sync` / `maw doctor --repair`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_classification: Option<String>,
}

/// Workspace info included in check result.
#[derive(Debug, Serialize)]
pub struct CheckWorkspaceInfo {
    pub name: String,
    pub change_id: String,
}

/// Count commits on the target branch that are ahead of the maw epoch — i.e.
/// out-of-maw commits made directly on trunk that left `refs/manifold/epoch/current`
/// lagging the branch tip (bn-1huu). Best-effort: returns `0` on any read/parse
/// failure (never blocks the check), and only counts when the epoch is a strict
/// ancestor of the branch tip (a clean fast-forward — the absorb case); a forked
/// or unrelated epoch is not "N ahead".
fn trunk_commits_ahead_of_epoch(root: &Path, branch_tip: &maw_core::model::types::GitOid) -> u32 {
    let Ok(Some(epoch_oid)) = maw_core::refs::read_epoch_current(root) else {
        return 0;
    };
    if epoch_oid.as_str() == branch_tip.as_str() {
        return 0;
    }
    let Ok(repo) = super::ff_absorb::open_repo(root) else {
        return 0;
    };
    let (Ok(epoch_git), Ok(branch_git)) = (
        epoch_oid.as_str().parse::<maw_git::GitOid>(),
        branch_tip.as_str().parse::<maw_git::GitOid>(),
    ) else {
        return 0;
    };
    // Only the clean fast-forward case (epoch strictly behind branch) is a
    // meaningful "trunk is N ahead" — that's exactly what the merge absorbs.
    match super::ff_absorb::is_strict_ancestor(&repo, &epoch_git, &branch_git) {
        Ok(true) => repo
            .count_commits_between(epoch_git, branch_git)
            .unwrap_or(0),
        _ => 0,
    }
}

pub fn json_not_ready_result(workspaces: &[String], reason: impl Into<String>) -> CheckResult {
    let reason = reason.into();
    let stale = reason.contains(" is stale (behind current epoch)")
        || reason.contains("Stale workspaces cannot be merged/planned");
    CheckResult {
        ready: false,
        conflicts: if stale {
            Vec::new()
        } else {
            vec![ConflictInfo {
                path: String::new(),
                reason,
                sides: Vec::new(),
                line_start: None,
                line_end: None,
            }]
        },
        stale,
        workspace: CheckWorkspaceInfo {
            name: workspaces.first().cloned().unwrap_or_default(),
            change_id: String::new(),
        },
        description: String::new(),
        trunk_ahead: 0,
        dirty_trunk_files: Vec::new(),
        drift_classification: None,
    }
}

fn stale_merge_sources(workspaces: &[String]) -> Result<Vec<String>> {
    let stale_all = super::check_stale_workspaces()?;
    let stale_set: BTreeSet<String> = stale_all.into_iter().collect();
    let stale = workspaces
        .iter()
        .filter(|ws| stale_set.contains((*ws).as_str()))
        .cloned()
        .collect::<Vec<_>>();
    Ok(stale)
}

fn stale_merge_block_message(stale_sources: &[String]) -> String {
    if stale_sources.len() == 1 {
        let ws = &stale_sources[0];
        return format!(
            "Workspace '{ws}' is stale (behind current epoch).\n  \
             To fix: maw ws sync {ws}\n  \
             Persistent workspace alternative: maw ws advance {ws}"
        );
    }

    let list = stale_sources.join(", ");
    format!(
        "Stale workspaces cannot be merged/planned: {list}.\n  \
         To fix: run `maw ws sync <workspace>` for each stale workspace (or `maw ws advance <workspace>` for persistent workspaces), then retry."
    )
}

/// Pre-flight merge check using the new merge engine.
///
/// Runs PREPARE + BUILD without COMMIT to detect conflicts.
/// Returns a `CheckResult` with structured info.
pub fn check_merge(
    workspaces: &[String],
    format: OutputFormat,
    target_workspace: &str,
    target_branch: &str,
    target_change_id: Option<&str>,
    target_updates_epoch: bool,
    force: bool,
) -> Result<()> {
    // bn-yyx: anchor the event log even on dry-run checks so the agent can
    // bound `maw merge events --since` to the latest attempt.
    if let Ok(root) = repo_root() {
        let manifold_dir =
            maw_core::model::layout::LayoutFlavor::detect_with_env(&root).manifold_dir(&root);
        let into_display = target_change_id.unwrap_or(target_workspace).to_string();
        emit_integration_started(&manifold_dir, workspaces, &into_display, true);
    }

    let result = match check_merge_result_for_target(
        workspaces,
        target_workspace,
        target_branch,
        target_change_id,
        target_updates_epoch,
        force,
    ) {
        Ok(result) => result,
        Err(err) if format == OutputFormat::Json => {
            json_not_ready_result(workspaces, err.to_string())
        }
        Err(err) => return Err(err),
    };

    // bn-yyx: if the check surfaced conflicts, persist them so the agent can
    // recall via `maw merge last-conflict` instead of re-running the check.
    if !result.ready
        && !result.conflicts.is_empty()
        && !result.stale
        && let Ok(root) = repo_root()
    {
        let manifold_dir =
            maw_core::model::layout::LayoutFlavor::detect_with_env(&root).manifold_dir(&root);
        let into_display = target_change_id.unwrap_or(target_workspace).to_string();
        // Derive the same `cf-<hash>` terseid `assign_conflict_ids` uses for
        // full merges — so a `--check` snapshot and a follow-up real merge
        // produce stable IDs for the same path.
        let conflict_ids: Vec<String> = result
            .conflicts
            .iter()
            .map(|c| {
                if c.path.is_empty() {
                    "cf-check".to_string()
                } else {
                    format!("cf-{}", terseid::hash(c.path.as_bytes(), 4))
                }
            })
            .collect();
        let paths: Vec<String> = result.conflicts.iter().map(|c| c.path.clone()).collect();
        if let Err(e) = merge_events::append_event(
            &manifold_dir,
            MergeEventKind::ConflictDetected {
                sources: workspaces.to_vec(),
                into: into_display.clone(),
                conflict_count: conflict_ids.len(),
                conflict_ids: conflict_ids.clone(),
                paths,
            },
        ) {
            tracing::warn!("merge event log write failed: {e}");
        }
        let entries: Vec<LastConflictEntry> = result
            .conflicts
            .iter()
            .enumerate()
            .map(|(i, c)| LastConflictEntry {
                id: conflict_ids[i].clone(),
                path: c.path.clone(),
                sides: c.sides.clone(),
                reason: c.reason.clone(),
            })
            .collect();
        let default_resolve_ws = workspaces.first().cloned().unwrap_or_default();
        let recovery_commands = merge_last_conflict::build_recovery_commands(
            workspaces,
            &into_display,
            &conflict_ids,
            &default_resolve_ws,
        );
        let snapshot = LastConflict {
            schema_version: merge_last_conflict::LAST_CONFLICT_SCHEMA_VERSION,
            ts_unix_ms: merge_events::now_unix_ms(),
            sources: workspaces.to_vec(),
            into: into_display,
            conflicts: entries,
            recovery_commands,
        };
        if let Err(e) = merge_last_conflict::write(&manifold_dir, &snapshot) {
            tracing::warn!("last-conflict snapshot write failed: {e}");
        }
    }

    output_check_result(&result, format)
}

fn check_not_ready_reason(result: &CheckResult) -> String {
    if result.stale {
        let ws = &result.workspace.name;
        return format!(
            "workspace '{ws}' is stale; run `maw ws sync {ws}` (or `maw ws advance {ws}` if persistent) and retry"
        );
    }

    if let Some(conflict) = result.conflicts.first() {
        if conflict.path.is_empty() {
            return conflict.reason.clone();
        }
        return format!("conflict at '{}': {}", conflict.path, conflict.reason);
    }

    "not ready".to_owned()
}

/// Run a merge pre-flight check and return the structured result.
///
/// This is the workhorse behind `maw ws merge --check`. It runs PREPARE + BUILD
/// without COMMIT to detect conflicts. Also used by `maw ws list --check` to
/// annotate merge-ready workspaces with conflict counts.
pub fn check_merge_result(workspaces: &[String]) -> Result<CheckResult> {
    let root = repo_root()?;
    let maw_config = MawConfig::load(&root)?;
    let default_ws = maw_config.default_workspace().to_owned();
    let default_branch = maw_config.branch().to_owned();
    check_merge_result_for_target(workspaces, &default_ws, &default_branch, None, true, false)
}

/// List uncommitted *tracked* file changes in a workspace (modified/added/
/// deleted/renamed — not untracked), excluding admin/git trees. Best-effort:
/// returns empty on any error. Feeds `merge --check`'s informational
/// dirty-trunk reporting (bn-1xmk).
fn list_dirty_trunk_tracked_files(ws_path: &Path) -> Vec<String> {
    let Ok(repo) = maw_git::GixRepo::open(ws_path) else {
        return Vec::new();
    };
    let Ok(entries) = repo.status_head_to_worktree() else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|e| !matches!(e.status, maw_git::FileStatus::Untracked))
        .map(|e| e.path)
        .filter(|p| {
            let first = p.split('/').next().unwrap_or("");
            !matches!(first, ".maw" | "repo.git" | ".manifold" | ".git")
        })
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "merge check path mirrors the prepare/build pipeline for diagnostics"
)]
fn check_merge_result_for_target(
    workspaces: &[String],
    target_workspace: &str,
    target_branch: &str,
    _target_change_id: Option<&str>,
    target_updates_epoch: bool,
    force: bool,
) -> Result<CheckResult> {
    if workspaces.is_empty() {
        bail!("No workspaces specified for --check");
    }
    for ws in workspaces {
        super::refuse_quarantine_operand(ws, "maw ws merge")?;
    }

    let root = repo_root()?;
    let maw_config = MawConfig::load(&root)?;
    let default_ws = maw_config.default_workspace();
    let backend = get_backend()?;
    let branch_ref = format!("refs/heads/{target_branch}");
    let branch_before_oid = maw_core::refs::read_ref(&root, &branch_ref)?.ok_or_else(|| {
        anyhow::anyhow!(
            "Target branch '{target_branch}' does not exist.\n  To fix: create the branch first or repair change metadata, then retry."
        )
    })?;

    // Reject merging the target workspace itself.
    if workspaces.iter().any(|ws| ws == target_workspace) {
        if target_workspace == default_ws {
            bail!("Cannot merge the default workspace — it is the merge target, not a source.");
        }
        bail!(
            "Cannot merge target workspace '{target_workspace}' as a source — it is the merge destination."
        );
    }

    let sources: Vec<WorkspaceId> = workspaces
        .iter()
        .map(|ws| WorkspaceId::new(ws).map_err(|e| anyhow::anyhow!("{e}")))
        .collect::<Result<Vec<_>>>()?;

    let mut workspace_dirs = BTreeMap::new();
    for ws_id in &sources {
        let ws_path = backend.workspace_path(ws_id);
        if !ws_path.exists() {
            // bn-3fhj: distinct MISSING diagnostic for workspaces whose
            // worktree dir was deleted while registry/metadata still
            // advertises them. Surfaces the same recovery hint as `ws list`.
            bail!(
                "MISSING: workspace '{}' worktree dir is gone from disk at {}\n  \
                 The CLI registry still references this workspace.\n  \
                 Fix: maw ws destroy {} --force\n  \
                 Then: maw ws list",
                ws_id,
                ws_path.display(),
                ws_id
            );
        }
        workspace_dirs.insert(ws_id.clone(), ws_path);
    }

    if target_updates_epoch {
        guard_unbound_sources_against_active_change_ancestry(
            &root,
            target_branch,
            workspaces,
            &workspace_dirs,
        )?;
    }

    // Check staleness
    let stale_sources = stale_merge_sources(workspaces)?;
    let is_stale = !stale_sources.is_empty();

    let primary_ws = &workspaces[0];
    let ws_info = CheckWorkspaceInfo {
        name: primary_ws.clone(),
        change_id: String::new(),
    };

    // bn-1huu: detect out-of-maw commits on trunk (epoch ref lagging the
    // branch tip). Only meaningful when this merge advances the epoch
    // (default-branch merge); change-branch merges don't track the epoch.
    let trunk_ahead = if target_updates_epoch {
        trunk_commits_ahead_of_epoch(&root, &branch_before_oid)
    } else {
        0
    };

    // bn-3eew: classify epoch/branch drift so --check can distinguish
    // "safe, will auto-absorb" from "needs coordination" instead of always
    // printing the same scolding NOTE. Best-effort: any classification
    // failure (or a check that doesn't touch the epoch) leaves this `None`,
    // and the text renderer falls back to the original neutral wording.
    let drift_classification = if target_updates_epoch {
        super::epoch_drift::classify_drift(&root, target_branch, &backend)
            .ok()
            .flatten()
            .map(|report| report.kind.slug().replace('_', "-"))
    } else {
        None
    };

    // bn-1xmk: surface (informational, never blocking) any uncommitted tracked
    // files in the trunk/default workspace. A dirty-trunk merge preserves and
    // replays these and pins a recovery snapshot; listing them here makes that
    // non-silent.
    let dirty_trunk_files = WorkspaceId::new(default_ws)
        .ok()
        .map(|id| backend.workspace_path(&id))
        .map(|p| list_dirty_trunk_tracked_files(&p))
        .unwrap_or_default();

    if is_stale {
        return Ok(CheckResult {
            ready: false,
            conflicts: Vec::new(),
            stale: true,
            workspace: ws_info,
            description: String::new(),
            trunk_ahead,
            dirty_trunk_files,
            drift_classification,
        });
    }

    // bn-qw4i: apply the same source-conflict precondition the real merge
    // applies. Without this, `--check` would report "Ready to merge" for a
    // workspace whose HEAD still carries unresolved structured conflicts,
    // and the actual merge would then refuse. `--check` must be a faithful
    // dry-run: same gates, same diagnostics. Mirror the `--force` bypass
    // semantics exactly (sidecar gate bypassable; HEAD-tree tripwire is
    // not).
    if let Err(err) =
        assert_sources_clean_for_merge(&root, workspaces, &workspace_dirs, force, target_workspace)
    {
        return Ok(CheckResult {
            ready: false,
            conflicts: vec![ConflictInfo {
                path: String::new(),
                reason: err.to_string(),
                sides: Vec::new(),
                line_start: None,
                line_end: None,
            }],
            stale: false,
            workspace: ws_info,
            description: String::new(),
            trunk_ahead,
            dirty_trunk_files,
            drift_classification,
        });
    }

    // Try a BUILD phase to detect conflicts (don't COMMIT)
    let manifold_dir =
        maw_core::model::layout::LayoutFlavor::detect_with_env(&root).manifold_dir(&root);
    let temp_check_dir = tempfile::Builder::new()
        .prefix("check-tmp-")
        .tempdir_in(&manifold_dir)
        .context("Failed to create temp dir for merge check")?;
    let check_dir = temp_check_dir.path().to_path_buf();

    // Run PREPARE in the temp dir
    let prepare_result = run_prepare_phase(&root, &check_dir, &sources, &workspace_dirs);

    // Clean up temp dir
    drop(temp_check_dir);

    match prepare_result {
        Ok(_frozen) => {
            // PREPARE succeeded, now try BUILD
            let temp_build_dir = tempfile::Builder::new()
                .prefix("build-tmp-")
                .tempdir_in(&manifold_dir)
                .context("Failed to create temp dir for build check")?;
            let build_dir = temp_build_dir.path().to_path_buf();
            let frozen = run_prepare_phase(&root, &build_dir, &sources, &workspace_dirs)
                .context("prepare phase failed for build check")?;

            let merge_base_epoch = if target_updates_epoch {
                frozen.epoch
            } else {
                EpochId::new(branch_before_oid.as_str()).map_err(|e| {
                    anyhow::anyhow!(
                        "invalid target branch base OID '{}': {e}",
                        branch_before_oid.as_str()
                    )
                })?
            };
            record_merge_target_context(
                &build_dir,
                target_branch,
                (!target_updates_epoch).then_some(&merge_base_epoch),
                None,
            )
            .context("failed to persist merge target context for check")?;

            let build_result = run_build_phase(&root, &build_dir, &backend);
            drop(temp_build_dir);

            match build_result {
                Ok(output) => {
                    let mut conflicts: Vec<ConflictInfo> = output
                        .conflicts
                        .iter()
                        .map(conflict_record_to_info)
                        .collect();
                    // Keep `--check` faithful to the real merge. The
                    // append-only gate runs after BUILD against the candidate
                    // tree, so a clean textual merge can still be blocked by
                    // policy. Before this check, preflight reported ready and
                    // the immediately following real merge refused.
                    if conflicts.is_empty() {
                        let policy_result =
                            ManifoldConfig::load_for_manifold_dir(&root, &manifold_dir)
                                .map(|resolved| resolved.config)
                                .map_err(|error| anyhow::anyhow!("{error}"))
                                .and_then(|config| {
                                    assert_append_only_preserved(
                                        &root,
                                        &config.merge.append_only,
                                        &merge_base_epoch,
                                        &output,
                                        force,
                                    )
                                    .map(|_| ())
                                });
                        if let Err(error) = policy_result {
                            conflicts.push(ConflictInfo {
                                path: String::new(),
                                reason: format!("append-only check failed: {error}"),
                                sides: Vec::new(),
                                line_start: None,
                                line_end: None,
                            });
                        }
                    }
                    let ready = conflicts.is_empty();
                    Ok(CheckResult {
                        ready,
                        conflicts,
                        stale: false,
                        workspace: ws_info,
                        description: String::new(),
                        trunk_ahead,
                        dirty_trunk_files,
                        drift_classification,
                    })
                }
                Err(e) => Ok(CheckResult {
                    ready: false,
                    conflicts: vec![ConflictInfo {
                        path: String::new(),
                        reason: format!("build failed: {e}"),
                        sides: Vec::new(),
                        line_start: None,
                        line_end: None,
                    }],
                    stale: false,
                    workspace: ws_info,
                    description: String::new(),
                    trunk_ahead,
                    dirty_trunk_files,
                    drift_classification,
                }),
            }
        }
        Err(e) => Ok(CheckResult {
            ready: false,
            conflicts: vec![ConflictInfo {
                path: String::new(),
                reason: format!("prepare failed: {e}"),
                sides: Vec::new(),
                line_start: None,
                line_end: None,
            }],
            stale: false,
            workspace: ws_info,
            description: String::new(),
            trunk_ahead,
            dirty_trunk_files,
            drift_classification,
        }),
    }
}

/// Output the check result in the requested format.
#[expect(
    clippy::single_match_else,
    reason = "JSON vs. human rendering reads clearly as a match; the human arm is long"
)]
fn output_check_result(result: &CheckResult, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!("{}", format.serialize(result)?);
        }
        _ => {
            if result.ready {
                println!("[OK] Ready to merge");
                println!("  Workspace: {}", result.workspace.name);
                if !result.description.is_empty() {
                    println!("  Description: {}", result.description);
                }
                if result.trunk_ahead > 0 {
                    // bn-1huu / bn-3eew: the epoch lags the branch tip by
                    // out-of-maw commits (a direct `git commit`/`git pull`
                    // on trunk). Real merges already auto-absorb this when
                    // it's a safe fast-forward (`merge.auto_absorb_ff`,
                    // default true). Match the tone to that reality instead
                    // of always scolding: `ff-absorbable` is purely
                    // informational (nothing for the agent to do); anything
                    // else (`ff-blocked`, or classification unavailable) is
                    // a real warning that needs coordination before the
                    // epoch can safely move.
                    let n = result.trunk_ahead;
                    let plural = if n == 1 { "" } else { "s" };
                    match result.drift_classification.as_deref() {
                        Some("ff-absorbable") => {
                            println!(
                                "  NOTE: trunk is {n} commit{plural} ahead of the epoch (will be absorbed automatically when you merge)."
                            );
                        }
                        Some("ff-blocked") => {
                            println!(
                                "  WARNING: trunk is {n} commit{plural} ahead of the epoch, but an in-flight workspace touches the same paths — the epoch can't auto-advance safely."
                            );
                            println!(
                                "  To reconcile: resolve or merge the blocking workspace(s) first, then retry. Or force it: maw epoch sync / maw doctor --repair"
                            );
                        }
                        _ => {
                            // `diverged`, or classification unavailable
                            // (e.g. epoch ref unset, read error): fall back
                            // to the original neutral-but-cautious wording
                            // rather than guessing a tone.
                            println!(
                                "  NOTE: trunk has {n} commit{plural} not made through maw; the epoch is behind the branch tip."
                            );
                            println!(
                                "  The merge will absorb them into the epoch. To reconcile first: maw epoch sync"
                            );
                        }
                    }
                }
            } else if result.stale {
                println!(
                    "[BLOCKED] Workspace is behind the current epoch — another merge advanced repository state since this workspace was created."
                );
                println!(
                    "  Run `maw ws sync {}` to rebase onto the latest epoch, then retry the merge.",
                    result.workspace.name
                );
            } else if result.conflicts.is_empty() {
                println!("[BLOCKED] Merge check failed");
            } else {
                println!(
                    "[BLOCKED] Merge would produce {} conflict(s):",
                    result.conflicts.len()
                );
                for c in &result.conflicts {
                    if c.path.is_empty() {
                        println!("  E {}", c.reason);
                    } else {
                        let sides = if c.sides.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", c.sides.join(", "))
                        };
                        let loc = match (c.line_start, c.line_end) {
                            (Some(s), Some(e)) => format!(" lines {s}..{e}"),
                            _ => String::new(),
                        };
                        println!("  C {}{loc}{sides}: {}", c.path, c.reason);
                    }
                }
            }

            // bn-1xmk: informational dirty-trunk notice (never blocking). The
            // merge will preserve and replay these files and pin a recovery
            // snapshot; surfacing them here removes the surprise.
            if !result.dirty_trunk_files.is_empty() {
                let n = result.dirty_trunk_files.len();
                let plural = if n == 1 { "" } else { "s" };
                println!(
                    "  NOTE: {n} uncommitted tracked trunk file{plural} will be preserved and replayed across the merge (a recovery snapshot is pinned):"
                );
                for f in &result.dirty_trunk_files {
                    println!("    {f}");
                }
            }
        }
    }

    if result.ready {
        Ok(())
    } else {
        bail!("merge check: {}", check_not_ready_reason(result))
    }
}

// ---------------------------------------------------------------------------
// Plan merge (--plan [--json])
// ---------------------------------------------------------------------------

/// Run the merge pipeline (PREPARE → BUILD → VALIDATE) without committing.
///
/// Produces a deterministic `MergePlan` JSON describing what the merge *would*
/// do. No refs are updated, no epoch is advanced. Artifacts are written to
/// `.manifold/artifacts/`.
#[expect(
    clippy::too_many_lines,
    reason = "plan command emits a complete dry-run artifact in one flow"
)]
pub fn plan_merge(
    workspaces: &[String],
    format: OutputFormat,
    target_workspace: &str,
    target_branch: &str,
    _target_change_id: Option<&str>,
    target_updates_epoch: bool,
) -> Result<()> {
    if workspaces.is_empty() {
        bail!("No workspaces specified for --plan");
    }
    for ws in workspaces {
        super::refuse_quarantine_operand(ws, "maw ws merge")?;
    }

    let stale_sources = stale_merge_sources(workspaces)?;
    if !stale_sources.is_empty() {
        bail!("{}", stale_merge_block_message(&stale_sources));
    }

    let root = repo_root()?;
    let maw_config = MawConfig::load(&root)?;
    let default_ws = maw_config.default_workspace();
    let backend = get_backend()?;

    let branch_ref = format!("refs/heads/{target_branch}");
    let branch_before_oid = maw_core::refs::read_ref(&root, &branch_ref)?.ok_or_else(|| {
        anyhow::anyhow!(
            "Target branch '{target_branch}' does not exist.\n  To fix: create the branch first or repair change metadata, then retry."
        )
    })?;

    if workspaces.iter().any(|ws| ws == target_workspace) {
        if target_workspace == default_ws {
            bail!(
                "Cannot plan a merge of the default workspace — it is the merge target, not a source."
            );
        }
        bail!(
            "Cannot plan target workspace '{target_workspace}' as a source — it is the merge destination."
        );
    }

    let manifold_dir =
        maw_core::model::layout::LayoutFlavor::detect_with_env(&root).manifold_dir(&root);
    // bn-ila3: `[merge.validation]` may also come from `.maw.toml`.
    let manifold_config = super::load_manifold_config_layered(&root, &manifold_dir)?;
    let sources = parse_workspace_ids(workspaces)?;
    validate_workspace_dirs(&sources, &backend)?;
    let workspace_dirs = workspace_dirs_map(&sources, &backend);

    if target_updates_epoch {
        guard_unbound_sources_against_active_change_ancestry(
            &root,
            target_branch,
            workspaces,
            &workspace_dirs,
        )?;
    }

    // PREPARE → COLLECT → PARTITION → BUILD
    let frozen = run_prepare_phase(&root, &manifold_dir, &sources, &workspace_dirs)
        .map_err(|e| anyhow::anyhow!("PREPARE failed: {e}"))?;
    let patch_sets = collect_snapshots(&root, &backend, &sources)
        .map_err(|e| anyhow::anyhow!("COLLECT failed: {e}"))?;
    let partition = partition_by_path(&patch_sets);
    let (touched_paths, overlaps) = paths_from_partition(&partition);

    let merge_base_epoch = if target_updates_epoch {
        frozen.epoch.clone()
    } else {
        EpochId::new(branch_before_oid.as_str()).map_err(|e| {
            anyhow::anyhow!(
                "invalid target branch base OID '{}': {e}",
                branch_before_oid.as_str()
            )
        })?
    };
    if let Err(e) = record_merge_target_context(
        &manifold_dir,
        target_branch,
        (!target_updates_epoch).then_some(&merge_base_epoch),
        None,
    ) {
        let _ = cleanup_plan_merge_state(&manifold_dir);
        bail!("failed to persist merge target context for plan: {e}");
    }

    let build_output = match run_build_phase(&root, &manifold_dir, &backend) {
        Ok(out) => out,
        Err(e) => {
            let _ = cleanup_plan_merge_state(&manifold_dir);
            bail!("BUILD phase failed: {e}");
        }
    };

    // `--plan` also promises to describe what the real merge would do. A
    // candidate that violates append-only policy cannot proceed to VALIDATE
    // or COMMIT, so refuse the plan instead of publishing it as viable.
    if let Err(error) = assert_append_only_preserved(
        &root,
        &manifold_config.merge.append_only,
        &merge_base_epoch,
        &build_output,
        false,
    ) {
        let _ = cleanup_plan_merge_state(&manifold_dir);
        bail!("append-only check failed: {error}");
    }

    let merge_id = compute_merge_id(&merge_base_epoch, &sources, &frozen.heads);
    let conflict_paths: BTreeSet<PathBuf> = build_output
        .conflicts
        .iter()
        .map(|c| c.path.clone())
        .collect();
    let driver_infos = build_driver_infos(&overlaps, &conflict_paths, &manifold_config);
    let predicted_conflicts = build_predicted_conflicts(&build_output);
    let validation_info = build_validation_info(&manifold_config);

    // VALIDATE (optional): run and write artifact, but don't block
    plan_run_validation(
        &root,
        &manifold_dir,
        &merge_id,
        &build_output,
        &manifold_config,
    );

    // Clean up merge-state (plan-only: no COMMIT)
    cleanup_plan_merge_state(&manifold_dir)?;

    let plan = MergePlan {
        merge_id,
        epoch_before: merge_base_epoch.as_str().to_owned(),
        sources: {
            let mut sorted: Vec<String> = sources.iter().map(|ws| ws.as_str().to_owned()).collect();
            sorted.sort();
            sorted
        },
        touched_paths,
        overlaps,
        predicted_conflicts,
        drivers: driver_infos,
        validation: validation_info,
    };

    // Write artifacts (non-fatal on failure)
    plan_write_artifacts(&manifold_dir, &plan, &patch_sets, &frozen, format);

    // Output
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&plan)
                    .map_err(|e| anyhow::anyhow!("serialize plan: {e}"))?
            );
        }
        _ => print_plan_text(&plan),
    }

    Ok(())
}

/// Parse workspace name strings into `WorkspaceId` values.
fn parse_workspace_ids(workspaces: &[String]) -> Result<Vec<WorkspaceId>> {
    workspaces
        .iter()
        .map(|ws| {
            WorkspaceId::new(ws).map_err(|e| anyhow::anyhow!("invalid workspace name '{ws}': {e}"))
        })
        .collect()
}

/// Verify all source workspaces exist on disk.
fn validate_workspace_dirs<B: WorkspaceBackend>(sources: &[WorkspaceId], backend: &B) -> Result<()>
where
    B::Error: std::fmt::Display,
{
    for ws_id in sources {
        let ws_path = backend.workspace_path(ws_id);
        if !ws_path.exists() {
            bail!(
                "Workspace '{}' does not exist at {}\n  \
                 Check available workspaces: maw ws list",
                ws_id,
                ws_path.display()
            );
        }
    }
    Ok(())
}

/// Build a `BTreeMap<WorkspaceId, PathBuf>` of workspace directories.
fn workspace_dirs_map<B: WorkspaceBackend>(
    sources: &[WorkspaceId],
    backend: &B,
) -> BTreeMap<WorkspaceId, PathBuf> {
    sources
        .iter()
        .map(|ws_id| (ws_id.clone(), backend.workspace_path(ws_id)))
        .collect()
}

/// Extract sorted touched paths and overlaps from a partition.
fn paths_from_partition(
    partition: &maw_core::merge::partition::PartitionResult,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut touched: Vec<PathBuf> = partition
        .unique
        .iter()
        .map(|(p, _)| p.clone())
        .chain(partition.shared.iter().map(|(p, _)| p.clone()))
        .collect();
    touched.sort();
    touched.dedup();

    let overlaps: Vec<PathBuf> = partition.shared.iter().map(|(p, _)| p.clone()).collect();
    (touched, overlaps)
}

/// Build `DriverInfo` entries for the paths where a merge driver will actually
/// fire.
///
/// bn-1du0: drivers are conflict-resolution strategies, not rewrite hooks, so
/// the plan must only list paths the driver really touches:
///
/// - unique paths (not in `overlaps`) never run a driver — the sole side's
///   content is taken verbatim;
/// - `regenerate` runs only where textual resolution failed, so it is listed
///   only for paths in `conflict_paths`;
/// - `ours` / `theirs` run on every overlapping path (they are explicit
///   side-picking declarations).
///
/// Listing a driver for a path it will not touch is what made the old plan
/// output misleading: it implied `cargo generate-lockfile` would run on every
/// merge that mentioned `Cargo.lock`.
fn build_driver_infos(
    overlaps: &[PathBuf],
    conflict_paths: &BTreeSet<PathBuf>,
    config: &ManifoldConfig,
) -> Vec<DriverInfo> {
    let effective_drivers = config.merge.effective_drivers();
    let mut infos = Vec::new();
    for path in overlaps {
        for driver in &effective_drivers {
            let matches =
                glob::Pattern::new(&driver.match_glob).is_ok_and(|p| p.matches_path(path));
            if !matches {
                continue;
            }
            let is_regenerate = matches!(driver.kind, MergeDriverKind::Regenerate);
            // First matching driver wins — even when it will not fire, a
            // later driver does not get a second chance at the path.
            if !is_regenerate || conflict_paths.contains(path) {
                infos.push(DriverInfo {
                    path: path.clone(),
                    kind: driver.kind.to_string(),
                    command: is_regenerate.then(|| driver.command.clone()).flatten(),
                });
            }
            break;
        }
    }
    infos
}

/// Build `PredictedConflict` entries from the BUILD output.
fn build_predicted_conflicts(build_output: &BuildPhaseOutput) -> Vec<PredictedConflict> {
    build_output
        .conflicts
        .iter()
        .map(|conflict| {
            let mut sides: Vec<String> = conflict
                .sides
                .iter()
                .map(|s| workspace_display_name(&s.workspace_id))
                .collect();
            sides.sort();
            sides.dedup();
            PredictedConflict {
                path: conflict.path.clone(),
                kind: conflict.reason.to_string(),
                sides,
            }
        })
        .collect()
}

/// Build `ValidationInfo` from config (returns `None` if no commands configured).
fn build_validation_info(config: &ManifoldConfig) -> Option<ValidationInfo> {
    let vc = &config.merge.validation;
    if !vc.has_commands() {
        return None;
    }
    Some(ValidationInfo {
        commands: vc
            .effective_commands()
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        timeout_seconds: vc.timeout_seconds,
        policy: vc.on_failure.to_string(),
    })
}

/// Run validation in plan mode: write artifact but never block.
fn plan_run_validation(
    root: &Path,
    manifold_dir: &Path,
    merge_id: &str,
    build_output: &BuildPhaseOutput,
    config: &ManifoldConfig,
) {
    let vc = &config.merge.validation;
    if !vc.has_commands() {
        return;
    }
    match run_validate_phase(root, &build_output.candidate, vc) {
        Ok(outcome) => {
            if let Some(result) = outcome.result() {
                let _ = write_validation_artifact(manifold_dir, merge_id, result);
            }
            if !outcome.may_proceed() {
                eprintln!(
                    "  WARNING: Validation would fail — merge would be blocked by policy '{}'",
                    vc.on_failure
                );
            }
        }
        Err(e) => eprintln!("  WARNING: Validation failed to run: {e}"),
    }
}

/// Write plan.json and per-workspace report.json artifacts (non-fatal on failure).
fn plan_write_artifacts(
    manifold_dir: &Path,
    plan: &MergePlan,
    patch_sets: &[maw_core::merge::types::PatchSet],
    frozen: &maw::merge::prepare::FrozenInputs,
    format: OutputFormat,
) {
    match write_plan_artifact(manifold_dir, plan) {
        Ok(path) => {
            if !matches!(format, OutputFormat::Json) {
                println!("Plan artifact: {}", path.display());
            }
        }
        Err(e) => tracing::warn!("Failed to write plan artifact: {e}"),
    }

    for patch_set in patch_sets {
        let changes: Vec<WorkspaceChange> = patch_set
            .changes
            .iter()
            .map(|c| WorkspaceChange {
                path: c.path.clone(),
                kind: c.kind.to_string(),
            })
            .collect();
        let head = frozen
            .heads
            .get(&patch_set.workspace_id)
            .map(|oid| oid.as_str().to_owned())
            .unwrap_or_default();
        let report = WorkspaceReport {
            workspace_id: patch_set.workspace_id.as_str().to_owned(),
            head,
            changes,
        };
        if let Err(e) = write_workspace_report_artifact(manifold_dir, &report) {
            eprintln!(
                "WARNING: Failed to write workspace report for {}: {e}",
                patch_set.workspace_id
            );
        }
    }
}

/// Print a human-readable plan summary.
fn print_plan_text(plan: &MergePlan) {
    println!("=== Merge Plan (dry run — no commits) ===");
    println!();
    println!("Merge ID:    {}", &plan.merge_id[..16]);
    println!("Epoch:       {}", &plan.epoch_before[..12]);
    println!("Sources:     {}", plan.sources.join(", "));
    println!(
        "Touched:     {} path(s), {} overlap(s)",
        plan.touched_paths.len(),
        plan.overlaps.len()
    );

    if !plan.overlaps.is_empty() {
        println!();
        println!("Overlapping paths (modified in multiple workspaces):");
        for path in &plan.overlaps {
            println!("  ~ {}", path.display());
        }
    }

    if !plan.predicted_conflicts.is_empty() {
        println!();
        println!("Predicted conflicts ({}):", plan.predicted_conflicts.len());
        for conflict in &plan.predicted_conflicts {
            let sides = conflict.sides.join(", ");
            println!(
                "  C {} — {} (sides: {})",
                conflict.path.display(),
                conflict.kind,
                sides
            );
        }
    } else if !plan.overlaps.is_empty() {
        println!();
        println!("  (all overlapping paths resolved cleanly via diff3 or drivers)");
    }

    // bn-1du0: only drivers that will actually fire are listed, so the
    // heading promises exactly that. A configured driver whose path merged
    // cleanly (or that only one workspace touched) does not appear.
    if !plan.drivers.is_empty() {
        println!();
        println!("Merge drivers that will fire:");
        for driver in &plan.drivers {
            if let Some(cmd) = &driver.command {
                println!(
                    "  {} — {} (command: {})",
                    driver.path.display(),
                    driver.kind,
                    cmd
                );
            } else {
                println!("  {} — {}", driver.path.display(), driver.kind);
            }
        }
    }

    if let Some(val) = &plan.validation {
        println!();
        println!("Validation:");
        for cmd in &val.commands {
            println!("  $ {cmd}");
        }
        println!(
            "  Timeout: {}s, Policy: {}",
            val.timeout_seconds, val.policy
        );
    }

    println!();
    if plan.predicted_conflicts.is_empty() {
        println!("[OK] Merge would succeed with no conflicts.");
    } else {
        println!(
            "[BLOCKED] Merge would have {} unresolved conflict(s). Resolve before merging.",
            plan.predicted_conflicts.len()
        );
    }
}

/// Remove the merge-state file created during a plan run.
///
/// In plan mode, we create a merge-state file during PREPARE/BUILD but never
/// advance to COMMIT — so we clean it up manually at the end.
fn cleanup_plan_merge_state(manifold_dir: &Path) -> Result<()> {
    let state_path = MergeStateFile::default_path(manifold_dir);
    if state_path.exists() {
        std::fs::remove_file(&state_path)
            .map_err(|e| anyhow::anyhow!("failed to remove plan merge-state: {e}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Conflict inspection (maw ws conflicts)
// ---------------------------------------------------------------------------

/// Show detailed conflict information for the given workspaces.
///
/// Runs PREPARE + BUILD to detect conflicts and outputs structured data.
/// Unlike `check_merge`, this always shows rich conflict details (not just
/// file names) and targets JSON output for agents.
///
/// Text output lists each conflict with its reason and per-workspace sides.
/// JSON output is a [`ConflictsOutput`] value — fully parseable by agents.
#[allow(clippy::too_many_lines)]
pub fn show_conflicts(workspaces: &[String], format: OutputFormat) -> Result<()> {
    if workspaces.is_empty() {
        bail!("No workspaces specified");
    }

    let root = repo_root()?;
    let maw_config = MawConfig::load(&root)?;
    let default_ws = maw_config.default_workspace();
    let backend = get_backend()?;

    if workspaces.iter().any(|ws| ws == default_ws) {
        bail!(
            "Cannot inspect conflicts for the default workspace — \
             specify source workspace names instead."
        );
    }

    // Run PREPARE + BUILD in a temp dir to detect conflicts without committing
    let manifold_dir =
        maw_core::model::layout::LayoutFlavor::detect_with_env(&root).manifold_dir(&root);
    let temp_check_dir = tempfile::Builder::new()
        .prefix("conflicts-tmp-")
        .tempdir_in(&manifold_dir)
        .context("Failed to create temp dir for conflict check")?;
    let check_dir = temp_check_dir.path().to_path_buf();

    let sources: Vec<WorkspaceId> = workspaces
        .iter()
        .map(|ws| WorkspaceId::new(ws).map_err(|e| anyhow::anyhow!("{e}")))
        .collect::<Result<Vec<_>>>()?;

    // Check that all workspaces exist before running merge logic (bn-2axt)
    for ws_id in &sources {
        if !backend.exists(ws_id) {
            bail!(
                "Workspace '{ws_id}' does not exist\n  Check: maw ws list\n  Fix: maw ws create --from main {ws_id}"
            );
        }
    }

    let mut workspace_dirs = BTreeMap::new();
    for ws_id in &sources {
        workspace_dirs.insert(ws_id.clone(), backend.workspace_path(ws_id));
    }

    // bn-k8848: kept dir<->file conflicts, with their commands.
    for (ws_id, ws_path) in &workspace_dirs {
        super::kept::print_section(ws_path, ws_id.as_str(), format == OutputFormat::Json);
    }

    // PREPARE
    let prepare_result = run_prepare_phase(&root, &check_dir, &sources, &workspace_dirs);
    drop(temp_check_dir);

    let build_output = match prepare_result {
        Err(e) => {
            // Output the error in the requested format
            let msg = format!("prepare phase failed: {e}");
            if format == OutputFormat::Json {
                let out = ConflictsOutput {
                    status: "error".to_string(),
                    workspaces: workspaces.to_vec(),
                    has_conflicts: false,
                    conflict_count: 0,
                    conflicts: vec![],
                    message: msg.clone(),
                    to_fix: None,
                };
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Error: {msg}");
            }
            bail!("{msg}");
        }
        Ok(_frozen) => {
            // Re-run PREPARE + BUILD
            let temp_build_dir = tempfile::Builder::new()
                .prefix("build-tmp-")
                .tempdir_in(&manifold_dir)
                .context("Failed to create temp dir for build phase")?;
            let build_dir = temp_build_dir.path().to_path_buf();
            let _ = run_prepare_phase(&root, &build_dir, &sources, &workspace_dirs);
            let result = run_build_phase(&root, &build_dir, &backend);
            drop(temp_build_dir);
            match result {
                Ok(out) => out,
                Err(e) => {
                    let msg = format!("build phase failed: {e}");
                    if format == OutputFormat::Json {
                        let out = ConflictsOutput {
                            status: "error".to_string(),
                            workspaces: workspaces.to_vec(),
                            has_conflicts: false,
                            conflict_count: 0,
                            conflicts: vec![],
                            message: msg.clone(),
                            to_fix: None,
                        };
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: {msg}");
                    }
                    bail!("{msg}");
                }
            }
        }
    };

    let has_conflicts = !build_output.conflicts.is_empty();

    // bn-3h90 follow-up: Even when the merge engine reports no conflicts,
    // a source workspace may have embedded conflict content committed into
    // its HEAD from a prior `sync --rebase` that the user hasn't finished
    // resolving. The merge engine treats marker text as ordinary content,
    // so it wouldn't flag these.
    //
    // bn-8zqz: this used to be an UNFILTERED worktree marker scan, which
    // both false-positived on legitimately-committed marker literals and
    // disagreed with the merge gate / `resolve --list` (different sources
    // of truth). It now reads the same effective conflict state the gate
    // reads — sidecar verified against reality, plus the bn-28d1
    // placeholder tripwire. A stale sidecar (manual resolution committed)
    // is cleared here as a side effect, so this command, `merge --check`,
    // and `resolve --list` immediately agree.
    let mut workspaces_with_markers: Vec<(String, Vec<std::path::PathBuf>)> = Vec::new();
    let conflict_flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(&root);
    for ws_name in workspaces {
        let ws_path = conflict_flavor.workspace_path(&root, ws_name);
        let state = match super::conflict_state::effective_conflict_state(&root, ws_name, &ws_path)
        {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!(
                    workspace = %ws_name,
                    error = %e,
                    "ws conflicts: could not verify effective conflict state"
                );
                continue;
            }
        };
        if state.cleared_stale_sidecar {
            eprintln!(
                "Workspace '{ws_name}': {}",
                super::conflict_state::STALE_CLEAR_NOTICE
            );
        }
        let unresolved = state.unresolved_paths();
        if !unresolved.is_empty() {
            workspaces_with_markers.push((ws_name.clone(), unresolved));
        }
    }

    if !has_conflicts && workspaces_with_markers.is_empty() {
        if format == OutputFormat::Json {
            let out = ConflictsOutput {
                status: "clean".to_string(),
                workspaces: workspaces.to_vec(),
                has_conflicts: false,
                conflict_count: 0,
                conflicts: vec![],
                message: format!(
                    "No conflicts found. {} workspace(s) can be merged cleanly.",
                    workspaces.len()
                ),
                to_fix: None,
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("No conflicts found.");
            println!(
                "{} workspace(s) can be merged cleanly: {}",
                workspaces.len(),
                workspaces.join(", ")
            );
            println!(
                "To merge: maw ws merge {} --into {} --message \"<msg>\"",
                workspaces.join(" "),
                default_ws
            );
        }
        return Ok(());
    }

    // Recorded/placeholder conflict state is independently merge-blocking.
    // Report it even when PREPARE+BUILD also found merge conflicts so this
    // surface cannot hide one category behind the other (bn-3v9e).
    if !workspaces_with_markers.is_empty() {
        let conflicts_with_ids = assign_conflict_ids(&build_output.conflicts);
        let mut unique_paths: BTreeSet<PathBuf> = build_output
            .conflicts
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect();
        for (_, paths) in &workspaces_with_markers {
            unique_paths.extend(paths.iter().cloned());
        }
        if format == OutputFormat::Json {
            let state_msg = workspaces_with_markers
                .iter()
                .map(|(ws, files)| format!("{ws}: {} file(s)", files.len()))
                .collect::<Vec<_>>()
                .join(", ");
            let conflict_jsons: Vec<ConflictJson> = conflicts_with_ids
                .iter()
                .map(|conflict| {
                    conflict_record_to_json_with_id(
                        &conflict.record,
                        Some(&conflict.id),
                        &conflict.atom_ids,
                    )
                })
                .collect();
            let out = ConflictsOutput {
                status: "conflict_state".to_string(),
                workspaces: workspaces.to_vec(),
                has_conflicts: true,
                conflict_count: unique_paths.len(),
                conflicts: conflict_jsons,
                message: format!(
                    "Workspace conflict state blocks merge ({state_msg}); the merge engine \
                     also found {} conflict(s).",
                    build_output.conflicts.len()
                ),
                to_fix: Some(
                    "Inspect each workspace with `maw ws resolve <name> --list`; use \
                     `--keep <side>` for untouched placeholders or `--accept-current -- \
                     PATH` for manual resolutions, then retry."
                        .to_string(),
                ),
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            if has_conflicts {
                print_conflict_report(&conflicts_with_ids, workspaces, default_ws);
                println!();
            }
            println!("Workspace conflict state also blocks merge:");
            for (ws_name, conflict_files) in &workspaces_with_markers {
                println!("  {ws_name}:");
                for path in conflict_files {
                    println!("    - {}", path.display());
                }
            }
            println!();
            for (ws_name, _) in &workspaces_with_markers {
                println!("  Check: maw ws resolve {ws_name} --list");
                println!("  Keep a recorded side: maw ws resolve {ws_name} --keep <side>");
                println!(
                    "  Preserve a manual resolution: maw ws resolve {ws_name} --accept-current -- PATH"
                );
            }
        }
        bail!("workspace conflict state blocks merge");
    }

    // Assign terseid IDs to conflicts
    let conflicts_with_ids = assign_conflict_ids(&build_output.conflicts);

    if format == OutputFormat::Json {
        let conflict_jsons: Vec<ConflictJson> = conflicts_with_ids
            .iter()
            .map(|c| conflict_record_to_json_with_id(&c.record, Some(&c.id), &c.atom_ids))
            .collect();
        let ws_args = workspaces.join(" ");
        let resolve_default_ws = workspaces.first().map_or("WORKSPACE", |s| s.as_str());
        let resolve_args: Vec<String> = conflicts_with_ids
            .iter()
            .map(|c| format!("--resolve {}={resolve_default_ws}", c.id))
            .collect();
        let retry_message = conflict_retry_message(default_ws);
        let to_fix = format!(
            "maw ws merge {ws_args} --into {} {} --message {retry_message}",
            default_ws,
            resolve_args.join(" ")
        );
        let out = ConflictsOutput {
            status: "conflict".to_string(),
            workspaces: workspaces.to_vec(),
            has_conflicts: true,
            conflict_count: conflict_jsons.len(),
            conflicts: conflict_jsons,
            message: format!(
                "{} conflict(s) found in {} workspace(s). Resolve them before merging.",
                conflicts_with_ids.len(),
                workspaces.len()
            ),
            to_fix: Some(to_fix),
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        // Reuse the same format as merge conflict output
        print_conflict_report(&conflicts_with_ids, workspaces, default_ws);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Preview merge
// ---------------------------------------------------------------------------

/// Preview what a merge would do without creating any commits.
#[expect(
    clippy::too_many_lines,
    reason = "preview command renders several merge states together"
)]
fn preview_merge(
    workspaces: &[String],
    root: &Path,
    into: &str,
    format: OutputFormat,
) -> Result<()> {
    let backend = get_backend()?;

    let mut workspace_changes = Vec::new();
    let mut workspace_files: Vec<(String, Vec<PathBuf>)> = Vec::new();

    for ws_name in workspaces {
        let ws_id = WorkspaceId::new(ws_name)
            .map_err(|e| anyhow::anyhow!("invalid workspace name '{ws_name}': {e}"))?;

        if !backend.exists(&ws_id) {
            let ws_path = backend.workspace_path(&ws_id);
            bail!(
                "Workspace '{}' does not exist at {}\n  \
                 Check available workspaces: maw ws list",
                ws_id,
                ws_path.display()
            );
        }

        match backend.snapshot(&ws_id) {
            Ok(snapshot) => {
                let added: Vec<String> = snapshot
                    .added
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                let modified: Vec<String> = snapshot
                    .modified
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                let deleted: Vec<String> = snapshot
                    .deleted
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                let files: Vec<PathBuf> = snapshot.all_changed().into_iter().cloned().collect();

                workspace_files.push((ws_name.clone(), files));
                workspace_changes.push(DryRunWorkspaceChanges {
                    workspace: ws_name.clone(),
                    added,
                    modified,
                    deleted,
                    change_count: snapshot.change_count(),
                    error: None,
                });
            }
            Err(e) => {
                bail!("Could not preview workspace '{ws_name}': {e}");
            }
        }
    }

    let mut conflict_paths: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (ws_name, files) in &workspace_files {
        for path in files {
            let path_str = path.display().to_string();
            conflict_paths
                .entry(path_str)
                .or_default()
                .insert(ws_name.clone());
        }
    }
    let potential_conflicts: Vec<DryRunPotentialConflict> = conflict_paths
        .into_iter()
        .filter_map(|(path, workspaces)| {
            if workspaces.len() > 1 {
                Some(DryRunPotentialConflict {
                    path,
                    workspaces: workspaces.into_iter().collect(),
                })
            } else {
                None
            }
        })
        .collect();

    if format == OutputFormat::Json {
        let out = MergeDryRunOutput {
            status: "dry-run".to_string(),
            dry_run: true,
            workspaces: workspaces.to_vec(),
            into: into.to_string(),
            workspace_changes,
            potential_conflicts,
            message: format!(
                "Previewed merge of {} workspace(s); no commits were created.",
                workspaces.len()
            ),
            to_fix: format!(
                "maw ws merge {} --into {into} --message \"<msg>\"",
                workspaces.join(" ")
            ),
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("=== Merge Preview (dry run) ===");
    println!();

    if workspaces.len() == 1 {
        println!("Would adopt workspace: {}", workspaces[0]);
    } else {
        println!("Would merge workspaces: {}", workspaces.join(", "));
    }
    println!();

    // Show changes in each workspace using the backend snapshot
    println!("=== Changes by Workspace ===");
    println!();

    for ws in &workspace_changes {
        let ws_name = &ws.workspace;
        println!("--- {ws_name} ---");
        if let Some(err) = &ws.error {
            println!("  {err}");
            println!();
            continue;
        }
        if ws.change_count == 0 {
            println!("  (no changes)");
            println!();
            continue;
        }
        for path in &ws.added {
            println!("  A {path}");
        }
        for path in &ws.modified {
            println!("  M {path}");
        }
        for path in &ws.deleted {
            println!("  D {path}");
        }
        println!("  {} file(s) changed", ws.change_count);
        println!();
    }

    // Check for potential conflicts (files modified in multiple workspaces)
    if workspaces.len() > 1 {
        println!("=== Potential Conflicts ===");
        println!();

        if potential_conflicts.is_empty() {
            println!("  (no overlapping changes detected)");
        } else {
            for conflict in &potential_conflicts {
                println!(
                    "  ! {} - modified in {}",
                    conflict.path,
                    conflict.workspaces.join(", ")
                );
            }
            println!();
            println!("  Note: Overlapping files will be resolved via diff3 where possible.");
        }
        println!();
    }

    println!("=== Summary ===");
    println!();
    println!("To perform this merge, run without --dry-run:");
    println!(
        "  maw ws merge {} --into {into} --message \"<msg>\"",
        workspaces.join(" ")
    );
    println!();

    let _ = root; // used implicitly via get_backend()
    Ok(())
}

// ---------------------------------------------------------------------------
// Merge options
// ---------------------------------------------------------------------------

/// Options controlling merge behavior.
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI options are independent flags"
)]
pub struct MergeOptions<'a> {
    /// Destroy workspaces after a successful merge.
    pub destroy_after: bool,
    /// Ask for interactive confirmation before destroying workspaces.
    pub confirm: bool,
    /// Custom merge commit message (uses a generated default when `None`).
    pub message: Option<&'a str>,
    /// Preview the merge without creating any commits.
    pub dry_run: bool,
    /// Output format. `OutputFormat::Json` emits structured JSON for the
    /// conflict report and success summary.
    pub format: OutputFormat,
    /// Merge destination workspace name.
    pub target_workspace: &'a str,
    /// Branch to update for the merge destination.
    pub target_branch: &'a str,
    /// Optional change id associated with the merge destination.
    pub target_change_id: Option<&'a str>,
    /// Whether this target should advance the global epoch in addition to the target branch.
    pub target_updates_epoch: bool,
    /// Inline conflict resolutions. Each entry is `ID=STRATEGY`.
    pub resolve: Vec<String>,
    /// Resolve all remaining conflicts to this workspace name.
    /// Individual `--resolve` flags take precedence.
    pub resolve_all: Option<String>,
    /// Show verbose output (full recovery surface details on destroy).
    pub verbose: bool,
    /// Bypass the conflict-marker worktree scan (bn-3h90, bn-2r57).
    ///
    /// Normally `maw ws merge` refuses to proceed if a source workspace
    /// has conflict markers in its worktree (detected by
    /// `find_conflicted_files`). `--force` lets the user override when
    /// markers are false positives (e.g., a test fixture with `<<<<<<<`).
    pub force: bool,
    /// Per-invocation override for `merge.auto_rebase_siblings` (bn-3vf5).
    ///
    /// `Some(true)` forces auto-rebase on regardless of config.
    /// `Some(false)` forces it off (matches `--no-auto-rebase`).
    /// `None` defers to `MawConfig::merge.auto_rebase_siblings`.
    pub auto_rebase_siblings: Option<bool>,
}

// ---------------------------------------------------------------------------
// bn-qw4i: shared merge precondition gate
// ---------------------------------------------------------------------------

/// Refuse to proceed if any source workspace is in an unresolved conflict
/// state.
///
/// Runs the same two gates the real merge applies, in the same order:
///
/// 1. **Sidecar gate (bn-m6ad / bn-3pgl / bn-3oau)** — refuses when the
///    structured `conflict-tree.json` (or legacy `rebase-conflicts.json`)
///    sidecar has any entries. Bypassable by `force = true`.
/// 2. **Tamper-resistance tripwire (bn-28d1)** — refuses when any source
///    workspace's HEAD tree contains a tool-authored conflict placeholder
///    blob. Not bypassable by `force` — committing such a blob into the
///    target branch would corrupt it.
///
/// Both `merge::merge` (the real merge) and
/// `merge::check_merge_result_for_target` (the `--check` dry-run) call this
/// helper so the two paths agree on what "ready to merge" means (bn-qw4i).
///
/// bn-8zqz: both gates now read from the shared effective-conflict-state
/// helper (`super::conflict_state`), which verifies the sidecars against
/// reality. A sidecar whose every recorded conflict was manually resolved
/// and COMMITTED (no markers on the recorded paths, no placeholder blobs in
/// HEAD) is stale metadata: it is auto-cleared on the spot and the gate
/// proceeds — no follow-up `maw ws sync` required.
fn assert_sources_clean_for_merge(
    root: &Path,
    _sources: &[String],
    workspace_dirs: &BTreeMap<WorkspaceId, PathBuf>,
    force: bool,
    into_target: &str,
) -> Result<()> {
    for (ws_id, ws_path) in workspace_dirs {
        let ws_name = ws_id.as_str();
        let state = super::conflict_state::effective_conflict_state(root, ws_name, ws_path)?;

        if state.cleared_stale_sidecar {
            // stderr: the gate also runs under JSON-emitting flows whose
            // stdout must stay parseable.
            eprintln!(
                "Workspace '{ws_name}': {}",
                super::conflict_state::STALE_CLEAR_NOTICE
            );
        }

        let (marker_paths, header_only_paths) = if state.placeholder_paths.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            classify_placeholder_paths(root, ws_path, &state.placeholder_paths)
        };

        // A header-only placeholder is a manual resolution awaiting explicit
        // acceptance, not an instruction to choose one recorded side again.
        // Surface this before the generic recorded-state gate so `--keep`
        // cannot be suggested for the bn-3v9e data-loss shape.
        if !header_only_paths.is_empty() {
            let unique_prefixes: BTreeSet<&str> = header_only_paths
                .iter()
                .map(|(_, prefix)| *prefix)
                .collect();
            let file_list = header_only_paths
                .iter()
                .map(|(path, _)| format!("  - {}", path.display()))
                .collect::<Vec<_>>()
                .join("\n");
            let path_args = header_only_paths
                .iter()
                .map(|(path, _)| shell_quote_path(path))
                .collect::<Vec<_>>()
                .join(" ");
            let header_fix = if unique_prefixes.len() == 1 {
                let prefix = unique_prefixes.iter().next().copied().unwrap_or("#");
                format!(
                    "Delete the leading '{prefix}' header lines (\"{prefix} structured conflict at ...\" and its metadata lines)"
                )
            } else {
                "Delete the leading maw header lines using each file's displayed comment prefix"
                    .to_owned()
            };
            bail!(
                "Workspace '{ws_name}' has {} path(s) that appear manually resolved but \
                 still begin with a validated maw conflict header:\n{file_list}\n  \
                 {header_fix} while preserving the current content:\n    \
                 maw ws resolve {ws_name} --accept-current -- {path_args}\n  \
                 This check cannot be bypassed by --force because merging a maw conflict \
                 header would corrupt the target branch.",
                header_only_paths.len()
            );
        }

        // Gate 1 (bn-m6ad/bn-3pgl/bn-3oau): recorded sidecar conflicts with
        // remaining evidence. Bypassable by --force.
        if !force && (!state.recorded_paths.is_empty() || !state.advance_paths.is_empty()) {
            let unresolved = state.unresolved_paths();
            let file_list = unresolved
                .iter()
                .map(|p| format!("  - {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "Workspace '{ws_name}' has {} unresolved conflict(s):\n\
                 {file_list}\n  \
                 Resolve them: maw ws resolve {ws_name} --list, then --keep <side> or --accept-current as it says\n  \
                 To force merge anyway: maw ws merge {ws_name} --into {into_target} --force --message \"<msg>\"",
                unresolved.len()
            );
        }

        // Gate 2 (bn-28d1): tool-authored placeholder blobs in HEAD. Not
        // bypassable by --force — committing such a blob into the target
        // branch would corrupt it.
        //
        // bn-1etl: split the flagged paths into "still has conflict markers"
        // (genuine unresolved conflict / tampered sidecar — keep the
        // tamper-flavored message) vs "header-only leftover" (the user
        // hand-resolved the `<<<<<<<` markers but forgot to delete the
        // leading `#` header lines before committing — point at that exact
        // fix instead). Both remain hard-blocking and not bypassable by
        // --force.
        if !marker_paths.is_empty() {
            let file_list = marker_paths
                .iter()
                .map(|p| format!("  - {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "Workspace '{ws_name}' has {} path(s) whose HEAD blob contains \
                 tool-authored conflict placeholders:\n\
                 {file_list}\n  \
                 Resolve them: maw ws resolve {ws_name} --list, then --keep <side>\n  \
                 Possible cause: the conflict sidecar was deleted or corrupted. \
                 This check cannot be bypassed by --force because merging placeholder \
                 blobs would corrupt the target branch.",
                marker_paths.len()
            );
        }

        // Gate 3 (bn-k8848): a change at a path a checkout kept the user's
        // entry in place of the merged one. Not bypassable by --force: it
        // would delete committed work the user never had on disk.
        super::kept::refuse_merge_touching_kept(root, ws_name, ws_path)?;

        // Gate 4 (bn-1f3ga): old content that only a merge commit put there,
        // over newer changes of the target. Bypassable by --force.
        super::rewind_gate::refuse_undone_target_changes(
            root,
            ws_name,
            ws_path,
            force,
            into_target,
        )?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// bn-39zu: append-only path protection
// ---------------------------------------------------------------------------

/// Refuse a merge that would violate a configured `[merge] append_only`
/// glob: a path matching one of those globs whose merged result does not
/// keep the epoch tip's bytes as an exact prefix (lines removed or
/// rewritten), or that the merge deletes outright.
///
/// A brand-new file (no version at the epoch tip) never violates — there is
/// nothing to have preserved. Runs against the BUILD phase's final
/// candidate tree, after any `--resolve` conflict patching, so it sees
/// exactly what would be committed.
///
/// Returns the list of paths that violated the rule (empty when clean or
/// when no globs are configured). When `force` is `true` and violations
/// exist, does not error — instead returns bypass-warning message strings
/// for the caller to fold into the merge's `warnings[]` / NOTE output.
/// When `force` is `false` and violations exist, refuses with a `bail!`
/// naming every violating path and how to override.
fn assert_append_only_preserved(
    root: &Path,
    append_only_globs: &[String],
    epoch: &EpochId,
    build_output: &BuildPhaseOutput,
    force: bool,
) -> Result<Vec<String>> {
    if append_only_globs.is_empty() {
        return Ok(Vec::new());
    }

    let patterns: Vec<glob::Pattern> = append_only_globs
        .iter()
        .map(|glob| {
            glob::Pattern::new(glob)
                .map_err(|error| anyhow::anyhow!("invalid append-only glob {glob:?}: {error}"))
        })
        .collect::<Result<_>>()?;
    if build_output.resolved_paths.is_empty() {
        return Ok(Vec::new());
    }

    let repo = maw_git::GixRepo::open(root).context("failed to open repo for append-only check")?;

    // (path, epoch content, violation reason)
    let mut violations: Vec<(PathBuf, &'static str)> = Vec::new();
    for path in &build_output.resolved_paths {
        if !patterns.iter().any(|p| p.matches_path(path)) {
            continue;
        }

        // No version at the epoch tip: a brand-new file can never violate
        // append-only (there is nothing to have preserved).
        let Some(old_content) = repo
            .read_file_at_commit(epoch.as_str(), path)
            .with_context(|| format!("append-only check: read {} at epoch", path.display()))?
        else {
            continue;
        };

        let new_content = repo
            .read_file_at_commit(build_output.candidate.as_str(), path)
            .with_context(|| format!("append-only check: read {} at candidate", path.display()))?;

        match new_content {
            None => violations.push((path.clone(), "deleted")),
            Some(new_content) if !new_content.starts_with(&old_content) => {
                violations.push((path.clone(), "rewritten (not a pure append)"));
            }
            Some(_) => {}
        }
    }

    if violations.is_empty() {
        return Ok(Vec::new());
    }

    if force {
        return Ok(violations
            .iter()
            .map(|(path, reason)| {
                format!(
                    "--force bypassed append-only violation on {} ({reason})",
                    path.display()
                )
            })
            .collect());
    }

    bail!(append_only_refusal_message(root, &violations));
}

/// Build the `bail!` message for an unforced append-only refusal.
///
/// bn-34wr: names the *actual* resolved config path for this repo's layout
/// instead of hardcoding the V2 (`.manifold/config.toml`) path — the
/// consolidated layout keeps it at `.maw/manifold/config.toml`. Split out
/// from [`assert_append_only_preserved`] so the message shape is unit
/// testable without a real git repo or `BuildPhaseOutput`.
fn append_only_refusal_message(root: &Path, violations: &[(PathBuf, &'static str)]) -> String {
    let file_list = violations
        .iter()
        .map(|(path, reason)| format!("  - {} ({reason})", path.display()))
        .collect::<Vec<_>>()
        .join("\n");
    let config_path =
        maw_core::model::layout::LayoutFlavor::detect_with_env(root).manifold_config_path(root);
    format!(
        "Merge refused: {} append-only path(s) would lose content:\n{file_list}\n  \
         These paths are configured as append-only ([merge] append_only in {}); \
         the merge result must keep the epoch's content as an exact byte prefix.\n  \
         Verify the source workspace change is intentional, then either fix the workspace content \
         or override:\n  \
         To force merge anyway (bypasses this check, prints a warning): maw ws merge <workspace> --into <target> --force --message \"<msg>\"",
        violations.len(),
        config_path.display(),
    )
}

// ---------------------------------------------------------------------------
// bn-1etl: Gate 2 message classification
// ---------------------------------------------------------------------------

pub fn shell_quote_path(path: &Path) -> String {
    let value = path.display().to_string();
    if !value.is_empty()
        && value.chars().all(|character| {
            matches!(character,
                'a'..='z' | 'A'..='Z' | '0'..='9'
                | '.' | '/' | '-' | '_' | '+' | ',' | '@' | '%'
                | ':' | '=' | '^'
            )
        })
    {
        value
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Classify each of `placeholder_paths` (already known to start with a
/// [`maw_core::merge::materialize::TOOL_PLACEHOLDER_PREFIXES`] entry — see
/// [`find_tool_placeholder_blobs`]) into two buckets, by re-reading the full
/// blob at the workspace's current HEAD and checking whether it still
/// contains a `<<<<<<<` conflict-marker line:
///
/// * `.0` — markers still present (or the blob could not be re-verified):
///   genuine unresolved conflict / tampered sidecar.
/// * `.1` — markers gone, only the header comment lines remain: the user
///   hand-resolved the conflict but forgot to delete the header. Each entry
///   also carries the *actual* header-comment token (`#`, `//`, or `--`;
///   bn-drk3) the blob used, so the caller's message can quote the fix that
///   matches that file's own comment syntax instead of assuming legacy `#`.
///
/// Fails closed: if HEAD cannot be resolved, the repo cannot be opened, or a
/// specific blob cannot be re-read, the affected path(s) are placed in the
/// marker bucket (`.0`) rather than silently downgrading to the softer
/// message — a classification bug must never weaken the tripwire.
fn classify_placeholder_paths(
    root: &Path,
    ws_path: &Path,
    placeholder_paths: &[PathBuf],
) -> (Vec<PathBuf>, Vec<(PathBuf, &'static str)>) {
    let classified: Option<Vec<(PathBuf, bool, &'static str)>> = (|| {
        let head_oid_str = resolve_workspace_head_oid(ws_path).ok()?;
        let head_oid: maw_git::GitOid = head_oid_str.parse().ok()?;
        let repo = maw_git::GixRepo::open(root).ok()?;
        let entries = placeholder_paths
            .iter()
            .map(|p| {
                let blob = repo
                    .read_blob_at_path(head_oid, &p.to_string_lossy())
                    .ok()
                    .flatten();
                let (has_markers, prefix) = match &blob {
                    Some((_, _, content)) => (
                        maw_core::merge::materialize::placeholder_blob_has_markers(content),
                        maw_core::merge::materialize::header_prefix_of_blob(content).unwrap_or("#"),
                    ),
                    // Could not re-read this specific blob — fail closed
                    // (marker bucket) with the legacy prefix as a harmless
                    // default; `has_markers = true` routes it away from the
                    // header-only message entirely.
                    None => (true, "#"),
                };
                (p.clone(), has_markers, prefix)
            })
            .collect::<Vec<_>>();
        Some(entries)
    })();

    let Some(classified) = classified else {
        // Could not verify anything (HEAD unresolved / repo unreadable) —
        // fail closed: every path stays in the tamper-flavored bucket.
        return (placeholder_paths.to_vec(), Vec::new());
    };

    let mut marker_paths = Vec::new();
    let mut header_only_paths = Vec::new();
    for (path, has_markers, prefix) in classified {
        if has_markers {
            marker_paths.push(path);
        } else {
            header_only_paths.push((path, prefix));
        }
    }
    (marker_paths, header_only_paths)
}

// ---------------------------------------------------------------------------
// bn-28d1: tamper-resistance tripwire for the merge gate
// ---------------------------------------------------------------------------

/// Walk the tree at `tree_oid` recursively and return the paths of any blobs
/// whose first bytes match a
/// [`TOOL_PLACEHOLDER_PREFIXES`](maw_core::merge::materialize::TOOL_PLACEHOLDER_PREFIXES)
/// entry.
///
/// These byte sequences are written exclusively by `materialize.rs` when it
/// projects an unresolved conflict into a committable blob — legitimate source
/// code never starts with them. If the sidecar check has already cleared the
/// workspace but the HEAD tree still carries a placeholder blob, it means
/// either:
///
/// * the sidecar was deleted or tampered with while the HEAD was not
///   re-materialized (data corruption), or
/// * a buggy flow wrote a placeholder blob without registering it in the
///   sidecar (logic bug).
///
/// Either way the merge must refuse, because committing those bytes into the
/// default branch silently poisons the resulting tree.
///
/// The scan reads only the first `SNIFF` bytes of each blob, so it stays
/// cheap even on large trees. This is a one-shot gate check, not a hot path.
pub fn find_tool_placeholder_blobs(
    repo: &maw_git::GixRepo,
    tree_oid: maw_git::GitOid,
) -> Result<Vec<PathBuf>> {
    /// Only sniff enough bytes to decide whether the prefix matches. The
    /// longest prefix in `TOOL_PLACEHOLDER_PREFIXES` is a handful of bytes;
    /// 64 is comfortably more than enough and lets the list grow without
    /// revisiting this constant.
    const SNIFF: usize = 64;

    fn walk(
        repo: &maw_git::GixRepo,
        tree_oid: maw_git::GitOid,
        prefix: &Path,
        out: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let entries = repo
            .read_tree(tree_oid)
            .map_err(|e| anyhow::anyhow!("read_tree({tree_oid}) failed: {e}"))?;
        for entry in entries {
            let entry_path = prefix.join(&entry.name);
            match entry.mode {
                maw_git::EntryMode::Tree => {
                    walk(repo, entry.oid, &entry_path, out)?;
                }
                maw_git::EntryMode::Blob | maw_git::EntryMode::BlobExecutable => {
                    // Read the blob and check only the first SNIFF bytes.
                    // We read the whole blob because GitRepo has no
                    // bulk-prefix-read — acceptable at the gate since this
                    // is not a hot path. If profiling shows pain, switch
                    // to `git cat-file --batch-check` or a gix streaming
                    // reader here.
                    let content = repo
                        .read_blob(entry.oid)
                        .map_err(|e| anyhow::anyhow!("read_blob({}) failed: {e}", entry.oid))?;
                    let head = &content[..content.len().min(SNIFF)];
                    if maw_core::merge::materialize::is_tool_placeholder_blob(head) {
                        out.push(entry_path);
                    }
                }
                // Symlinks, submodules — their blob content isn't subject
                // to the text-conflict placeholder format, so skip.
                maw_git::EntryMode::Link | maw_git::EntryMode::Commit => {}
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    walk(repo, tree_oid, Path::new(""), &mut out)?;
    out.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------
// Fast-forward absorb (bn-11ip)
// ---------------------------------------------------------------------------

/// Outcome of [`reconcile_epoch_with_branch`].
#[allow(dead_code)] // Variant fields are documentary; callers only need the success/failure split.
enum FfReconcile {
    /// Epoch already matches branch; nothing to do.
    InSync,
    /// Epoch was strictly behind branch and the FF range was absorbed; epoch
    /// has been advanced to `new_epoch`.
    Absorbed { new_epoch: GitOid, count: usize },
}

/// Bridge between the existing pre/post-PREPARE divergence checks and the
/// FF-absorb safety predicate (`super::ff_absorb`).
///
/// On entry, `epoch_oid` and `branch_oid` are the OIDs the caller has just
/// observed. The function:
///
/// 1. Returns [`FfReconcile::InSync`] immediately if they match.
/// 2. Bails with the legacy "diverged" error (augmented with the affected
///    workspace list when relevant) if (a) `auto_absorb_ff` is disabled,
///    (b) the divergence is not a pure FF, or (c) a non-target workspace
///    has paths that equal, contain, or sit below an FF path.
/// 3. Otherwise advances `refs/manifold/epoch/current` from `epoch_oid` to
///    `branch_oid` and returns [`FfReconcile::Absorbed`] with the count of
///    upstream commits in the range.
///
/// `target_workspace_name` is excluded from the safety check — it is the
/// merge target, not a source whose interpretation could change.
#[expect(
    clippy::too_many_lines,
    reason = "linear FF-absorb pipeline; splitting hides the staged sequence"
)]
fn reconcile_epoch_with_branch(
    root: &Path,
    branch: &str,
    target_workspace_name: &str,
    epoch_oid: &GitOid,
    branch_oid: &GitOid,
    auto_absorb_ff: bool,
) -> Result<FfReconcile> {
    if epoch_oid.as_str() == branch_oid.as_str() {
        return Ok(FfReconcile::InSync);
    }

    let bail_diverged = |affected: &[String]| -> Result<FfReconcile> {
        let base = format!(
            "Target branch '{branch}' has diverged from the current epoch.\n\
             \n  Branch:  {}\n  Epoch:   {}\n\
             \n  Direct commits were made to {target_workspace_name} outside of maw.\n\
             To fix: run `maw epoch sync` to absorb them into the epoch, then retry.",
            &branch_oid.as_str()[..12],
            &epoch_oid.as_str()[..12]
        );
        if affected.is_empty() {
            bail!("{base}");
        }
        bail!("{base}\n  Affected workspace(s): {}", affected.join(", "));
    };

    if !auto_absorb_ff {
        return bail_diverged(&[]);
    }

    let repo = super::ff_absorb::open_repo(root)?;
    let epoch_git: maw_git::GitOid = epoch_oid
        .as_str()
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid epoch OID '{}': {e}", epoch_oid.as_str()))?;
    let branch_git: maw_git::GitOid = branch_oid
        .as_str()
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid branch OID '{}': {e}", branch_oid.as_str()))?;

    if !super::ff_absorb::is_strict_ancestor(&repo, &epoch_git, &branch_git)? {
        // Fork divergence (or branch is an ancestor of epoch). Nothing to
        // absorb — keep the original error message verbatim.
        return bail_diverged(&[]);
    }

    // bn-302v: this reconcile runs BEFORE PREPARE's journal check. A crashed
    // merge's COMMIT/CLEANUP journal needs the epoch where that merge left it
    // for its recovery to prove whether its commit landed, so absorbing trunk
    // commits into the epoch now would strand it for good. (bn-1fcox: `merge`
    // runs that recovery right after taking the epoch lock, so a journal still
    // here is one recovery refused, or a pre-COMMIT one; the refusal below
    // points at `maw ws merge --recover`.)
    // Refuse before any mutation (Stateright
    // `mutation_pre_bn_302v_ff_absorb_ignores_merge_journal_strands_recovery`).
    // An unreadable journal cannot drive a recovery either, so it does not
    // block (PREPARE overwrites it the same way).
    //
    // bn-3rhz: the same `--abort` epoch-drift gate also refuses to clear a
    // PRE-COMMIT journal once the epoch moved, and PREPARE only takes such a
    // journal over when its owner is provably dead. So a pre-COMMIT journal
    // blocks too unless PREPARE will take it over (Orphaned); otherwise
    // (pid reused -> Live, no /proc -> Indeterminate) absorbing would leave
    // PREPARE refusing and `--abort` refusing forever.
    let journal_path = MergeStateFile::default_path(
        &maw_core::model::layout::LayoutFlavor::detect_with_env(root).manifold_dir(root),
    );
    let unfinished = match MergeStateFile::read(&journal_path) {
        Ok(state) if !state.phase.is_terminal() => {
            let pre_commit = matches!(
                state.phase,
                MergePhase::Prepare | MergePhase::Build | MergePhase::Validate
            );
            let taken_over = pre_commit
                && state.staleness(now_secs(), maw_core::merge_state::DEFAULT_STALE_AFTER_SECS)
                    == maw_core::merge_state::Staleness::Orphaned;
            (!taken_over).then_some(state.phase)
        }
        Ok(_) | Err(maw_core::merge_state::MergeStateError::NotFound(_)) => None,
        Err(e) => {
            tracing::warn!(error = %e, "FF absorb: unreadable merge journal ignored");
            None
        }
    };
    if let Some(phase) = unfinished {
        bail!(
            "Target branch '{branch}' is ahead of the current epoch, but a previous \
             `maw ws merge` did not finish (merge-state phase: {phase}).\n  \
             Absorbing the trunk commits now would strand its recovery.\n  \
             To fix: {}, then retry.",
            maw::merge::prepare::MERGE_RECOVER_CMD
        );
    }

    super::kept::refuse_trunk_dropping_kept(root, branch_oid.as_str())?;

    let ff_paths = super::ff_absorb::compute_ff_changed_paths(&repo, &epoch_git, &branch_git)?;

    let backend = get_backend()?;
    let workspaces_info = backend
        .list()
        .map_err(|e| anyhow::anyhow!("failed to list workspaces: {e}"))?;

    let mut ws_touched: Vec<super::ff_absorb::WorkspaceTouchedPaths> = Vec::new();
    for info in workspaces_info {
        let name = info.id.as_str();
        if name == target_workspace_name {
            // Target's committed paths between base_epoch and HEAD are the FF
            // range itself when the user committed directly on the target's
            // branch — including them makes the predicate tautologically
            // self-block. What matters for safety is whether the target's
            // *uncommitted* edits would be clobbered by the FF-range checkout
            // in `sync_target_worktree_to_epoch`. Check only those.
            let target_path = maw_core::model::layout::LayoutFlavor::detect_with_env(root)
                .default_target_path(root, target_workspace_name);
            let dirty = dirty_paths_in_workspace(&target_path).with_context(|| {
                format!(
                    "cannot inspect target workspace '{target_workspace_name}' for local edits; \
                     refusing automatic FF absorb"
                )
            })?;
            if !dirty.is_empty() {
                ws_touched.push(super::ff_absorb::WorkspaceTouchedPaths {
                    name: target_workspace_name.to_owned(),
                    paths: dirty,
                });
            }
            continue;
        }
        // bn-ila3: a merge quarantine (`merge-quarantine-<id>`) is not a
        // sibling. Its HEAD is a candidate built on the quarantine's recorded
        // `epoch_before`, which `maw merge promote` CASes from; replaying or
        // fast-forwarding it would rewrite the candidate out from under
        // promote. Leave it exactly in place (promote then refuses cleanly
        // because the epoch moved) and keep it out of the FF-safety check —
        // nothing the absorb does touches it.
        if maw_core::merge::quarantine_id::merge_id_from_name(name).is_some() {
            continue;
        }
        // bn-ila3: quarantines never block or join an FF-absorb (mirrors
        // `reconcile_epoch_with_branch`).
        if maw_core::merge::quarantine_id::merge_id_from_name(name).is_some() {
            continue;
        }
        let touched = super::touched::collect_touched_workspace(&backend, &info.id)?;
        ws_touched.push(super::ff_absorb::WorkspaceTouchedPaths {
            name: touched.workspace,
            paths: touched.touched_paths.into_iter().collect(),
        });
    }

    match super::ff_absorb::evaluate_ff_safety(&ff_paths, &ws_touched) {
        super::ff_absorb::FfAbsorbDecision::Blocked {
            affected_workspaces,
        } => bail_diverged(&affected_workspaces),
        super::ff_absorb::FfAbsorbDecision::Safe => {
            let count = repo
                .walk_commits(epoch_git, branch_git, false)
                .map_or(0, |walk| walk.len());
            // bn-rah2: classify every non-target sibling BEFORE mutating any
            // state. A sibling with COMMITTED work ahead of its base epoch
            // must be REPLAYED onto the absorbed tip via the same guarded
            // rebase the sibling auto-rebase uses — the old code raw-reset its
            // HEAD to `branch_oid`, orphaning the work commit and leaving its
            // files as untracked worktree cruft (data-loss class). Siblings
            // whose HEAD is still at their base epoch (clean, or dirty with
            // edits the safety predicate already proved disjoint from the FF
            // range) take the FF-materialize path. A sibling that is BOTH
            // committed-ahead AND dirty cannot be replayed (rebase refuses a
            // dirty worktree) — it blocks the whole absorb so the merge prints
            // the epoch-sync guidance rather than half-moving anything.
            #[allow(clippy::items_after_statements)]
            enum SiblingPlan {
                // bn-302v: the classification-time dirty set is deliberately
                // not carried: the advance re-reads it under the sibling lock.
                FastForward,
                Replay { base_epoch: String },
                // bn-mq3b: a dirty sibling whose uncommitted paths also changed
                // between its HEAD and the absorb target. Advancing its HEAD
                // would strand the stale worker content behind a HEAD that
                // claims the new epoch — the next commit then silently reverts
                // the epoch's hunks. Leave it stale (no ref/HEAD move) and warn.
                SkipStaleDirty { stale_paths: Vec<PathBuf> },
                // bn-302v: HEAD could not be read, so committed work ahead of
                // the base epoch cannot be ruled out. Leave it exactly in
                // place (fail closed), clean or dirty.
                SkipUnreadableHead,
            }
            #[allow(clippy::items_after_statements)]
            struct SiblingClass {
                name: String,
                ws_path: PathBuf,
                plan: SiblingPlan,
                /// bn-2fto: the sibling's per-workspace base epoch BEFORE the
                /// absorb, kept so the op-log entry can name the transition.
                base_epoch: String,
                /// bn-2fto: the sibling's HEAD before the absorb (falls back to
                /// `base_epoch` when HEAD is unreadable).
                head_before: String,
            }

            // bn-27n7: the per-sibling decision is the pure, Kani-verified
            // `maw_core::merge::ff_plan::classify_sibling`; this loop only
            // gathers its facts (lazily, in the same order as before) and
            // turns the decision into a plan.
            #[allow(clippy::items_after_statements)]
            struct SiblingCandidate {
                name: String,
                ws_path: PathBuf,
                decision: SiblingDecision,
                stale_paths: Vec<PathBuf>,
                base_epoch: String,
                head_before: String,
            }

            let mut candidates: Vec<SiblingCandidate> = Vec::new();
            for ws in &ws_touched {
                // The merge target (default) has dedicated handling below
                // (`sync_target_worktree_to_epoch`). It only appears in
                // `ws_touched` when dirty; never treat it as a sibling.
                if ws.name == target_workspace_name {
                    continue;
                }
                let ws_path = maw_core::model::layout::LayoutFlavor::detect_with_env(root)
                    .workspace_path(root, &ws.name);

                // Base epoch: the sibling's recorded per-workspace epoch (its
                // commits are `base_epoch..HEAD`). Fall back to the global
                // pre-absorb epoch if the ref is missing.
                let base_epoch =
                    maw_core::refs::read_ref(root, &maw_core::refs::workspace_epoch_ref(&ws.name))
                        .ok()
                        .flatten()
                        .map_or_else(|| epoch_oid.as_str().to_owned(), |o| o.as_str().to_owned());

                let mut head: Option<String> = None;
                // RefCell: both lazy closures below touch the dirty set.
                let dirty_paths = std::cell::RefCell::new(std::collections::BTreeSet::new());
                let mut stale_paths: Vec<PathBuf> = Vec::new();
                let decision = classify_sibling(
                    // Already synced to the absorbed tip — nothing to do.
                    base_epoch == branch_oid.as_str(),
                    || -> Result<SiblingProbe> {
                        head = maw_git::GixRepo::open(&ws_path)
                            .ok()
                            .and_then(|r| r.rev_parse_opt("HEAD").ok().flatten())
                            .map(|h| h.to_string());
                        let inspected = dirty_paths_in_workspace(&ws_path).with_context(|| {
                            format!(
                                "cannot inspect sibling workspace '{}' for local edits; refusing \
                                 automatic FF absorb",
                                ws.name
                            )
                        })?;
                        *dirty_paths.borrow_mut() = inspected;
                        Ok(SiblingProbe {
                            // bn-302v: an unreadable HEAD fails closed
                            // (SkipUnreadableHead), clean or dirty.
                            head: match &head {
                                None => SiblingHead::Unreadable,
                                Some(h) if *h == base_epoch => SiblingHead::AtBase,
                                Some(_) => SiblingHead::Ahead,
                            },
                            dirty: !dirty_paths.borrow().is_empty(),
                        })
                    },
                    // bn-mq3b: a dirty FF sibling is safe to advance ONLY when
                    // none of its uncommitted paths changed between its HEAD
                    // and the absorb target. `ff_paths` (the global
                    // epoch..branch diff) is too narrow to prove this: a
                    // sibling more than one epoch behind can be dirty in a path
                    // that changed in an EARLIER epoch — inside its own
                    // HEAD..target diff but outside `ff_paths`. On overlap,
                    // leave it stale instead of stranding the content behind a
                    // moved HEAD.
                    || {
                        stale_paths = ff_dirty_stale_conflict(
                            &ws_path,
                            &ws.name,
                            branch_oid,
                            &dirty_paths.borrow(),
                        );
                        !stale_paths.is_empty()
                    },
                )?;
                if decision == SiblingDecision::AlreadySynced {
                    continue;
                }
                // bn-2fto: remembered for the op-log entry this absorb writes
                // (`maw ws history <ws>` must show the FF-absorb advance/skip).
                let head_before = head.unwrap_or_else(|| base_epoch.clone());
                candidates.push(SiblingCandidate {
                    name: ws.name.clone(),
                    ws_path,
                    decision,
                    stale_paths,
                    base_epoch,
                    head_before,
                });
            }

            // A committed-ahead + dirty sibling blocks the absorb. Bail BEFORE
            // any ref/HEAD mutation so nothing is left half-moved.
            let decisions: Vec<SiblingDecision> = candidates.iter().map(|c| c.decision).collect();
            if let AbsorbVerdict::Block { blocked } = absorb_verdict(&decisions) {
                let names: Vec<String> = blocked
                    .into_iter()
                    .map(|i| candidates[i].name.clone())
                    .collect();
                return bail_diverged(&names);
            }
            let classes: Vec<SiblingClass> = candidates
                .into_iter()
                .map(|c| {
                    let plan = match c.decision {
                        SiblingDecision::Replay => SiblingPlan::Replay {
                            base_epoch: c.base_epoch.clone(),
                        },
                        SiblingDecision::SkipStaleDirty => SiblingPlan::SkipStaleDirty {
                            stale_paths: c.stale_paths,
                        },
                        SiblingDecision::FastForward => SiblingPlan::FastForward,
                        SiblingDecision::SkipUnreadableHead => SiblingPlan::SkipUnreadableHead,
                        SiblingDecision::AlreadySynced | SiblingDecision::BlockAbsorb => {
                            unreachable!("filtered above: synced skipped, block bailed")
                        }
                    };
                    SiblingClass {
                        name: c.name,
                        ws_path: c.ws_path,
                        plan,
                        base_epoch: c.base_epoch,
                        head_before: c.head_before,
                    }
                })
                .collect();

            let mut notes: Vec<String> = Vec::new();
            let trigger = format!(
                "absorb:ff({}..{})",
                &epoch_oid.as_str()[..12],
                &branch_oid.as_str()[..12]
            );

            // Replay committed-ahead siblings FIRST, before advancing the
            // global epoch. A replay failure aborts the absorb cleanly: the
            // global epoch is still untouched and every already-replayed
            // sibling is in a coherent rebased state (its own epoch ref and
            // HEAD both landed on the absorbed tip), so a merge retry simply
            // sees them up to date. No sibling is ever left half-moved.
            for c in &classes {
                if let SiblingPlan::Replay { base_epoch } = &c.plan {
                    // bn-2rnq TEST-ONLY fault injection. When
                    // MAW_INVARIANT_FAULT=ff-absorb-skip-replay is set, reproduce
                    // the exact bn-rah2 data-loss bug: skip the guarded replay and
                    // raw-move the committed-ahead sibling's HEAD to the absorbed
                    // tip, orphaning its commit. This exists solely to prove the
                    // Prime-Invariant auditor catches a reintroduced regression.
                    // Compiled out of release binaries (debug_assertions gate):
                    // an env-triggered loss injector must never ship live.
                    if cfg!(debug_assertions)
                        && std::env::var("MAW_INVARIANT_FAULT").as_deref()
                            == Ok("ff-absorb-skip-replay")
                    {
                        if let Ok(repo) = maw_git::GixRepo::open(&c.ws_path) {
                            let _ = repo.checkout_detach(branch_git, &c.ws_path);
                        }
                        let _ = maw_core::refs::write_ref(
                            root,
                            &maw_core::refs::workspace_epoch_ref(&c.name),
                            branch_oid,
                        );
                        notes.push(format!("  {}: [FAULT] skipped replay (test)", c.name));
                        continue;
                    }
                    match super::sync::rebase::rebase_sibling_for_absorb(
                        root,
                        &c.name,
                        base_epoch,
                        branch_oid.as_str(),
                        &c.ws_path,
                        0, // header count only (suppressed: print = false)
                        &trigger,
                    ) {
                        Ok(outcome) => {
                            notes.push(format!(
                                "  {}: replayed {} commit(s) onto absorbed epoch",
                                c.name, outcome.replayed
                            ));
                            // bn-3gba: only committed-ahead siblings that were
                            // proven CLEAN reach the Replay plan (dirty ones
                            // block the absorb above), so a conflict-free
                            // replay with the worktree updated must end clean
                            // at the new HEAD. Assert it; skip when the replay
                            // produced conflicts (conflict-as-data) or left the
                            // worktree deliberately untouched.
                            if outcome.conflicts == 0 && outcome.worktree_updated {
                                super::materialize_verify::verify_clean_materialization(
                                    root,
                                    &c.name,
                                    &c.ws_path,
                                    super::materialize_verify::MaterializeOp::FfAbsorbReplay,
                                );
                            }
                            // bn-1lhb: run the post-sync hook for this
                            // FF-absorbed sibling. Signal only — a failure never
                            // aborts the absorb (the replay already succeeded);
                            // it's persisted and reported as a NOTE.
                            if let Some(hook) = super::post_sync_hook::run_post_sync_hooks(
                                root,
                                &c.name,
                                &c.ws_path,
                                branch_oid.as_str(),
                            ) && hook.failed()
                            {
                                let detail = if hook.timed_out {
                                    "timed out".to_string()
                                } else {
                                    format!("exit {}", hook.exit_code.unwrap_or(-1))
                                };
                                notes.push(format!(
                                    "  {}: post-sync hook failed ({detail}) — see maw ws status {}",
                                    c.name, c.name
                                ));
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                workspace = %c.name,
                                error = %e,
                                "FF absorb: sibling replay failed; aborting absorb"
                            );
                            return bail_diverged(std::slice::from_ref(&c.name));
                        }
                    }
                }
            }

            // All risky work done — now commit the epoch advance.
            maw_core::refs::write_epoch_current(root, branch_oid)
                .map_err(|e| anyhow::anyhow!("failed to advance epoch ref: {e}"))?;

            // FF-path siblings: advance the per-workspace epoch ref to the new
            // tip (keeps `is_stale = base_epoch == current_epoch` consistent so
            // the next gate doesn't re-block the merge we just unblocked) and
            // materialize the absorbed paths into the worktree. The predicate
            // proved any dirty paths are disjoint from `ff_paths`, so this
            // cannot clobber local edits; the HEAD move now goes through the
            // guarded `set_head` primitive (bn-8flz invariant).
            for c in &classes {
                // bn-mq3b: a dirty sibling whose uncommitted edits are stale
                // against the absorbed tip is left EXACTLY where it is — no
                // epoch-ref move, no HEAD move, no materialization. It stays
                // stale relative to the new global epoch (like auto-rebase's
                // SkippedDirty), so the standard dirty guards protect it and a
                // later `maw ws sync` performs a real 3-way rebase. Advancing
                // it here would silently drop the epoch's hunks in those paths.
                if let SiblingPlan::SkipStaleDirty { stale_paths } = &c.plan {
                    notes.push(format!(
                        "  {}: left stale (NOT fast-forwarded) \u{2014} {} uncommitted path(s) \
                         also changed in the absorbed epoch(s): {} \u{2014} \
                         commit or stash them, then run: maw ws sync {}",
                        c.name,
                        stale_paths.len(),
                        stale_paths
                            .iter()
                            .take(5)
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", "),
                        c.name
                    ));
                    // bn-2fto: the skip is invisible in `maw ws history`
                    // otherwise — the field report's third Expected item. Record
                    // it so an agent can see WHY its workspace stayed behind.
                    record_ff_absorb_skip_op(
                        root,
                        &c.name,
                        &c.base_epoch,
                        branch_oid,
                        stale_paths,
                        &trigger,
                    );
                    continue;
                }
                if matches!(c.plan, SiblingPlan::SkipUnreadableHead) {
                    notes.push(format!(
                        "  {}: left stale (NOT fast-forwarded) \u{2014} its HEAD could not be \
                         read, so committed work ahead of its base cannot be ruled out; \
                         nothing was moved \u{2014} check: git -C {} status, then run: \
                         maw ws sync {}",
                        c.name,
                        c.ws_path.display(),
                        c.name
                    ));
                    continue;
                }
                if matches!(c.plan, SiblingPlan::FastForward) {
                    // bn-302v (was the bn-3ppf Stateright residuals, see
                    // crates/maw-assurance/tests/formal_model.rs):
                    // * B: take the sibling's rebase lock (try-lock; a held
                    //   lock means another maw process is rewriting it, so
                    //   skip it like auto-rebase's SkippedInUse) and RE-CHECK
                    //   HEAD and the dirty set under it, immediately before
                    //   writing. The classification-time dirty snapshot is
                    //   never used for the write.
                    // * A: materialize, then CAS-move HEAD (under git's own
                    //   HEAD.lock, so a racing `git commit` either lands first
                    //   and fails the CAS or fails itself), and ONLY THEN
                    //   write the sibling epoch ref (the snapshot diff base).
                    //   A crash or failure at any earlier point leaves the ref
                    //   at the old base: the sibling is merely stale, never
                    //   "ref new, files old" (which the next merge would turn
                    //   into a silent revert of the absorbed range).
                    // Residual window: an agent file write between the
                    // re-check and a path's materialization, or a HEAD move
                    // by a tool that bypasses HEAD.lock, is not excluded
                    // (agents take no maw lock).
                    let _ = maw::fp!("FP_FF_ABSORB_BEFORE_SIBLING_LOCK");
                    let prepared = match ff_advance_prepare(
                        root,
                        &c.name,
                        &c.ws_path,
                        &c.head_before,
                        branch_oid,
                        &ff_paths,
                    ) {
                        Ok(p) => p,
                        Err(skip) => {
                            notes.push(format!(
                                "  {}: left stale (NOT fast-forwarded) \u{2014} {} \u{2014} \
                                 run: maw ws sync {}",
                                c.name, skip.reason, c.name
                            ));
                            if !skip.stale_paths.is_empty() {
                                record_ff_absorb_skip_op(
                                    root,
                                    &c.name,
                                    &c.base_epoch,
                                    branch_oid,
                                    &skip.stale_paths,
                                    &trigger,
                                );
                            }
                            continue;
                        }
                    };
                    let dirty_paths = &prepared.dirty_paths;
                    let dirty = !dirty_paths.is_empty();
                    let ff_sync = match sync_ff_paths_in_worktree(
                        &c.ws_path,
                        &c.name,
                        prepared.expected_head,
                        branch_oid,
                        &ff_paths,
                        dirty_paths,
                    ) {
                        Ok(sync) => sync,
                        Err(reason) => {
                            notes.push(format!(
                                "  {}: left stale (NOT fast-forwarded) \u{2014} {reason}; its \
                                 epoch ref was not moved \u{2014} run: maw ws sync {}",
                                c.name, c.name
                            ));
                            continue;
                        }
                    };
                    // bn-302v: HEAD is at the absorbed tip; the epoch ref
                    // follows LAST. A failure here leaves the ref BEHIND HEAD
                    // (the safe direction: the workspace reads as stale).
                    let ref_result =
                        maw::fp!("FP_FF_ABSORB_BEFORE_SIBLING_EPOCH_REF").and_then(|()| {
                            maw_core::refs::write_ref(
                                root,
                                &maw_core::refs::workspace_epoch_ref(&c.name),
                                branch_oid,
                            )
                            .map_err(|e| anyhow::anyhow!("{e}"))
                        });
                    if let Err(e) = ref_result {
                        tracing::warn!(
                            workspace = %c.name,
                            error = %e,
                            "FF absorb: HEAD advanced but the workspace epoch ref write failed"
                        );
                        notes.push(format!(
                            "  {}: WARNING: HEAD advanced but its epoch ref could not be \
                             written ({e}); the workspace reads as stale \u{2014} run: \
                             maw ws sync {}",
                            c.name, c.name
                        ));
                    }
                    if ff_sync.index_not_reset {
                        notes.push(format!(
                            "  {}: WARNING: the index could not be reset to the new HEAD \
                             \u{2014} run: git -C {} reset (before committing)",
                            c.name,
                            c.ws_path.display()
                        ));
                    }
                    // bn-3gba: a sibling that was CLEAN before the FF-absorb
                    // must be clean at the absorbed tip afterwards. Assert it;
                    // `sync_ff_paths_in_worktree` only materializes the paths
                    // in the global `epoch..branch` range, so a sibling whose
                    // own base epoch predates `epoch_oid` can legitimately be
                    // left short — the repair completes it from HEAD.
                    //
                    // DELIBERATELY skipped for `dirty: true`: the FF-absorb
                    // safety predicate PROVED those uncommitted edits are
                    // disjoint from the FF range and preserves them on purpose.
                    // Asserting there would make the repair destroy real work.
                    if !dirty {
                        super::materialize_verify::verify_clean_materialization(
                            root,
                            &c.name,
                            &c.ws_path,
                            super::materialize_verify::MaterializeOp::FfAbsorbFastForward,
                        );
                    }
                    notes.push(if dirty {
                        format!(
                            "  {}: fast-forwarded to absorbed epoch (uncommitted edits preserved)",
                            c.name
                        )
                    } else {
                        format!("  {}: fast-forwarded to absorbed epoch", c.name)
                    });
                    // bn-p3m9: this workspace was more than one epoch behind
                    // the branch tip, so the absorbed range alone would have
                    // left stale blobs behind a HEAD that claims otherwise.
                    // Say so — a silent extra refresh is how the original bug
                    // stayed invisible for a whole session.
                    if ff_sync.extra_refreshed > 0 {
                        notes.push(format!(
                            "  {}: refreshed {} path(s) from earlier epoch(s) \
                             (workspace was more than one epoch behind)",
                            c.name, ff_sync.extra_refreshed
                        ));
                    }
                    if !ff_sync.extra_skipped_dirty.is_empty() {
                        notes.push(format!(
                            "  {}: WARNING: {} locally-edited path(s) are stale against the \
                             absorbed epoch and were NOT refreshed: {} \u{2014} \
                             commit or stash them, then run: maw ws sync {}",
                            c.name,
                            ff_sync.extra_skipped_dirty.len(),
                            ff_sync
                                .extra_skipped_dirty
                                .iter()
                                .take(5)
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                            c.name
                        ));
                    }
                    // bn-2fto: an FF-absorb advance moves the sibling's HEAD and
                    // epoch ref behind the agent's back. Until now nothing
                    // recorded it, so `maw ws history <ws>` jumped straight from
                    // `[create]` to whatever came next and the advance was
                    // untraceable. Record it as a zero-replay rebase (exactly
                    // what the `Rebase` payload documents for the fast-forward
                    // path) with the `absorb:ff(..)` trigger the replay path
                    // already uses.
                    let head_after = maw_git::GixRepo::open(&c.ws_path)
                        .ok()
                        .and_then(|r| r.rev_parse_opt("HEAD").ok().flatten())
                        .map_or_else(|| branch_oid.as_str().to_owned(), |h| h.to_string());
                    if head_after != c.head_before {
                        record_ff_absorb_advance_op(
                            root,
                            &c.name,
                            &c.base_epoch,
                            branch_oid.as_str(),
                            &c.head_before,
                            &head_after,
                            &trigger,
                        );
                    }
                }
            }

            // Also advance the target's per-workspace epoch ref. Otherwise
            // the merge's snapshot-replay anchor logic uses the stale ref,
            // treats the FF range as "uncommitted local edits", and double-
            // applies it onto the merge result — silent corruption (bn-3r8s).
            // The non-target loop above advanced sibling refs; the target
            // needs the same treatment.
            let target_epoch_ref = maw_core::refs::workspace_epoch_ref(target_workspace_name);
            if let Err(e) = maw_core::refs::write_ref(root, &target_epoch_ref, branch_oid) {
                tracing::warn!(
                    workspace = %target_workspace_name,
                    error = %e,
                    "failed to advance target workspace epoch ref after FF absorb"
                );
            }

            // Fast-forward the target workspace's worktree to the new branch
            // tip. Without this, the merge BUILD/COMMIT pipeline would later
            // diff the target worktree against the (post-absorb) epoch,
            // observe the FF range as a "missing" delta, and replay it as a
            // snapshot — overwriting the legitimate upstream content. Safety
            // for this is guaranteed by the predicate: the target's dirty
            // paths (if any) were already proven disjoint from the FF range.
            sync_target_worktree_to_epoch(
                &maw_core::model::layout::LayoutFlavor::detect_with_env(root)
                    .default_target_path(root, target_workspace_name),
                target_workspace_name,
                branch_oid,
            );

            eprintln!(
                "Absorbed {count} upstream commit(s) into epoch ({}..{}).",
                &epoch_oid.as_str()[..12],
                &branch_oid.as_str()[..12]
            );
            for note in &notes {
                eprintln!("{note}");
            }
            Ok(FfReconcile::Absorbed {
                new_epoch: branch_oid.clone(),
                count,
            })
        }
    }
}

/// Paths in `ws_path`'s worktree whose content differs from the index/HEAD
/// (modified, added, deleted, or untracked-but-not-ignored).
///
/// Used by the FF-absorb safety check to identify paths that a hard checkout
/// of the FF range would clobber. Errors propagate so callers refuse the
/// absorb before any epoch, workspace ref, HEAD, index, or worktree mutation.
fn dirty_paths_in_workspace(ws_path: &Path) -> Result<std::collections::BTreeSet<PathBuf>> {
    use std::collections::BTreeSet;

    let repo = maw_git::GixRepo::open(ws_path).map_err(|error| {
        anyhow::anyhow!(
            "failed to open workspace at {} for dirty-path inspection: {error}",
            ws_path.display()
        )
    })?;
    let entries = repo.status().map_err(|error| {
        anyhow::anyhow!(
            "failed to inspect workspace status at {}: {error}",
            ws_path.display()
        )
    })?;
    let mut paths = BTreeSet::new();
    for entry in entries {
        // Modified/Added/Deleted/Untracked/Renamed all flag the path as dirty
        // for the FF-absorb safety predicate. Renames only surface the new
        // path here; this loses the legacy "include old name" behaviour, but
        // FF-absorb only ever cares about the *current* worktree state — a
        // rename's old path is no longer present and so cannot collide with
        // the absorbed range.
        paths.insert(PathBuf::from(entry.path));
    }
    Ok(paths)
}

/// Materialize one tree blob into the worktree **preserving its git mode**.
///
/// bn-3gba: the implementation now lives in
/// [`super::materialize_verify::materialize_blob_with_mode`] so the FF-absorb
/// materializer and the post-materialization repair share ONE mode-preserving
/// writer (executable bit + symlink handling must never drift between them).
fn ff_materialize_blob(
    full: &Path,
    mode: maw_git::EntryMode,
    content: &[u8],
) -> std::io::Result<()> {
    super::materialize_verify::materialize_blob_with_mode(full, mode, content)
}

/// Materialize (or delete) one FF-absorbed path in `ws_path` from
/// `target_git`'s tree, preserving its git mode. Best-effort: every failure
/// is logged and swallowed (the merge re-snapshots before BUILD).
fn ff_apply_one_path(
    ws_repo: &maw_git::GixRepo,
    target_attrs: Option<&maw_lfs::AttrsMatcher>,
    ws_name: &str,
    ws_path: &Path,
    target_git: maw_git::GitOid,
    rel: &Path,
) {
    let full = ws_path.join(rel);
    let Some(rel_str) = rel.to_str() else {
        tracing::warn!(
            workspace = %ws_name,
            path = %rel.display(),
            "FF absorb: skipping non-UTF-8 path"
        );
        return;
    };
    // read_blob_at_path yields the entry mode so we can materialize
    // symlinks and the executable bit faithfully — a plain `fs::write`
    // corrupts both (see `ff_materialize_blob`).
    match ws_repo.read_blob_at_path(target_git, rel_str) {
        Ok(Some((mode, _oid, content))) => {
            let content = if matches!(
                mode,
                maw_git::EntryMode::Blob | maw_git::EntryMode::BlobExecutable
            ) {
                match super::lfs_materialize::smudge_content(
                    ws_repo,
                    target_attrs,
                    rel_str,
                    &content,
                ) {
                    Ok(Some(real_content)) => real_content,
                    Ok(None) => content,
                    Err(error) => {
                        tracing::warn!(
                            workspace = %ws_name,
                            path = %rel.display(),
                            error = %error,
                            "FF absorb: LFS smudge unavailable; retaining pointer"
                        );
                        content
                    }
                }
            } else {
                content
            };
            if let Some(parent) = full.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                tracing::warn!(
                    workspace = %ws_name,
                    path = %rel.display(),
                    error = %e,
                    "FF absorb: mkdir failed"
                );
                return;
            }
            if let Err(e) = ff_materialize_blob(&full, mode, &content) {
                tracing::warn!(
                    workspace = %ws_name,
                    path = %rel.display(),
                    error = %e,
                    "FF absorb: write failed"
                );
            }
        }
        Ok(None) => {
            // Path was deleted at target_oid; remove from worktree.
            // Use symlink_metadata().is_ok() (not exists(), which follows
            // symlinks and reports false for a *dangling* link): the
            // `git reset --keep` / `git checkout` this replaced removed a
            // stale (possibly broken) symlink, and leaving one behind lets
            // the next merge snapshot re-inject it as an untracked add,
            // undoing the epoch deletion. Matches `stash_apply` /
            // `ff_materialize_blob`.
            if full.symlink_metadata().is_ok()
                && let Err(e) = std::fs::remove_file(&full)
            {
                tracing::warn!(
                    workspace = %ws_name,
                    path = %rel.display(),
                    error = %e,
                    "FF absorb: unlink failed"
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                path = %rel.display(),
                error = %e,
                "FF absorb: read blob at target failed"
            );
        }
    }
}

/// Best-effort fast-forward of the merge target's worktree to a new commit
/// after an FF absorb.
///
/// On entry the worktree is detached at the pre-absorb epoch and may have
/// uncommitted edits to paths the FF-absorb safety predicate has already
/// proven disjoint from the FF range. Use `git checkout <oid> -- <path>` for
/// every absorbed path to update only those paths, then move HEAD to the new
/// commit so the workspace tracks the absorbed tip. Failures are logged but
/// non-fatal: the merge can still proceed because the merge engine
/// re-snapshots the target before BUILD.
/// What [`sync_ff_paths_in_worktree`] actually did, so the caller can report
/// the parts that are not implied by "fast-forwarded to absorbed epoch".
#[derive(Debug, Default)]
struct FfWorktreeSync {
    /// Paths outside the absorbed range that were stale in this worktree and
    /// had to be refreshed (bn-p3m9). Non-zero means the workspace was more
    /// than one epoch behind the branch tip.
    extra_refreshed: usize,
    /// Stale-but-locally-edited paths outside the absorbed range. These are
    /// NOT touched — the local edit wins — but the workspace is left with a
    /// worktree that does not match its new HEAD, so the caller must say so.
    extra_skipped_dirty: Vec<PathBuf>,
    /// bn-302v: HEAD moved but the index could not be reset to it. The
    /// caller warns: a `git commit` of that index would revert the range.
    index_not_reset: bool,
}

/// bn-302v: a fast-forward sibling that passed the re-check under its lock.
struct FfPrepared {
    /// The sibling's rebase lock, held until the advance (materialize, HEAD
    /// CAS, epoch ref, verify) is finished.
    _lock: super::sync::lock::WorkspaceRebaseLock,
    /// HEAD as classified; the HEAD CAS expects it.
    expected_head: maw_git::GitOid,
    /// The dirty set re-read under the lock. Materialization never writes a
    /// path that conflicts with it.
    dirty_paths: std::collections::BTreeSet<PathBuf>,
}

/// bn-302v: why an FF sibling was left stale at the re-check.
struct FfSkip {
    reason: String,
    /// Non-empty when the skip is a stale-dirty overlap (recorded in the
    /// workspace op log like the classification-time bn-mq3b skip).
    stale_paths: Vec<PathBuf>,
}

/// bn-302v: take the FF sibling's rebase lock and re-check it immediately
/// before it is written.
///
/// Re-runs the pure, Kani-verified [`classify_sibling`] on FRESH facts, with
/// the classification-time HEAD as the base: a HEAD that moved (a concurrent
/// commit) reads as committed-ahead, an unreadable HEAD fails closed, and a
/// new uncommitted edit to any path the advance would write (the sibling's
/// own HEAD..target delta plus the global FF range) is a stale-dirty
/// overlap. Only [`SiblingDecision::FastForward`] proceeds; everything else
/// leaves the sibling exactly in place.
///
/// A held lock (another maw process is rewriting this workspace) is a skip,
/// like the auto-rebase's `SkippedInUse`.
fn ff_advance_prepare(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    expected_head: &str,
    branch_oid: &GitOid,
    ff_paths: &std::collections::BTreeSet<PathBuf>,
) -> std::result::Result<FfPrepared, FfSkip> {
    let skip = |reason: String| FfSkip {
        reason,
        stale_paths: Vec::new(),
    };
    let lock = match super::sync::lock::WorkspaceRebaseLock::try_acquire(root, ws_name) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Err(skip(
                "in use by another maw process (its rebase lock is held)".to_owned(),
            ));
        }
        Err(e) => return Err(skip(format!("cannot take its rebase lock: {e}"))),
    };
    let expected: maw_git::GitOid = expected_head
        .parse()
        .map_err(|e| skip(format!("invalid classified HEAD {expected_head}: {e}")))?;
    let target_git: maw_git::GitOid = branch_oid
        .as_str()
        .parse()
        .map_err(|e| skip(format!("invalid absorb target: {e}")))?;
    let repo = maw_git::GixRepo::open(ws_path)
        .map_err(|e| skip(format!("cannot open the workspace repo: {e}")))?;
    let head = repo.rev_parse_opt("HEAD").ok().flatten();
    let dirty = dirty_paths_in_workspace(ws_path)
        .map_err(|e| skip(format!("cannot inspect it for local edits: {e:#}")))?;

    let mut stale_paths: Vec<PathBuf> = Vec::new();
    let Ok(decision) = classify_sibling::<std::convert::Infallible>(
        false,
        || {
            Ok(SiblingProbe {
                head: match head {
                    None => SiblingHead::Unreadable,
                    Some(h) if h == expected => SiblingHead::AtBase,
                    Some(_) => SiblingHead::Ahead,
                },
                dirty: !dirty.is_empty(),
            })
        },
        || {
            let delta = ff_own_stale_paths(&repo, ws_name, target_git).map(|mut own| {
                for p in ff_paths {
                    if !own.contains(p) {
                        own.push(p.clone());
                    }
                }
                own
            });
            stale_paths = maw_core::merge::ff_plan::stale_dirty_filter(delta, &dirty);
            !stale_paths.is_empty()
        },
    );
    match decision {
        SiblingDecision::FastForward => Ok(FfPrepared {
            _lock: lock,
            expected_head: expected,
            dirty_paths: dirty,
        }),
        SiblingDecision::SkipStaleDirty => Err(FfSkip {
            reason: format!(
                "{} uncommitted path(s) edited after classification also change in the \
                 absorbed epoch(s): {} \u{2014} commit or stash them",
                stale_paths.len(),
                stale_paths
                    .iter()
                    .take(5)
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            stale_paths,
        }),
        SiblingDecision::SkipUnreadableHead => Err(skip(
            "its HEAD became unreadable after classification".to_owned(),
        )),
        SiblingDecision::AlreadySynced | SiblingDecision::Replay | SiblingDecision::BlockAbsorb => {
            Err(skip(format!(
                "its HEAD moved after classification ({} -> {}): a concurrent commit landed",
                &expected_head[..expected_head.len().min(12)],
                head.map_or_else(|| "?".to_owned(), |h| h.to_string()[..12].to_owned())
            )))
        }
    }
}

/// Update a non-target workspace's worktree to reflect an absorbed FF range.
///
/// Two coordinated updates happen:
///
/// 1. Every path whose blob differs between the workspace's own `HEAD` tree
///    and `target_oid`'s tree is materialised from the target tree.
/// 2. The worktree's `HEAD` is rewritten to point at `target_oid`, leaving
///    the index reset to match. Without this step, downstream merge
///    helpers that compare workspace `HEAD` to the (now-advanced) epoch
///    would treat the workspace as having committed work — and read blobs
///    from `HEAD:<path>` rather than the working copy, dropping
///    uncommitted edits.
///
/// bn-p3m9: step 1 used to materialise only `ff_paths` — the delta of the
/// GLOBAL pre-absorb epoch against the branch tip. That is correct only when
/// the sibling's own baseline equals the global pre-absorb epoch. A sibling
/// that is more than one epoch behind (e.g. the epoch was advanced by `maw
/// epoch sync` after a direct trunk commit, which does not touch live
/// workspaces) never got the paths in `ws_HEAD..pre_absorb_epoch` written,
/// yet step 2 still moved its HEAD and index to the tip. Those paths then sat
/// in the worktree holding the OLD blobs, and `git status` showed them as a
/// local revert of the skipped commit — silent working-tree corruption. The
/// path set is now derived from this workspace's own HEAD, exactly like
/// [`sync_target_worktree_to_epoch`] already does for the merge target.
///
/// The FF-absorb safety predicate only proved that dirty paths are disjoint
/// from `ff_paths`, so paths outside that range may carry genuine local
/// edits. Those are skipped (never clobbered) and reported back to the caller.
///
/// bn-302v: HEAD moves by compare-and-swap from `expected_head` and only
/// after materialization. Any failure before the HEAD move returns `Err`
/// with a reason; the caller then leaves the sibling's epoch ref at its old
/// base (stale, never "ref new, files old"). The caller holds the sibling's
/// rebase lock and passes the dirty set it re-read under that lock.
#[expect(
    clippy::too_many_lines,
    reason = "bn-302v: materialize -> HEAD CAS -> index reset is one ordered sequence; splitting it hides the ordering"
)]
fn sync_ff_paths_in_worktree(
    ws_path: &Path,
    ws_name: &str,
    expected_head: maw_git::GitOid,
    target_oid: &GitOid,
    ff_paths: &std::collections::BTreeSet<PathBuf>,
    dirty_paths: &std::collections::BTreeSet<PathBuf>,
) -> std::result::Result<FfWorktreeSync, String> {
    let mut report = FfWorktreeSync::default();
    if !ws_path.exists() {
        return Err("the workspace directory is missing".to_owned());
    }
    if let Err(e) = maw::fp!("FP_FF_ABSORB_BEFORE_SIBLING_MATERIALIZE") {
        tracing::warn!(workspace = %ws_name, error = %e, "FF absorb: materialize failed");
        return Err(format!("materialize failed ({e}); nothing was written"));
    }
    let oid = target_oid.as_str();

    // Open the workspace as its own gix repo (per-worktree git dir).
    let ws_repo = match maw_git::GixRepo::open(ws_path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "failed to open workspace repo during FF absorb"
            );
            return Err(format!(
                "cannot open the workspace repo ({e}); nothing was written"
            ));
        }
    };

    // maw-git OID for blob reads (the param is maw-core's String-backed
    // GitOid; read_blob_at_path wants maw-git's byte-backed one).
    let target_git: maw_git::GitOid = match oid.parse() {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "invalid target OID during FF absorb"
            );
            return Err(format!("invalid absorb target ({e}); nothing was written"));
        }
    };
    let target_attrs = ws_repo.load_gitattributes_at_commit(oid);

    // bn-p3m9: the authoritative path set is this workspace's own
    // HEAD-tree → target-tree diff. `ff_paths` is kept as the floor (and as
    // the fallback when HEAD or the diff is unreadable) so a read failure can
    // only ever under-report, never regress the pre-fix behaviour.
    let own_paths = ff_own_stale_paths(&ws_repo, ws_name, target_git);
    let mut to_apply: std::collections::BTreeSet<PathBuf> = ff_paths.clone();
    if let Some(own) = own_paths {
        // bn-27n7: the pure, Kani-verified split. A dirty-conflicting path
        // outside the absorbed range is never clobbered; the caller warns so
        // the operator can run a real sync.
        let split = maw_core::merge::ff_plan::split_own_delta(own, ff_paths, dirty_paths);
        report.extra_refreshed += split.refresh.len();
        report.extra_skipped_dirty.extend(split.skipped_dirty);
        to_apply.extend(split.refresh);
    }

    if !to_apply.is_empty() {
        // Materialize each stale path from the target tree. Paths inside the
        // absorbed range were proven un-edited by the pre-FF safety
        // predicate; paths outside it were filtered against the dirty set
        // above. Either way this cannot clobber a local edit.
        //
        // Apply deletions deepest-first, then upserts shallowest-first. This
        // order is required for directory/file transitions. For example, a
        // target that replaces `shape/old.txt` with the file `shape` must
        // remove the child before it can remove the now-empty directory and
        // write the file. The opposite transition requires deleting the old
        // `shape` file before creating `shape/new.txt` below it.
        // bn-13aze: a directory holding ignored or untracked content (or an
        // empty one) where the target has a file, or an ignored or untracked
        // file where the target needs a directory, is kept: the target's
        // entries at and under it are not written (they are committed in
        // the target), and the conflict is reported below.
        let kept_all = ws_repo
            .directories_checkout_would_keep(target_git, ws_path)
            .map_err(|e| {
                format!("cannot tell which of its files to keep ({e}); nothing was written")
            })?;
        let at_or_under = |rel: &Path, k: &Path| rel == k || rel.starts_with(k);
        let kept: Vec<PathBuf> = kept_all
            .into_iter()
            .filter(|k| to_apply.iter().any(|rel| at_or_under(rel, k)))
            .collect();
        // bn-k8848: recorded before HEAD moves. From then on the index holds
        // the target's entries there, and without the record the next capture
        // would read the user's entry as their deletion.
        ws_repo
            .note_kept_paths(&kept, target_git)
            .map_err(|e| format!("cannot record the kept paths ({e}); nothing was written"))?;
        let mut deletions = Vec::new();
        let mut upserts = Vec::new();
        for rel in to_apply {
            let target_is_blob = rel.to_str().is_some_and(|rel_str| {
                matches!(ws_repo.read_blob_at_path(target_git, rel_str), Ok(Some(_)))
            });
            if target_is_blob {
                if kept.iter().any(|k| at_or_under(&rel, k)) {
                    continue;
                }
                upserts.push(rel);
            } else {
                deletions.push(rel);
            }
        }
        deletions.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| a.cmp(b))
        });
        upserts.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });
        for rel in deletions.iter().chain(&upserts) {
            ff_apply_one_path(
                &ws_repo,
                target_attrs.as_ref(),
                ws_name,
                ws_path,
                target_git,
                rel,
            );
        }
        report_kept_paths(
            ws_path,
            ws_name,
            "absorbed epoch",
            &kept,
            Some(&expected_head.to_string()),
            oid,
        );
    }

    // Move HEAD to the new epoch without touching the working tree (so
    // uncommitted edits in disjoint paths survive), then align the index.
    // bn-rah2: the guarded native `set_head` primitive (atomic write +
    // reflog) replaces the old raw `std::fs::write(HEAD)` — no production
    // HEAD movement outside guarded native primitives (bn-8flz).
    // bn-302v: a compare-and-swap from the classified HEAD under git's own
    // HEAD.lock, so a commit that landed after the re-check is never moved
    // off. On failure the caller leaves the epoch ref at the old base.
    let cas = maw::fp!("FP_FF_ABSORB_BEFORE_SIBLING_SETHEAD").and_then(|()| {
        ws_repo
            .set_head_detached_cas(expected_head, target_git)
            .map_err(|e| anyhow::anyhow!("{e}"))
    });
    if let Err(e) = cas {
        tracing::warn!(
            workspace = %ws_name,
            error = %e,
            "FF absorb: HEAD compare-and-swap failed; sibling left stale"
        );
        return Err(format!(
            "HEAD was not moved ({e}); absorbed paths already written into the \
             worktree remain as uncommitted changes"
        ));
    }

    // Re-open after HEAD rewrite so unstage_all() sees the new HEAD.
    let ws_repo_post = match maw_git::GixRepo::open(ws_path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "failed to re-open workspace repo after FF HEAD rewrite"
            );
            report.index_not_reset = true;
            return Ok(report);
        }
    };
    if let Err(e) = ws_repo_post.unstage_all() {
        tracing::warn!(
            workspace = %ws_name,
            error = %e,
            "FF absorb: failed to reset the index to the new HEAD"
        );
        report.index_not_reset = true;
    }
    Ok(report)
}

/// bn-mq3b: the uncommitted paths in `ws_path` that ALSO changed between the
/// workspace's own `HEAD` and the absorb target `branch_oid`.
///
/// A non-empty result means a fast-forward of this dirty sibling is UNSAFE:
/// advancing HEAD to `branch_oid` would strand the stale worker content behind
/// a HEAD that claims the new epoch, and the sibling's next commit would then
/// silently revert the epoch's hunks in those paths (the bn-2fto data-loss
/// class). The caller must leave such a sibling stale instead.
///
/// Fails CLOSED: when the stale set cannot be computed (unreadable HEAD/tree),
/// every dirty path is returned so the caller never advances a dirty worktree
/// it cannot prove safe. An empty result means the FF is provably safe — the
/// dirty paths are disjoint from everything the absorb changes.
fn ff_dirty_stale_conflict(
    ws_path: &Path,
    ws_name: &str,
    branch_oid: &GitOid,
    dirty: &std::collections::BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    if dirty.is_empty() {
        return Vec::new();
    }
    let all_dirty = || dirty.iter().cloned().collect::<Vec<_>>();
    let Ok(ws_repo) = maw_git::GixRepo::open(ws_path) else {
        return all_dirty();
    };
    let Ok(target_git) = branch_oid.as_str().parse::<maw_git::GitOid>() else {
        return all_dirty();
    };
    // `None` means the stale set could not be computed. bn-27n7: the pure
    // filter fails closed by returning every dirty path so the caller never
    // advances a dirty worktree it cannot prove safe.
    maw_core::merge::ff_plan::stale_dirty_filter(
        ff_own_stale_paths(&ws_repo, ws_name, target_git),
        dirty,
    )
}

/// bn-2fto: record an FF-absorb fast-forward of a sibling in its op log so
/// `maw ws history <ws>` shows the advance.
///
/// The advance moves the sibling's epoch ref, HEAD and index while the agent is
/// working in it. Nothing recorded it before, so history jumped from `[create]`
/// straight to the agent's own later operations and the epoch transition was
/// untraceable (field-report Expected item 3).
///
/// Reuses `OpPayload::Rebase` with zero replayed commits — the payload already
/// documents that shape as "fast-forward path" — and the same `absorb:ff(..)`
/// trigger string the FF-absorb *replay* path passes down to the rebase engine,
/// so both halves of an absorb read identically in history.
///
/// Best-effort: a failure is logged and never aborts an absorb that already
/// completed.
fn record_ff_absorb_advance_op(
    root: &Path,
    ws_name: &str,
    old_epoch: &str,
    new_epoch: &str,
    old_head: &str,
    new_head: &str,
    trigger: &str,
) {
    let Ok(ws_id) = WorkspaceId::new(ws_name) else {
        return;
    };
    super::sync::rebase::record_rebase_op(
        root, ws_name, &ws_id, old_epoch, new_epoch, old_head, new_head, 0, 0, trigger,
    );
}

/// bn-2fto: record an FF-absorb sibling that was deliberately LEFT STALE
/// (bn-mq3b's `SkipStaleDirty`) in its op log.
///
/// A skip is as important to see as an advance: the agent's workspace stayed
/// behind the epoch on purpose, and `maw ws history <ws>` is where it should be
/// able to find out why. `Annotate` (rather than a new `OpPayload` variant)
/// keeps the oplog schema additive — an older maw reading a newer log still
/// deserializes the entry, the same rationale
/// [`super::materialize_verify`] uses for its repair records.
///
/// Best-effort: every failure is logged and none abort the absorb.
fn record_ff_absorb_skip_op(
    root: &Path,
    ws_name: &str,
    old_epoch: &str,
    new_epoch: &GitOid,
    stale_paths: &[PathBuf],
    trigger: &str,
) {
    let Ok(ws_id) = WorkspaceId::new(ws_name) else {
        return;
    };
    let previous_head = match read_head(root, &ws_id) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "FF absorb: oplog head unreadable; skip annotation not recorded"
            );
            return;
        }
    };

    let sample: Vec<String> = stale_paths
        .iter()
        .take(5)
        .map(|p| p.display().to_string())
        .collect();

    let mut data: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    data.insert("bone".to_owned(), "bn-2fto".into());
    data.insert("reason".to_owned(), "dirty-stale".into());
    data.insert("old_epoch".to_owned(), old_epoch.into());
    data.insert("new_epoch".to_owned(), new_epoch.as_str().into());
    data.insert("trigger".to_owned(), trigger.into());
    data.insert("stale_path_count".to_owned(), stale_paths.len().into());
    data.insert(
        "stale_paths".to_owned(),
        serde_json::Value::from(
            stale_paths
                .iter()
                .map(|p| serde_json::Value::from(p.display().to_string()))
                .collect::<Vec<_>>(),
        ),
    );
    data.insert(
        "summary".to_owned(),
        format!(
            "left stale at {} (not fast-forwarded to {}): {} uncommitted path(s) also changed in \
             the absorbed epoch(s): {}",
            &old_epoch[..old_epoch.len().min(8)],
            &new_epoch.as_str()[..new_epoch.as_str().len().min(8)],
            stale_paths.len(),
            sample.join(", ")
        )
        .into(),
    );

    let op = Operation {
        parent_ids: previous_head.iter().cloned().collect(),
        workspace_id: ws_id.clone(),
        timestamp: super::now_timestamp_iso8601(),
        payload: OpPayload::Annotate {
            key: "ff-absorb-skipped".to_owned(),
            data,
        },
    };

    if let Err(e) =
        append_operation_with_runtime_checkpoint(root, &ws_id, &op, previous_head.as_ref())
    {
        tracing::warn!(
            workspace = %ws_name,
            error = %e,
            "FF absorb: failed to append skip annotation (non-fatal)"
        );
    }
}

/// bn-p3m9: paths whose blob differs between the workspace's own `HEAD` tree
/// and `target_git`'s tree — the set that actually has to be materialised to
/// make the worktree match the HEAD this absorb is about to install.
///
/// Returns `None` (rather than an empty set) when HEAD or the diff cannot be
/// read, so the caller can fall back to the global FF path set instead of
/// silently materialising nothing.
fn ff_own_stale_paths(
    ws_repo: &maw_git::GixRepo,
    ws_name: &str,
    target_git: maw_git::GitOid,
) -> Option<Vec<PathBuf>> {
    let head = match ws_repo.rev_parse_opt("HEAD") {
        Ok(Some(h)) => h,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "FF absorb: rev-parse HEAD failed; falling back to global FF path set"
            );
            return None;
        }
    };
    let head_tree = match ws_repo.read_commit(head) {
        Ok(c) => c.tree_oid,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "FF absorb: read HEAD commit failed; falling back to global FF path set"
            );
            return None;
        }
    };
    let target_tree = match ws_repo.read_commit(target_git) {
        Ok(c) => c.tree_oid,
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "FF absorb: read target commit failed; falling back to global FF path set"
            );
            return None;
        }
    };
    match ws_repo.diff_trees(Some(head_tree), target_tree) {
        Ok(diff) => Some(diff.into_iter().map(|e| PathBuf::from(e.path)).collect()),
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "FF absorb: diff_trees failed; falling back to global FF path set"
            );
            None
        }
    }
}

#[allow(clippy::too_many_lines)]
fn sync_target_worktree_to_epoch(
    target_ws_path: &Path,
    target_workspace_name: &str,
    target_oid: &GitOid,
) {
    if !target_ws_path.exists() {
        return;
    }
    let oid = target_oid.as_str();

    // Equivalent to `git reset --keep <oid>` in our setting: the caller has
    // already proven that no locally modified path conflicts with a path
    // changed between HEAD and `<oid>`, including directory/file prefixes, so
    // materialising every (HEAD, target) diff path from the target tree is
    // safe and never clobbers user edits in disjoint paths. We then move
    // HEAD and reset the index. Failures are logged non-fatally.
    let ws_repo = match maw_git::GixRepo::open(target_ws_path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                workspace = %target_workspace_name,
                error = %e,
                "failed to open target workspace repo during FF absorb"
            );
            return;
        }
    };

    let head_oid = match ws_repo.rev_parse_opt("HEAD") {
        Ok(Some(h)) => Some(h),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                workspace = %target_workspace_name,
                error = %e,
                "rev-parse HEAD failed during FF absorb"
            );
            return;
        }
    };
    let target_git: maw_git::GitOid = match oid.parse() {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(
                workspace = %target_workspace_name,
                error = %e,
                "invalid target OID during FF absorb"
            );
            return;
        }
    };
    let target_attrs = ws_repo.load_gitattributes_at_commit(oid);
    // Resolve commit OIDs to tree OIDs so diff_trees compares the trees, not
    // the commit headers.
    let head_tree = head_oid.and_then(|h| ws_repo.read_commit(h).ok().map(|c| c.tree_oid));
    let target_tree = match ws_repo.read_commit(target_git).map(|c| c.tree_oid) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                workspace = %target_workspace_name,
                error = %e,
                "read target commit failed during FF absorb"
            );
            return;
        }
    };
    let diff = match ws_repo.diff_trees(head_tree, target_tree) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(
                workspace = %target_workspace_name,
                error = %e,
                "diff_trees failed during FF absorb"
            );
            return;
        }
    };
    // bn-13aze: keep (never replace) a directory holding ignored or
    // untracked content (or an empty one) where the target has a file, and
    // an ignored or untracked file where the target needs a directory; the
    // target's entries there are committed and reported below.
    // bn-k8848: recorded before HEAD moves, as in `sync_ff_paths_in_worktree`.
    let kept = ws_repo
        .directories_checkout_would_keep(target_git, target_ws_path)
        .and_then(|all| {
            let kept: Vec<PathBuf> = all
                .into_iter()
                .filter(|k| diff.iter().any(|e| Path::new(&e.path).starts_with(k)))
                .collect();
            ws_repo.note_kept_paths(&kept, target_git)?;
            Ok(kept)
        });
    let kept = match kept {
        Ok(kept) => kept,
        Err(e) => {
            eprintln!(
                "  WARNING: '{target_workspace_name}' was not updated to the absorbed commits: \
                 cannot record the paths to keep ({e})\n    Check: maw doctor"
            );
            return;
        }
    };
    for entry in diff {
        let rel = std::path::PathBuf::from(&entry.path);
        let full = target_ws_path.join(&rel);
        // Mode-faithful materialization (symlink / exec bit), matching the
        // `git reset --keep <oid>` this replaced; a plain write corrupts
        // symlinks and drops the executable bit (see `ff_materialize_blob`).
        match ws_repo.read_blob_at_path(target_git, &entry.path) {
            // bn-k8848 (finding 5): only the WRITES at and under a kept path
            // are skipped, as in `sync_ff_paths_in_worktree`. A deletion of
            // an old committed file under a kept directory still runs (the
            // file is tracked and committed; left behind it would linger as
            // an untracked file nobody made).
            Ok(Some(_)) if kept.iter().any(|k| rel == *k || rel.starts_with(k)) => {}
            Ok(Some((mode, _oid, content))) => {
                let content = if matches!(
                    mode,
                    maw_git::EntryMode::Blob | maw_git::EntryMode::BlobExecutable
                ) {
                    match super::lfs_materialize::smudge_content(
                        &ws_repo,
                        target_attrs.as_ref(),
                        &entry.path,
                        &content,
                    ) {
                        Ok(Some(real_content)) => real_content,
                        Ok(None) => content,
                        Err(error) => {
                            tracing::warn!(
                                workspace = %target_workspace_name,
                                path = %rel.display(),
                                error = %error,
                                "FF absorb (target): LFS smudge unavailable; retaining pointer"
                            );
                            content
                        }
                    }
                } else {
                    content
                };
                if let Some(parent) = full.parent()
                    && let Err(e) = std::fs::create_dir_all(parent)
                {
                    tracing::warn!(
                        workspace = %target_workspace_name,
                        path = %rel.display(),
                        error = %e,
                        "FF absorb (target): mkdir failed"
                    );
                    continue;
                }
                if let Err(e) = ff_materialize_blob(&full, mode, &content) {
                    tracing::warn!(
                        workspace = %target_workspace_name,
                        path = %rel.display(),
                        error = %e,
                        "FF absorb (target): write failed"
                    );
                }
            }
            Ok(None) => {
                // symlink_metadata().is_ok() (not exists(), which follows
                // symlinks and is false for a *dangling* link) so a stale
                // broken symlink at an epoch-deleted path is removed, as
                // the replaced `git reset --keep` did. See the matching
                // comment in `ff_apply_one_path`.
                if full.symlink_metadata().is_ok()
                    && let Err(e) = std::fs::remove_file(&full)
                {
                    tracing::warn!(
                        workspace = %target_workspace_name,
                        path = %rel.display(),
                        error = %e,
                        "FF absorb (target): unlink failed"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    workspace = %target_workspace_name,
                    path = %rel.display(),
                    error = %e,
                    "FF absorb (target): read blob failed"
                );
            }
        }
    }
    // Move HEAD and align the index with the new HEAD. bn-rah2: guarded
    // native `set_head` (atomic write + reflog) replaces the raw
    // `std::fs::write(HEAD)` — no production HEAD movement outside guarded
    // native primitives (bn-8flz).
    //
    // bn-1jfui: when HEAD already resolves to the target, leave it alone. In
    // the consolidated layout the target is the repo root checked out ON the
    // branch being absorbed, so HEAD reads `target` through the branch ref.
    // Rewriting it as a raw OID detached the root; if the merge then failed
    // after the absorb, the user's next trunk `git commit` landed off the
    // branch and the next merge orphaned it.
    if head_oid == Some(target_git) {
        tracing::debug!(
            workspace = %target_workspace_name,
            "FF absorb (target): HEAD already at the absorbed tip; not rewriting it"
        );
    } else if let Err(e) = ws_repo.set_head_detached(target_git) {
        tracing::warn!(
            workspace = %target_workspace_name,
            error = %e,
            "FF absorb (target): failed to write HEAD"
        );
        return;
    }
    if let Ok(repo_post) = maw_git::GixRepo::open(target_ws_path) {
        let _ = repo_post.unstage_all();
    }
    report_kept_paths(
        target_ws_path,
        target_workspace_name,
        "absorbed epoch",
        &kept,
        head_oid.map(|h| h.to_string()).as_deref(),
        oid,
    );
}

/// Diagnostic classification of a post-PREPARE branch divergence.
///
/// Runs the same predicate as [`reconcile_epoch_with_branch`] but never
/// modifies state — by the time PREPARE has completed, the merge candidate's
/// parent is pinned to the pre-PREPARE epoch and a mid-flight FF absorb
/// would invalidate it. Returns a suffix to append to the existing
/// "diverged since PREPARE" error message:
///
/// * empty string when the divergence is a fork or a safe FF with nothing
///   useful to add,
/// * a `\n  Affected workspace(s): …` line when a retry would be blocked
///   by in-flight workspaces.
fn classify_post_prepare_divergence(
    root: &Path,
    target_workspace_name: &str,
    epoch_oid: &GitOid,
    branch_oid: &GitOid,
) -> Result<String> {
    if epoch_oid.as_str() == branch_oid.as_str() {
        return Ok(String::new());
    }

    let repo = super::ff_absorb::open_repo(root)?;
    let epoch_git: maw_git::GitOid = epoch_oid
        .as_str()
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid epoch OID '{}': {e}", epoch_oid.as_str()))?;
    let branch_git: maw_git::GitOid = branch_oid
        .as_str()
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid branch OID '{}': {e}", branch_oid.as_str()))?;

    if !super::ff_absorb::is_strict_ancestor(&repo, &epoch_git, &branch_git)? {
        return Ok(String::new());
    }

    let ff_paths = super::ff_absorb::compute_ff_changed_paths(&repo, &epoch_git, &branch_git)?;
    let backend = get_backend()?;
    let workspaces_info = backend
        .list()
        .map_err(|e| anyhow::anyhow!("failed to list workspaces: {e}"))?;

    let mut ws_touched: Vec<super::ff_absorb::WorkspaceTouchedPaths> = Vec::new();
    for info in workspaces_info {
        let name = info.id.as_str();
        if name == target_workspace_name {
            continue;
        }
        let touched = super::touched::collect_touched_workspace(&backend, &info.id)?;
        ws_touched.push(super::ff_absorb::WorkspaceTouchedPaths {
            name: touched.workspace,
            paths: touched.touched_paths.into_iter().collect(),
        });
    }

    Ok(
        match super::ff_absorb::evaluate_ff_safety(&ff_paths, &ws_touched) {
            super::ff_absorb::FfAbsorbDecision::Safe => String::new(),
            super::ff_absorb::FfAbsorbDecision::Blocked {
                affected_workspaces,
            } => format!(
                "\n  Affected workspace(s): {}",
                affected_workspaces.join(", ")
            ),
        },
    )
}

// ---------------------------------------------------------------------------
// Main merge function
// ---------------------------------------------------------------------------

/// Run the merge state machine: PREPARE → BUILD → VALIDATE → COMMIT → CLEANUP.
///
/// This uses the Manifold merge engine and state machine.
#[allow(clippy::too_many_lines)]
#[instrument(skip(opts), fields(workspaces = ?workspaces))]
pub fn merge(workspaces: &[String], opts: &MergeOptions<'_>) -> Result<()> {
    let MergeOptions {
        destroy_after,
        confirm,
        message,
        dry_run,
        format,
        target_workspace,
        target_branch,
        target_change_id,
        target_updates_epoch,
        ref resolve,
        ref resolve_all,
        verbose,
        force: _force,
        auto_rebase_siblings: auto_rebase_override,
    } = *opts;
    // `_force` is not used here — the check site reads `opts.force` directly
    // to avoid a shadowing conflict with the local `force` elsewhere.
    let ws_to_merge = workspaces.to_vec();
    let text_mode = format != OutputFormat::Json;

    macro_rules! textln {
        ($($arg:tt)*) => {
            if text_mode {
                println!($($arg)*);
            }
        };
    }

    if ws_to_merge.is_empty() {
        textln!("No workspaces to merge.");
        return Ok(());
    }
    // bn-2dyz: refuse quarantines before any lock or epoch mutation.
    for ws in &ws_to_merge {
        super::refuse_quarantine_operand(ws, "maw ws merge")?;
    }

    let root = repo_root()?;
    // bn-hcbc8: an unparseable config refuses the merge BEFORE the lock, the
    // FF-absorb reconcile, or PREPARE — never silently run on defaults.
    let manifold_config_preflight = super::require_manifold_config(&root, "maw ws merge")?;
    // bn-13rc: hold the repo-level epoch lock for the WHOLE merge — the
    // FF-absorb reconcile below, PREPARE→BUILD→COMMIT, sibling auto-rebase, and
    // cleanup all read-modify-write shared epoch state. Acquired here (before
    // reconcile_epoch_with_branch, which mutates the epoch even under
    // --dry-run's FF-absorb path) and held via RAII until the function returns.
    // Epoch lock FIRST; the sibling auto-rebase takes per-workspace locks under
    // it (see epoch_lock ordering rule). `--check`/`--plan` never reach here.
    let _epoch_lock = crate::epoch_lock::EpochLock::acquire(&root, "ws merge")?;
    // bn-1fcox: under the epoch lock a COMMIT/CLEANUP journal is provably
    // orphaned (a live merge holds this lock for its whole run). Finish it if
    // its commit landed, abort it if it provably did not — BEFORE FF-absorb
    // and PREPARE, both of which refuse under it. Pre-COMMIT journals stay
    // with PREPARE's orphan takeover. `--dry-run` never mutates here.
    if !dry_run {
        recover::before_merge(&root)?;
    }
    // bn-2rnq: snapshot every sibling's committed HEAD BEFORE any epoch mutation
    // (FF-absorb reconcile, PREPARE→COMMIT, sibling auto-rebase). We are inside
    // the epoch lock, so no sibling can move under us between here and the audit.
    let invariant_pre = super::invariant_audit::capture(&root);
    let maw_config = MawConfig::load(&root)?;
    let default_ws = target_workspace;
    let into_target = target_change_id.unwrap_or(default_ws);
    let branch = target_branch;
    let branch_ref = format!("refs/heads/{branch}");
    let branch_before_oid = maw_core::refs::read_ref(&root, &branch_ref)?.ok_or_else(|| {
        anyhow::anyhow!(
            "Target branch '{branch}' does not exist.
  To fix: create the branch first or repair change metadata, then retry."
        )
    })?;

    // Reconcile epoch with branch when they have diverged. If the branch is
    // strictly ahead of the epoch (a fast-forward) and no in-flight workspace
    // touches a file in the FF range, transparently absorb the upstream
    // commits into the epoch (bn-11ip). Otherwise bail with the legacy
    // "diverged" error, augmented with the affected workspace list when the
    // FF was a candidate but blocked.
    if target_updates_epoch && let Ok(Some(epoch_oid)) = maw_core::refs::read_epoch_current(&root) {
        let reconcile = reconcile_epoch_with_branch(
            &root,
            branch,
            default_ws,
            &epoch_oid,
            &branch_before_oid,
            manifold_config_preflight.merge.auto_absorb_ff,
        )?;

        // FF-absorb is a distinct epoch mutation that happens before the merge
        // sources become direct operands. Audit it at this boundary so a
        // source whose committed work was lost during absorb is not hidden by
        // the final merge audit's source exclusions. This also covers later
        // early returns such as --dry-run and an empty merge.
        if matches!(reconcile, FfReconcile::Absorbed { .. }) {
            super::invariant_audit::finish(
                &root,
                &invariant_pre,
                &[default_ws],
                "ws merge FF-absorb",
            )?;
        }
    }

    // Reject merging the default workspace
    if ws_to_merge.iter().any(|ws| ws == default_ws) {
        bail!(
            "Cannot merge the default workspace \u{2014} it is the merge target, not a source.\n\
             \n  To advance {branch} to include your edits in {default_ws}:\n\
             \n    maw push --advance\n\
             \n  This updates refs/heads/{branch} to the current epoch and pushes."
        );
    }

    if let Some(target_change) = target_change_id {
        for ws_name in &ws_to_merge {
            let ws_meta = super::metadata::read(&root, ws_name).unwrap_or_default();
            if let Some(source_change) = ws_meta.change_id
                && source_change != target_change
            {
                bail!(
                    "Workspace '{ws_name}' belongs to change '{source_change}' and cannot merge into change '{target_change}'.\n  To fix: merge it into its own change target, or recreate workspace with the intended --change."
                );
            }
        }
    }

    let stale_sources = stale_merge_sources(&ws_to_merge)?;
    if !stale_sources.is_empty() {
        bail!("{}", stale_merge_block_message(&stale_sources));
    }

    let backend = get_backend()?;
    let sources = parse_workspace_ids(&ws_to_merge)?;
    validate_workspace_dirs(&sources, &backend)?;

    if dry_run {
        return preview_merge(&ws_to_merge, &root, into_target, format);
    }

    run_hooks(&maw_config.hooks.pre_merge, "pre-merge", &root, true)?;

    if ws_to_merge.len() == 1 {
        textln!("Adopting workspace: {}", ws_to_merge[0]);
    } else {
        textln!("Merging workspaces: {}", ws_to_merge.join(", "));
    }
    textln!();

    // Set up paths (layout-aware: v2 → `<root>/ws/default`, consolidated → root).
    let layout_flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(&root);
    let manifold_dir = layout_flavor.manifold_dir(&root);

    // bn-yyx: record the integration start so the event log carries an
    // anchoring entry the agent can use to bound `maw merge events --since`.
    // bn-1lj2: route through the layout-aware manifold dir (the same one
    // `emit_integration_completed` uses below) so started+completed land in
    // the same oplog under the consolidated `.maw/manifold/`.
    emit_integration_started(&manifold_dir, &ws_to_merge, into_target, false);
    // bn-38xw0: `default_ws` here is the merge TARGET (`--into ws:<name>`),
    // not necessarily the default workspace. Only the default resolves to the
    // repo root in the consolidated layout.
    let default_ws_path =
        layout_flavor.target_workspace_path(&root, default_ws, maw_config.default_workspace());
    // bn-20fp: snapshot the uncommitted-tracked trunk files BEFORE the merge
    // mutates anything. bn-1xmk preserves and replays these across the merge
    // (pinning a recovery snapshot); listing them here lets the merge JSON's
    // `warnings[]` name exactly what was preserved.
    let dirty_trunk_preserved: Vec<String> = if default_ws_path.exists() {
        list_dirty_trunk_tracked_files(&default_ws_path)
    } else {
        Vec::new()
    };
    // In the consolidated layout the privileged target IS the root checkout —
    // there's no `.maw/workspaces/default/` for the backend to inspect, so
    // skip the per-workspace base-epoch probe. The merge engine derives the
    // pre-merge epoch from the current epoch ref directly.
    let target_base_epoch_before = if default_ws_path.exists() && !default_ws_path.eq(&root) {
        let target_ws_id = WorkspaceId::new(default_ws)
            .map_err(|e| anyhow::anyhow!("invalid target workspace '{default_ws}': {e}"))?;
        Some(
            backend
                .status(&target_ws_id)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "failed to inspect target workspace '{default_ws}' before merge: {e}"
                    )
                })?
                .base_epoch
                .as_str()
                .to_owned(),
        )
    } else {
        None
    };
    let workspace_dirs = workspace_dirs_map(&sources, &backend);

    // Refuse merge if any source workspace has unresolved rebase conflicts.
    //
    // The two gates (sidecar + HEAD-tree placeholder tripwire) are extracted
    // into `assert_sources_clean_for_merge` so `--check` (bn-qw4i) and the
    // real merge agree on what "ready to merge" means. See that helper's
    // doc comment for the per-gate rationale (bn-m6ad/bn-3pgl/bn-3oau for
    // the sidecar; bn-28d1 for the tripwire).
    assert_sources_clean_for_merge(
        &root,
        &ws_to_merge,
        &workspace_dirs,
        opts.force,
        into_target,
    )?;

    if target_updates_epoch {
        guard_unbound_sources_against_active_change_ancestry(
            &root,
            branch,
            &ws_to_merge,
            &workspace_dirs,
        )?;
    }

    // -----------------------------------------------------------------------
    // Phase 1: PREPARE — freeze inputs
    // -----------------------------------------------------------------------
    textln!("PREPARE: Freezing merge inputs...");
    let frozen = run_prepare_phase(&root, &manifold_dir, &sources, &workspace_dirs)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    textln!("  Epoch: {}", &frozen.epoch.as_str()[..12]);
    if !target_updates_epoch {
        textln!(
            "  Target base ({branch}): {}",
            &branch_before_oid.as_str()[..12]
        );
    }
    for (ws_id, head) in &frozen.heads {
        textln!("  {}: {}", ws_id, &head.as_str()[..12]);
    }

    let merge_base_epoch = if target_updates_epoch {
        frozen.epoch.clone()
    } else {
        EpochId::new(branch_before_oid.as_str()).map_err(|e| {
            anyhow::anyhow!(
                "invalid target branch base OID '{}': {e}",
                branch_before_oid.as_str()
            )
        })?
    };

    if let Err(e) = record_merge_target_context(
        &manifold_dir,
        branch,
        (!target_updates_epoch).then_some(&merge_base_epoch),
        Some(&MergeTargetContext {
            target_workspace: default_ws,
            updates_epoch: target_updates_epoch,
            destroy_after,
        }),
    ) {
        abort_merge(
            &manifold_dir,
            &format!("failed to persist target merge context: {e}"),
        );
        bail!("Merge PREPARE phase failed: could not persist target merge context: {e}");
    }

    // Persist user-provided commit message into merge-state so the BUILD
    // phase can use it for the candidate commit.
    if let Some(msg) = message {
        let state_path = MergeStateFile::default_path(&manifold_dir);
        if let Ok(mut state) = MergeStateFile::read(&state_path) {
            state.commit_message = Some(msg.to_string());
            if let Err(e) = state.write_atomic(&state_path) {
                tracing::warn!("Failed to persist commit message to merge-state: {e}");
            }
        }
    }

    if let Err(e) = record_snapshot_operations(&root, &backend, &sources) {
        abort_merge(&manifold_dir, &format!("snapshot recording failed: {e}"));
        bail!("Merge PREPARE phase failed: could not record snapshot operations: {e}");
    }

    // -----------------------------------------------------------------------
    // Phase 2: BUILD — collect, partition, resolve, build candidate
    // -----------------------------------------------------------------------
    textln!();
    textln!("BUILD: Running merge engine...");
    let mut build_output = match run_build_phase(&root, &manifold_dir, &backend) {
        Ok(output) => output,
        Err(e) => {
            // Abort: clean up merge-state
            abort_merge(&manifold_dir, &format!("BUILD failed: {e}"));
            bail!("Merge BUILD phase failed: {e}");
        }
    };

    textln!(
        "  {} unique path(s), {} shared path(s), {} resolved",
        build_output.unique_count,
        build_output.shared_count,
        build_output.resolved_count
    );
    textln!("  Candidate: {}", &build_output.candidate.as_str()[..12]);

    // bn-1du0: a driver rewrite discards the textually merged content, so it
    // is recorded next to the conflicts. The BUILD phase already printed the
    // matching `NOTE:` lines.
    emit_merge_drivers_applied(
        &manifold_dir,
        &ws_to_merge,
        into_target,
        &build_output.driver_rewrites,
    );

    // Check for empty merge (no changes detected)
    if build_output.unique_count == 0
        && build_output.shared_count == 0
        && build_output.conflicts.is_empty()
    {
        abort_merge(&manifold_dir, "empty merge (no changes)");

        // bn-2rnq: even a no-op merge may have run the FF-absorb reconcile, which
        // is the exact bn-rah2 orphaning surface — audit before returning.
        let mut invariant_subjects: Vec<&str> = ws_to_merge.iter().map(String::as_str).collect();
        invariant_subjects.push(default_ws);
        let invariant_report =
            super::invariant_audit::audit(&root, &invariant_pre, &invariant_subjects, "ws merge");
        if invariant_report.is_violation() {
            invariant_report.emit_violation_block();
            bail!(
                "Prime-Invariant violation: {} sibling workspace(s) would lose committed work (see recovery refs above).",
                invariant_report.orphaned.len()
            );
        }
        invariant_report.emit_proof_line();

        let ws_list = ws_to_merge.join(", ");

        // Destroy workspaces if requested, even though there's nothing to merge (bn-1zdc).
        if destroy_after {
            if format != OutputFormat::Json {
                textln!();
                textln!("No changes to merge. Destroying workspace(s): {ws_list}");
            }
            let destroy_outcome = handle_post_merge_destroy(
                &ws_to_merge,
                default_ws,
                confirm,
                &backend,
                &root,
                text_mode,
                verbose,
            )?;
            if format == OutputFormat::Json {
                let output = serde_json::json!({
                    "status": "empty",
                    "workspaces": ws_to_merge,
                    "destroyed": true,
                    "cwd_destroyed": destroy_outcome.cwd_destroyed_ws.is_some(),
                    "message": format!("No changes detected in workspace(s): {ws_list}. Workspace(s) destroyed."),
                });
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else if let Some(ref ws) = destroy_outcome.cwd_destroyed_ws {
                // bn-20fp (item 4): tail-visible destroy-cwd warning as the
                // final line of the empty-merge-destroy path.
                eprintln!(
                    "note: your current directory was inside workspace '{ws}' which was just \
                     destroyed — cd back to the project root before running more commands."
                );
            }
            return Ok(());
        }

        if format == OutputFormat::Json {
            let output = serde_json::json!({
                "status": "empty",
                "workspaces": ws_to_merge,
                "message": format!("No changes detected in workspace(s): {ws_list}"),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            textln!();
            textln!("No changes detected in workspace(s): {ws_list}");
            textln!("Nothing to merge. Workspaces were not destroyed.");
        }

        bail!("No changes detected in workspace(s): {ws_list}. Nothing to merge.");
    }

    // Check for unresolved conflicts
    if !build_output.conflicts.is_empty() {
        let conflicts_with_ids = assign_conflict_ids(&build_output.conflicts);

        let has_resolutions = !resolve.is_empty() || resolve_all.is_some();
        if has_resolutions {
            // --resolve / --resolve-all mode: apply stateless resolutions
            let mut parsed = match parse_resolutions(resolve) {
                Ok(p) => p,
                Err(e) => {
                    abort_merge(&manifold_dir, &format!("parse resolutions: {e}"));
                    return Err(e);
                }
            };

            // Expand --resolve-all for any conflict not already covered
            if let Some(ws_name) = resolve_all {
                for c in &conflicts_with_ids {
                    parsed
                        .entry(c.id.clone())
                        .or_insert_with(|| Resolution::Workspace(ws_name.clone()));
                }
            }

            let (resolved_contents, remaining) =
                match apply_resolutions(&conflicts_with_ids, &parsed, &workspace_dirs) {
                    Ok(r) => r,
                    Err(e) => {
                        abort_merge(&manifold_dir, &format!("apply resolutions: {e}"));
                        return Err(e);
                    }
                };

            if remaining.is_empty() {
                // All conflicts resolved — patch the candidate tree
                textln!(
                    "  {} conflict(s) resolved via --resolve.",
                    conflicts_with_ids.len()
                );
                let patched = match patch_candidate_tree(
                    &root,
                    &build_output.candidate,
                    &resolved_contents,
                ) {
                    Ok(oid) => oid,
                    Err(e) => {
                        abort_merge(&manifold_dir, &format!("patch tree failed: {e:#}"));
                        bail!("Failed to patch candidate tree with resolutions: {e:#}");
                    }
                };
                textln!("  Patched candidate: {}", &patched.as_str()[..12]);

                // Replace build_output with patched candidate and zero conflicts.
                // Falls through to VALIDATE → COMMIT → CLEANUP below.
                build_output = BuildPhaseOutput {
                    candidate: patched,
                    unique_count: build_output.unique_count,
                    shared_count: build_output.shared_count,
                    resolved_count: build_output.resolved_count + conflicts_with_ids.len(),
                    conflicts: vec![],
                    resolved_paths: build_output.resolved_paths.clone(),
                    driver_rewrites: build_output.driver_rewrites.clone(),
                    rewind_warnings: build_output.rewind_warnings.clone(),
                };
            } else {
                // Some conflicts remain unresolved — report them with IDs
                abort_merge(&manifold_dir, "partially resolved conflicts");

                // bn-yyx: persist the remaining conflict surface so the
                // agent can recall it without re-running `maw ws merge`.
                persist_merge_conflict_surface(
                    &manifold_dir,
                    &ws_to_merge,
                    into_target,
                    &remaining,
                );
                emit_integration_aborted(
                    &manifold_dir,
                    &ws_to_merge,
                    into_target,
                    "partially resolved conflicts",
                );

                let ws_args = ws_to_merge.join(" ");
                let default_ws = ws_to_merge.first().map_or("WORKSPACE", |s| s.as_str());

                // Include already-resolved IDs so agents can copy-paste the full command
                let mut resolve_args: Vec<String> = Vec::new();
                for c in &conflicts_with_ids {
                    if let Some(res) = parsed.get(&c.id) {
                        let val = match res {
                            Resolution::Workspace(name) => name.clone(),
                            Resolution::Content(p) => format!("content:{}", p.display()),
                        };
                        resolve_args.push(format!("--resolve {}={val}", c.id));
                    }
                }
                for c in &remaining {
                    if !parsed.contains_key(&c.id) {
                        resolve_args.push(format!("--resolve {}={default_ws}", c.id));
                    }
                }

                if format == OutputFormat::Json {
                    let conflict_jsons: Vec<ConflictJson> = remaining
                        .iter()
                        .map(|c| {
                            conflict_record_to_json_with_id(&c.record, Some(&c.id), &c.atom_ids)
                        })
                        .collect();
                    let retry_message = conflict_retry_message(into_target);
                    let to_fix = format!(
                        "maw ws merge {ws_args} --into {} {} --message {retry_message}",
                        into_target,
                        resolve_args.join(" ")
                    );
                    let output = MergeConflictOutput {
                        status: "conflict".to_string(),
                        workspaces: ws_to_merge,
                        conflict_count: conflict_jsons.len(),
                        conflicts: conflict_jsons,
                        message: format!(
                            "{} conflict(s) remain after partial resolution. Add more --resolve flags.",
                            remaining.len()
                        ),
                        to_fix: to_fix.clone(),
                        resolve_command: Some(to_fix),
                    };
                    println!("{}", serde_json::to_string_pretty(&output)?);
                } else {
                    textln!(
                        "  {} of {} conflict(s) resolved, {} remaining:",
                        conflicts_with_ids.len() - remaining.len(),
                        conflicts_with_ids.len(),
                        remaining.len()
                    );
                    print_conflict_report_with_resolve(
                        &remaining,
                        &ws_to_merge,
                        into_target,
                        Some(&resolve_args),
                    );
                }

                bail!(
                    "{} conflict(s) remain after partial resolution.",
                    remaining.len()
                );
            }
        } else {
            // No --resolve flags: abort with conflict report including IDs
            abort_merge(&manifold_dir, "unresolved conflicts");

            // bn-yyx: persist the conflict surface + emit ConflictDetected /
            // IntegrationAborted events so the agent can recall the conflict
            // without re-running `maw ws merge`.
            persist_merge_conflict_surface(
                &manifold_dir,
                &ws_to_merge,
                into_target,
                &conflicts_with_ids,
            );
            emit_integration_aborted(
                &manifold_dir,
                &ws_to_merge,
                into_target,
                "unresolved conflicts",
            );

            let ws_args = ws_to_merge.join(" ");
            let default_ws = ws_to_merge.first().map_or("WORKSPACE", |s| s.as_str());
            let resolve_args: Vec<String> = conflicts_with_ids
                .iter()
                .map(|c| format!("--resolve {}={default_ws}", c.id))
                .collect();

            if format == OutputFormat::Json {
                let conflict_jsons: Vec<ConflictJson> = conflicts_with_ids
                    .iter()
                    .map(|c| conflict_record_to_json_with_id(&c.record, Some(&c.id), &c.atom_ids))
                    .collect();
                let retry_message = conflict_retry_message(into_target);
                let to_fix = format!(
                    "maw ws merge {ws_args} --into {} {} --message {retry_message}",
                    into_target,
                    resolve_args.join(" ")
                );
                let output = MergeConflictOutput {
                    status: "conflict".to_string(),
                    workspaces: ws_to_merge,
                    conflict_count: conflict_jsons.len(),
                    conflicts: conflict_jsons,
                    message: format!(
                        "Merge has {} unresolved conflict(s). Resolve them and retry.",
                        build_output.conflicts.len()
                    ),
                    to_fix: to_fix.clone(),
                    resolve_command: Some(to_fix),
                };
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                textln!("  {} unresolved conflict(s)", build_output.conflicts.len());
                print_conflict_report(&conflicts_with_ids, &ws_to_merge, into_target);

                if destroy_after {
                    textln!();
                    textln!("NOT destroying workspaces due to conflicts.");
                }
            }

            bail!(
                "Merge has {} unresolved conflict(s). Resolve them and retry.",
                build_output.conflicts.len()
            );
        }
    }

    // -----------------------------------------------------------------------
    // Phase 3: VALIDATE — run post-merge validation commands
    // -----------------------------------------------------------------------
    // bn-ila3: `[merge.validation]` may also come from `.maw.toml`.
    let manifold_config = super::load_manifold_config_layered(&root, &manifold_dir)?;
    let validation_config = &manifold_config.merge.validation;

    // bn-39zu: refuse (or, with --force, warn and bypass) a merge that would
    // violate a configured `[merge] append_only` glob. Runs against the
    // final candidate (post any --resolve conflict patching above), before
    // VALIDATE/COMMIT actually land it.
    let append_only_bypass_warnings = match assert_append_only_preserved(
        &root,
        &manifold_config.merge.append_only,
        &merge_base_epoch,
        &build_output,
        opts.force,
    ) {
        Ok(warnings) => warnings,
        Err(e) => {
            abort_merge(&manifold_dir, &format!("append-only check failed: {e}"));
            return Err(e);
        }
    };
    for warning in &append_only_bypass_warnings {
        eprintln!("WARNING: {warning}");
    }

    textln!();
    if validation_config.has_commands() {
        textln!("VALIDATE: Running post-merge validation...");

        // Advance merge-state to Validate phase
        advance_merge_state(&manifold_dir, MergePhase::Validate)?;

        let validate_outcome =
            match run_validate_phase(&root, &build_output.candidate, validation_config) {
                Ok(outcome) => outcome,
                Err(e) => {
                    abort_merge(&manifold_dir, &format!("VALIDATE error: {e}"));
                    bail!("Merge VALIDATE phase failed: {e}");
                }
            };

        // Write validation artifact for diagnostics
        if let Some(result) = validate_outcome.result() {
            let merge_id = &build_output.candidate.as_str()[..12];
            let _ = write_validation_artifact(&manifold_dir, merge_id, result);
        }

        // Record validation result in merge-state
        if let Some(result) = validate_outcome.result() {
            record_validation_result(&manifold_dir, result)?;
        }

        match &validate_outcome {
            ValidateOutcome::Skipped => {
                textln!("  Validation skipped (no commands configured).");
            }
            ValidateOutcome::Passed(r) => {
                textln!("  Validation passed ({}ms).", r.duration_ms);
            }
            ValidateOutcome::PassedWithWarnings(r) => {
                textln!(
                    "  WARNING: Validation failed ({}ms) but policy is 'warn' — proceeding.",
                    r.duration_ms
                );
                if !r.stderr.is_empty() {
                    for line in r.stderr.lines().take(5) {
                        eprintln!("    {line}");
                    }
                }
            }
            ValidateOutcome::Blocked(r) => {
                textln!(
                    "  Validation FAILED ({}ms) — merge blocked by policy.",
                    r.duration_ms
                );
                if !r.stderr.is_empty() {
                    for line in r.stderr.lines().take(10) {
                        eprintln!("    {line}");
                    }
                }
                abort_merge(&manifold_dir, "validation failed (policy: block)");
                let merge_id = &build_output.candidate.as_str()[..12];
                bail!(
                    "Merge validation failed. Fix issues and retry.\n  \
                     Diagnostics: {}",
                    manifold_dir
                        .join("artifacts")
                        .join("merge")
                        .join(merge_id)
                        .join("validation.json")
                        .display()
                );
            }
            ValidateOutcome::Quarantine(r) | ValidateOutcome::BlockedAndQuarantine(r) => {
                // Validation failed with quarantine policy — materialize the candidate
                // merge tree into a quarantine workspace so the agent can fix forward.
                let merge_id = &build_output.candidate.as_str()[..12];
                let is_blocked = !validate_outcome.may_proceed();
                let policy_name = if is_blocked {
                    "block+quarantine"
                } else {
                    "quarantine"
                };

                textln!(
                    "  Validation FAILED ({}ms) — policy '{policy_name}', creating quarantine workspace...",
                    r.duration_ms
                );

                // Abort merge-state (quarantine is the fix-forward path, not epoch advance)
                abort_merge(
                    &manifold_dir,
                    &format!("validation failed (policy: {policy_name})"),
                );

                match create_quarantine_workspace(
                    &root,
                    &manifold_dir,
                    merge_id,
                    sources,
                    &merge_base_epoch,
                    build_output.candidate.clone(),
                    branch,
                    r.clone(),
                ) {
                    Ok(qws_path) => {
                        textln!("  Quarantine workspace created: {}", qws_path.display());
                        textln!();
                        if !r.stderr.is_empty() {
                            textln!("  Validation output:");
                            for line in r.stderr.lines().take(10) {
                                eprintln!("    {line}");
                            }
                        }
                        textln!();
                        textln!("Fix the issues in the quarantine workspace:");
                        textln!("  Edit files: {}/", qws_path.display());
                        textln!("  Re-validate and commit: maw merge promote {merge_id}");
                        textln!("  Discard quarantine:     maw merge abandon {merge_id}");
                        textln!();
                        textln!("Source workspaces are preserved (not destroyed).");
                        bail!(
                            "Merge validation failed (policy: {policy_name}).\n  \
                             Quarantine workspace: {}\n  \
                             Diagnostics: {}\n  \
                             To promote: maw merge promote {merge_id}\n  \
                             To abandon: maw merge abandon {merge_id}",
                            qws_path.display(),
                            manifold_dir
                                .join("quarantine")
                                .join(merge_id)
                                .join("validation.json")
                                .display()
                        );
                    }
                    Err(e) => {
                        eprintln!("  WARNING: Failed to create quarantine workspace: {e}");
                        bail!(
                            "Merge validation failed (policy: {policy_name}) and quarantine creation failed: {e}\n  \
                             Diagnostics: {}",
                            manifold_dir
                                .join("artifacts")
                                .join("merge")
                                .join(merge_id)
                                .join("validation.json")
                                .display()
                        );
                    }
                }
            }
        }

        if !validate_outcome.may_proceed() {
            // Already bailed above for Blocked/BlockedAndQuarantine/Quarantine,
            // but kept as a safety net.
            bail!("Merge validation blocked the merge.");
        }
    } else {
        textln!();
        textln!("VALIDATE: No validation commands configured — skipping.");
        advance_merge_state(&manifold_dir, MergePhase::Validate)?;
    }

    // -----------------------------------------------------------------------
    // Phase 4: COMMIT — atomically update refs (point of no return)
    // -----------------------------------------------------------------------
    textln!();
    if target_updates_epoch {
        textln!("COMMIT: Advancing epoch...");
    } else {
        textln!("COMMIT: Updating target branch...");
    }

    // Advance merge-state to the Commit phase AND record `epoch_after` in ONE
    // atomic journal write (bn-3w2b).
    //
    // bn-38vw moved the `epoch_after` record BEFORE the ref-advancing CAS: it
    // used to be written only AFTER the CAS, so a crash between the CAS
    // (refs advanced — the point of no return) and the journal write left
    // merge-state in `phase=commit` with `epoch_after=None`, the incoherent
    // shape Oracle B flags. bn-38vw still did it as a SECOND write after
    // `advance_merge_state(Commit)`, so a crash between the two writes left
    // the same shape (refs not yet moved; data-safe but flagged). The
    // bn-3ppf Stateright audit pinned that window
    // (`mutation_split_commit_journal_breaks_oracle_b`); writing both fields
    // together closes it: no persisted journal is ever in `Commit` without
    // `epoch_after`.
    //
    // The candidate (= the new epoch commit OID) was already built in BUILD
    // and validated in VALIDATE, so it is a durable commit object regardless
    // of where the refs currently point. Crash points:
    //   * crash BEFORE this write → phase=validate; recovery treats it as a
    //     pre-commit orphan (no ref moved).
    //   * crash AFTER this write, BEFORE the CAS → phase=commit, refs at old
    //     epoch, epoch_after=candidate. Oracle B only checks epoch_after
    //     resolves to a commit (it does). Recovery (`CheckCommit` →
    //     `recover_partial_commit_with_branch_base`) reads the LIVE refs, sees
    //     NotCommitted, and the caller aborts — nothing to orphan.
    //   * crash AFTER the CAS → refs advanced + epoch_after=candidate.
    //     Recovery converges forward idempotently to AlreadyCommitted /
    //     FinalizedMainRef.
    enter_commit_phase(&manifold_dir, &build_output.candidate)?;

    let epoch_before_oid = merge_base_epoch.oid().clone();
    // Pre-flight: verify the branch hasn't diverged from the target head
    // captured before PREPARE. If direct commits were made to the branch
    // outside of maw between PREPARE and COMMIT, the branch CAS will fail
    // after the epoch ref has already moved, leaving refs diverged.
    // Detect and abort cleanly before touching any refs.
    if let Ok(Some(current_branch)) = maw_core::refs::read_ref(&root, &branch_ref)
        && current_branch != branch_before_oid
    {
        // Re-evaluate the FF safety predicate purely as a diagnostic: even
        // when the new advance is a strict FF, the merge candidate's parent
        // is already pinned to the pre-PREPARE epoch, so we can't absorb
        // mid-flight. Surface the affected workspaces (if any) so the user
        // understands what a retry would have to drain.
        let ff_diagnostic = classify_post_prepare_divergence(
            &root,
            default_ws,
            &branch_before_oid,
            &current_branch,
        )
        .unwrap_or_default();
        abort_merge(
            &manifold_dir,
            "branch diverged from target head since PREPARE (direct commits detected)",
        );
        bail!(
            "Merge COMMIT aborted: branch '{branch}' has diverged from its pre-merge head since PREPARE.\n  \
                 Expected: {}\n  \
                 Actual:   {}\n  \
                 Cause: commits were made directly to '{branch}' outside of maw.\n  \
                 Fix: retry after synchronizing target branch state, then rerun maw ws merge.\n  \
                 For change branches, `maw changes sync <change-id>` can help before retry.{}",
            &branch_before_oid.as_str()[..12],
            &current_branch.as_str()[..12],
            ff_diagnostic,
        );
    }

    #[allow(clippy::if_not_else, reason = "branch-only path is the simpler arm")]
    if !target_updates_epoch {
        match maw_core::refs::write_ref_cas(
            &root,
            &branch_ref,
            &branch_before_oid,
            &build_output.candidate,
        ) {
            Ok(()) => {
                textln!(
                    "  Branch '{branch}' advanced: {} → {}",
                    &branch_before_oid.as_str()[..12],
                    &build_output.candidate.as_str()[..12]
                );
                textln!("  Epoch unchanged: {}", &frozen.epoch.as_str()[..12]);
            }
            Err(e) => {
                abort_merge(
                    &manifold_dir,
                    &format!("COMMIT failed (branch-only CAS): {e}"),
                );
                bail!("Merge COMMIT phase failed: could not update branch '{branch}': {e}");
            }
        }
    } else {
        match run_commit_phase_with_branch_base(
            &root,
            branch,
            &epoch_before_oid,
            &branch_before_oid,
            &build_output.candidate,
        ) {
            Ok(CommitResult::Committed) => {
                textln!(
                    "  Epoch advanced: {} → {}",
                    &epoch_before_oid.as_str()[..12],
                    &build_output.candidate.as_str()[..12]
                );
                textln!("  Branch '{branch}' updated.");
            }
            Err(maw::merge::commit::CommitError::PartialCommit) => {
                // Epoch ref moved but branch ref didn't — attempt recovery
                textln!("  WARNING: Partial commit — attempting recovery...");
                match recover_partial_commit_with_branch_base(
                    &root,
                    branch,
                    &epoch_before_oid,
                    &branch_before_oid,
                    &build_output.candidate,
                ) {
                    Ok(CommitRecovery::FinalizedMainRef) => {
                        textln!("  Recovery succeeded: branch ref finalized.");
                    }
                    Ok(CommitRecovery::AlreadyCommitted) => {
                        textln!("  Recovery: both refs already updated.");
                    }
                    Ok(CommitRecovery::NotCommitted) => {
                        abort_merge(&manifold_dir, "commit phase failed: neither ref updated");
                        bail!("Merge COMMIT phase failed: could not update refs.");
                    }
                    Err(e) => {
                        // Epoch moved but branch is at an unexpected value.
                        // bn-1fcox: do NOT abort — the epoch may already carry
                        // the merged commit, and labelling that `aborted`
                        // (then deleting the journal) would hide committed
                        // work. Keep the journal; `--recover` re-reads the
                        // refs and refuses unless it can prove the outcome.
                        bail!(
                            "Merge COMMIT phase partially applied and recovery failed: {e}\n  \
                             The merge journal was kept. Check refs/manifold/epoch/current and \
                             refs/heads/{branch}, then run: {}",
                            maw::merge::prepare::MERGE_RECOVER_CMD
                        );
                    }
                }
            }
            Err(e) => {
                abort_merge(&manifold_dir, &format!("COMMIT failed: {e}"));
                bail!("Merge COMMIT phase failed: {e}");
            }
        }
    }

    // bn-38vw: `epoch_after` is now journaled BEFORE the CAS above (see the
    // comment at the start of Phase 4), so the merge-state is coherent at
    // every post-build crash point. No post-CAS write is needed here — the
    // refs and the journal already agree once the CAS has committed.

    // Record merge operations in source workspace histories.
    //
    // bn-117s: the merge op is also recorded on the TARGET (default) workspace
    // (passed separately so it does NOT appear in the Merge payload's `sources`
    // list). The default workspace's oplog head ref is never deleted by
    // `--destroy` (only source workspaces are destroyed), so the default oplog
    // is the durable spine of repo-level epoch history that `maw ops log` /
    // `maw undo` read: after `maw ws merge X --destroy` deletes
    // `refs/manifold/head/X`, the merge would otherwise be discoverable only
    // through X's now-dangling head ref.
    let merge_target_id = WorkspaceId::new(default_ws).ok();
    for warning in record_merge_operations(
        &root,
        &sources,
        merge_target_id.as_ref(),
        &merge_base_epoch,
        &build_output.candidate,
    ) {
        tracing::warn!("{warning}");
    }

    // -----------------------------------------------------------------------
    // bn-3vf5: auto-rebase sibling workspaces onto the new epoch.
    //
    // Default-on; opt-out via config (`merge.auto_rebase_siblings = false`)
    // or per-invocation via `--no-auto-rebase`. Each sibling: try-lock →
    // skip-rules → call the rebase core (no worktree mutation) → record a
    // result line.
    // -----------------------------------------------------------------------
    // bn-mq6j: names of siblings that ended this auto-rebase pass in a
    // conflicted state, surfaced again in the merge's own final summary
    // (text NOTE line + JSON `sibling_conflicts`) so it isn't buried in the
    // middle of the merge output.
    let mut sibling_conflict_names: Vec<String> = Vec::new();
    // bn-1lhb: per-sibling post-sync hook outcomes from this auto-rebase pass,
    // surfaced in the final merge summary (text NOTE lines + JSON
    // `post_sync_hooks`) so a compile break at rebase time is flagged here, not
    // minutes later at pre-merge test time.
    let mut sibling_hook_results: Vec<SiblingPostSyncHook> = Vec::new();
    // bn-20fp: rich per-sibling rows for the merge JSON's `siblings[]`.
    let mut sibling_json: Vec<SiblingMergeJson> = Vec::new();
    if target_updates_epoch {
        let auto_rebase_enabled =
            auto_rebase_override.unwrap_or(manifold_config_preflight.merge.auto_rebase_siblings);
        if auto_rebase_enabled {
            let reports = super::sync::auto_rebase::auto_rebase_siblings(
                &root,
                &backend,
                target_workspace,
                &ws_to_merge,
                build_output.candidate.as_str(),
            );
            if !reports.is_empty() && text_mode {
                textln!();
                textln!("AUTO-REBASE: replaying sibling workspaces onto new epoch...");
                for report in &reports {
                    textln!(
                        "  {} — {}",
                        report.name,
                        report.result.describe(&report.name)
                    );
                }
            }
            for report in &reports {
                sibling_json.push(sibling_report_to_json(&root, report));
                match &report.result {
                    super::sync::auto_rebase::SiblingResult::Failed { reason } => {
                        tracing::warn!(workspace = %report.name, error = %reason, "sibling auto-rebase failed");
                    }
                    super::sync::auto_rebase::SiblingResult::RebasedWithConflicts { .. }
                    | super::sync::auto_rebase::SiblingResult::RebasedWithConflictsRefsOnly {
                        ..
                    } => {
                        sibling_conflict_names.push(report.name.clone());
                    }
                    _ => {}
                }
                if let Some(hook) = &report.post_sync_hook {
                    sibling_hook_results.push(SiblingPostSyncHook {
                        workspace: report.name.clone(),
                        ran: hook.ran,
                        exit_code: hook.exit_code,
                        timed_out: hook.timed_out,
                    });
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Phase 5: CLEANUP — destroy workspaces (if requested), remove merge-state
    // -----------------------------------------------------------------------
    textln!();
    textln!("CLEANUP...");

    // Advance merge-state to Cleanup phase
    advance_merge_state(&manifold_dir, MergePhase::Cleanup)?;

    // Update the default workspace to point to the new epoch.
    // If the default workspace has dirty state, snapshot it before checkout
    // and record a Snapshot op in the default workspace's oplog (§6.1 Step 1).
    if default_ws_path.exists() {
        // Compute patchset BEFORE the checkout so we capture pre-rewrite state.
        let pre_checkout_patchset =
            maw_core::model::diff::compute_patchset(&default_ws_path, &merge_base_epoch).ok();

        // FP: crash before updating the default workspace to the new epoch.
        // A crash here means COMMIT succeeded but the default workspace
        // still points at the old epoch.
        maw::fp!("FP_CLEANUP_BEFORE_DEFAULT_CHECKOUT")?;

        // Record a Snapshot op if the default workspace had dirty files.
        // Recorded BEFORE the checkout (as crash recovery does) so a crash
        // inside it leaves the op trail complete (bn-15fzo): recovery can no
        // longer take the patch set, since the tree is no longer pre-merge.
        if let Some(ref patch_set) = pre_checkout_patchset
            && !patch_set.is_empty()
        {
            let default_ws_id = WorkspaceId::new(default_ws)
                .map_err(|e| anyhow::anyhow!("invalid target workspace '{default_ws}': {e}"))?;
            record_target_snapshot_op(&root, &default_ws_id, &merge_base_epoch, patch_set);
        }

        update_default_workspace(
            &default_ws_path,
            default_ws,
            branch,
            epoch_before_oid.as_str(),
            build_output.candidate.as_str(),
            target_base_epoch_before.as_deref(),
            &root,
            target_updates_epoch,
            text_mode,
            &ws_to_merge,
        )?;
    }

    // Destroy source workspaces if requested. bn-20fp: the outcome carries
    // `destroyed[]`, `cwd_destroyed`, and pinned recovery refs for the JSON,
    // and defers the destroy-cwd warning so it can be the tail-visible final
    // line printed after the sentinel.
    let destroy_outcome = if destroy_after {
        handle_post_merge_destroy(
            &ws_to_merge,
            default_ws,
            confirm,
            &backend,
            &root,
            text_mode,
            verbose,
        )?
    } else {
        PostMergeDestroyOutcome::default()
    };

    // Remove the merge journal and its COMMIT-phase sidecars (the same
    // implementation crash recovery finishes with — bn-28s78).
    maw_core::merge_state::clear_merge_journal(&manifold_dir)
        .map_err(|e| anyhow::anyhow!("cleanup failed: {e}"))?;

    run_hooks(&maw_config.hooks.post_merge, "post-merge", &root, false)?;

    // Message is always provided by the caller (enforced in mod.rs dispatch).
    let msg = message.expect("merge message must be provided by caller");
    let next_command = target_change_id.map_or_else(
        || {
            if target_updates_epoch {
                "maw push".to_string()
            } else {
                format!("git push origin {branch}")
            }
        },
        |change_id| format!("maw changes pr {change_id} --draft"),
    );

    // bn-yyx: emit IntegrationCompleted + clear last-conflict so a future
    // `maw merge last-conflict` doesn't return a stale snapshot.
    emit_integration_completed(
        &manifold_dir,
        &ws_to_merge,
        into_target,
        build_output.candidate.as_str(),
    );

    // bn-2rnq: Prime-Invariant post-mutation audit. The merge target and its
    // sources are the operation's direct operands (their HEADs move by design;
    // destroyed sources are pinned by destroy records) — every OTHER workspace
    // is a sibling whose committed work must have survived. On a violation, pin
    // recovery refs, print the block, and exit nonzero WITHOUT the success line.
    let mut invariant_subjects: Vec<&str> = ws_to_merge.iter().map(String::as_str).collect();
    invariant_subjects.push(default_ws);
    let invariant_report =
        super::invariant_audit::audit(&root, &invariant_pre, &invariant_subjects, "ws merge");
    if invariant_report.is_violation() {
        invariant_report.emit_violation_block();
        bail!(
            "Prime-Invariant violation: {} sibling workspace(s) would lose committed work (see recovery refs above).",
            invariant_report.orphaned.len()
        );
    }

    // bn-20fp: assemble the machine-readable `warnings[]` — the same NOTE/
    // WARNING signals the text path prints, so an orchestrator that reads the
    // JSON never loses them by grepping for `[OK]`.
    let mut warnings: Vec<String> = Vec::new();
    if !dirty_trunk_preserved.is_empty() {
        warnings.push(format!(
            "{} uncommitted tracked trunk file(s) preserved and replayed across the merge (recovery snapshot pinned): {}",
            dirty_trunk_preserved.len(),
            dirty_trunk_preserved.join(", ")
        ));
    }
    if !sibling_conflict_names.is_empty() {
        warnings.push(format!(
            "{} sibling workspace(s) now have conflicts: {}",
            sibling_conflict_names.len(),
            sibling_conflict_names.join(", ")
        ));
    }
    for hook in &sibling_hook_results {
        if hook.timed_out || hook.exit_code.is_some_and(|c| c != 0) {
            let detail = if hook.timed_out {
                "timed out".to_string()
            } else {
                format!("exit {}", hook.exit_code.unwrap_or(-1))
            };
            warnings.push(format!(
                "{}: post-sync hook failed ({detail}) — see maw ws status {}",
                hook.workspace, hook.workspace
            ));
        }
    }

    // bn-39zu: pure-rewind detections — a source's "new" content for a path
    // is byte-identical to an already-superseded older blob. These get the
    // louder `WARNING:` prefix in text mode (not folded into the generic
    // NOTE loop below) but still land in `warnings[]` for JSON so an
    // orchestrator scraping either mode sees them.
    let rewind_warning_lines: Vec<String> = build_output
        .rewind_warnings
        .iter()
        .map(RewindWarning::message)
        .collect();

    if format == OutputFormat::Json {
        let mut json_warnings = warnings.clone();
        json_warnings.extend(rewind_warning_lines.iter().cloned());
        json_warnings.extend(append_only_bypass_warnings.iter().cloned());
        let candidate = build_output.candidate.as_str().to_string();
        let success = MergeSuccessOutput {
            status: "success".to_string(),
            workspaces: ws_to_merge.clone(),
            branch: branch.to_string(),
            epoch: candidate.clone(),
            unique_count: build_output.unique_count,
            shared_count: build_output.shared_count,
            resolved_count: build_output.resolved_count,
            conflict_count: 0,
            conflicts: vec![],
            message: format!("Merged to {branch}: {msg} from {}", ws_to_merge.join(", ")),
            next: next_command,
            advice: vec![],
            sibling_conflicts: sibling_conflict_names.clone(),
            invariant: invariant_report
                .is_enabled()
                .then(|| invariant_report.clone()),
            post_sync_hooks: sibling_hook_results.clone(),
            merged_sha: candidate.clone(),
            epoch_before: epoch_before_oid.as_str().to_string(),
            epoch_after: candidate,
            sources: ws_to_merge.clone(),
            destroyed: destroy_outcome.destroyed.clone(),
            siblings: sibling_json,
            warnings: json_warnings,
            cwd_destroyed: destroy_outcome.cwd_destroyed_ws.is_some(),
            recovery: MergeRecoveryJson {
                pinned_refs: destroy_outcome.pinned_refs.clone(),
            },
            driver_rewrites: build_output
                .driver_rewrites
                .iter()
                .map(DriverRewriteJson::from)
                .collect(),
        };
        println!("{}", serde_json::to_string_pretty(&success)?);
    } else {
        textln!();
        textln!("Merged to {branch}: {msg} from {}", ws_to_merge.join(", "));
        // bn-20fp: surface the machine-parseable warnings as NOTE lines so text
        // and JSON stay in lockstep (dirty-trunk preservation, sibling
        // conflicts, failed post-sync hooks).
        for warning in &warnings {
            textln!("NOTE: {warning}");
        }
        // bn-39zu: pure-rewind detections get the loud WARNING prefix — this
        // class of merge outcome (a path silently reverted to older,
        // already-superseded content) deserves more visibility than a NOTE.
        for warning in &rewind_warning_lines {
            textln!("  WARNING: {warning}");
        }
        textln!();
        if let Some(change_id) = target_change_id {
            textln!("Next: open or update PR for this change:");
            textln!("  maw changes pr {change_id} --draft");
        } else if target_updates_epoch {
            textln!("Next: push to remote:");
            textln!("  maw push");
        } else {
            textln!("Next: push branch to remote:");
            textln!("  git push origin {branch}");
        }
        // bn-1kop: stable, grep-friendly sentinel line. Everything above is
        // free text (the commit message is user-supplied); this final line
        // is a fixed format an agent or script can match on without parsing
        // prose. JSON output already has an unambiguous `status: "success"`
        // field (MergeSuccessOutput) — this is the text-mode equivalent.
        // bn-20fp: the sentinel's bytes are a STABLE CONTRACT — do not change.
        textln!(
            "[OK] merged {} into {branch} @ {}",
            ws_to_merge.join(", "),
            &build_output.candidate.as_str()[..12]
        );
        // bn-20fp (item 3): discoverability hint — one unobtrusive trailing
        // line, AFTER the sentinel, telling a text-scraping agent how to get
        // the fully-structured object at the exact moment it's scraping.
        textln!("  (machine-readable: maw ws merge --format json)");
    }

    // bn-2rnq: one-line proof to stderr (both text and JSON modes). No-op when
    // the audit is disabled; when enabled, the JSON body also carries the
    // structured field.
    invariant_report.emit_proof_line();

    // bn-20fp (item 4): the destroy-cwd warning is the highest-stakes signal
    // and the report asked for it to survive tail/grep scraping, so it is the
    // TRUE final line of output — printed after the sentinel, the json-hint
    // line, and the invariant proof line. JSON mode carries it as
    // `cwd_destroyed` instead.
    if text_mode && let Some(ref ws) = destroy_outcome.cwd_destroyed_ws {
        eprintln!(
            "note: your current directory was inside workspace '{ws}' which was just destroyed \
             — cd back to the project root before running more commands."
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers: operation-log recording
// ---------------------------------------------------------------------------

/// Record a Snapshot operation for every source workspace.
fn record_snapshot_operations<B: WorkspaceBackend>(
    root: &Path,
    backend: &B,
    sources: &[WorkspaceId],
) -> Result<()> {
    let patch_sets = collect_snapshots(root, backend, sources)
        .map_err(|e| anyhow::anyhow!("collect snapshots: {e}"))?;

    for patch_set in &patch_sets {
        let ws_id = &patch_set.workspace_id;
        let head = ensure_workspace_oplog_head(root, ws_id, &patch_set.epoch)
            .map_err(|e| anyhow::anyhow!("bootstrap workspace '{ws_id}' op log: {e}"))?;

        let model_patch_set = to_model_patch_set(root, patch_set)
            .map_err(|e| anyhow::anyhow!("build patch-set for workspace '{ws_id}': {e}"))?;
        let patch_set_oid = write_patch_set_blob(root, &model_patch_set)
            .map_err(|e| anyhow::anyhow!("write patch-set blob for workspace '{ws_id}': {e}"))?;

        let snapshot_op = Operation {
            parent_ids: vec![head.clone()],
            workspace_id: ws_id.clone(),
            timestamp: super::now_timestamp_iso8601(),
            payload: OpPayload::Snapshot { patch_set_oid },
        };

        append_operation_with_runtime_checkpoint(root, ws_id, &snapshot_op, Some(&head))
            .map_err(|e| anyhow::anyhow!("append snapshot op for workspace '{ws_id}': {e}"))?;
    }

    Ok(())
}

/// Record the merge TARGET's pre-checkout dirty state as a Snapshot op
/// (appended after the target's Merge op). Best-effort: the merge has already
/// committed, so failures only warn. Shared by the live merge and crash
/// recovery (bn-1losw) so both leave the same op trail.
pub(super) fn record_target_snapshot_op(
    root: &Path,
    target_id: &WorkspaceId,
    merge_base_epoch: &EpochId,
    patch_set: &ModelPatchSet,
) {
    let patch_set_oid = match write_patch_set_blob(root, patch_set) {
        Ok(oid) => oid,
        Err(e) => {
            tracing::warn!("Could not write default workspace patch-set blob: {e}");
            return;
        }
    };
    let head = match ensure_workspace_oplog_head(root, target_id, merge_base_epoch) {
        Ok(head) => head,
        Err(e) => {
            tracing::warn!("Could not bootstrap default workspace oplog: {e}");
            return;
        }
    };
    let snapshot_op = Operation {
        parent_ids: vec![head.clone()],
        workspace_id: target_id.clone(),
        timestamp: super::now_timestamp_iso8601(),
        payload: OpPayload::Snapshot { patch_set_oid },
    };
    if let Err(e) =
        append_operation_with_runtime_checkpoint(root, target_id, &snapshot_op, Some(&head))
    {
        tracing::warn!("Could not record default workspace snapshot op: {e}");
    }
}

/// Record Merge operations in source workspace histories after a successful COMMIT.
///
/// Returns warning messages instead of failing the already-committed merge.
fn record_merge_operations(
    root: &Path,
    sources: &[WorkspaceId],
    target: Option<&WorkspaceId>,
    epoch_before: &EpochId,
    epoch_after: &GitOid,
) -> Vec<String> {
    let mut warnings = Vec::new();

    let epoch_after_id = match EpochId::new(epoch_after.as_str()) {
        Ok(epoch) => epoch,
        Err(e) => {
            warnings.push(format!(
                "Failed to record merge operations: invalid epoch_after '{}': {e}",
                epoch_after.as_str()
            ));
            return warnings;
        }
    };

    // Record on every source workspace plus the (non-source) target workspace,
    // but the Merge payload's `sources` field always lists only the true
    // sources (bn-117s).
    let mut recorded: Vec<WorkspaceId> = sources.to_vec();
    if let Some(target_id) = target
        && !recorded.contains(target_id)
    {
        recorded.push(target_id.clone());
    }

    for ws_id in &recorded {
        let head = match ensure_workspace_oplog_head(root, ws_id, epoch_before) {
            Ok(head) => head,
            Err(e) => {
                warnings.push(format!(
                    "Could not ensure op-log head for workspace '{ws_id}': {e}"
                ));
                continue;
            }
        };

        let op = Operation {
            parent_ids: vec![head.clone()],
            workspace_id: ws_id.clone(),
            timestamp: super::now_timestamp_iso8601(),
            payload: OpPayload::Merge {
                sources: sources.to_vec(),
                epoch_before: epoch_before.clone(),
                epoch_after: epoch_after_id.clone(),
            },
        };

        if let Err(e) = append_operation_with_runtime_checkpoint(root, ws_id, &op, Some(&head)) {
            warnings.push(format!(
                "Could not append merge op for workspace '{ws_id}': {e}"
            ));
        }
    }

    warnings
}

fn ensure_workspace_oplog_head(
    root: &Path,
    ws_id: &WorkspaceId,
    epoch: &EpochId,
) -> Result<GitOid> {
    if let Some(head) = read_head(root, ws_id).map_err(|e| anyhow::anyhow!("read head: {e}"))? {
        return Ok(head);
    }

    let create_op = Operation {
        parent_ids: vec![],
        workspace_id: ws_id.clone(),
        timestamp: super::now_timestamp_iso8601(),
        payload: OpPayload::Create {
            epoch: epoch.clone(),
        },
    };

    append_operation_with_runtime_checkpoint(root, ws_id, &create_op, None)
        .map_err(|e| anyhow::anyhow!("append create op: {e}"))
}

fn to_model_patch_set(root: &Path, patch_set: &CollectedPatchSet) -> Result<ModelPatchSet> {
    let mut patches = BTreeMap::new();

    for change in &patch_set.changes {
        match change.kind {
            ChangeKind::Added => {
                let blob = change
                    .blob
                    .clone()
                    .or_else(|| {
                        change
                            .content
                            .as_deref()
                            .and_then(|bytes| git_hash_object(root, bytes))
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "could not compute blob for added path '{}'",
                            change.path.display()
                        )
                    })?;
                let file_id = change
                    .file_id
                    .unwrap_or_else(|| file_id_from_path(&change.path));
                patches.insert(change.path.clone(), PatchValue::Add { blob, file_id });
            }
            ChangeKind::Modified => {
                let base_blob = epoch_blob_oid(root, &patch_set.epoch, &change.path)?;
                let new_blob = change
                    .blob
                    .clone()
                    .or_else(|| {
                        change
                            .content
                            .as_deref()
                            .and_then(|bytes| git_hash_object(root, bytes))
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "could not compute blob for modified path '{}'",
                            change.path.display()
                        )
                    })?;
                let file_id = change
                    .file_id
                    .unwrap_or_else(|| file_id_from_blob(&base_blob));
                patches.insert(
                    change.path.clone(),
                    PatchValue::Modify {
                        base_blob,
                        new_blob,
                        file_id,
                    },
                );
            }
            ChangeKind::Deleted => {
                // If the file doesn't exist at the epoch commit, it was added
                // then deleted in the workspace (net no-op). Skip it rather
                // than propagating the error from `git rev-parse`.
                let Ok(previous_blob) = epoch_blob_oid(root, &patch_set.epoch, &change.path) else {
                    continue;
                };
                let file_id = change
                    .file_id
                    .unwrap_or_else(|| file_id_from_blob(&previous_blob));
                patches.insert(
                    change.path.clone(),
                    PatchValue::Delete {
                        previous_blob,
                        file_id,
                    },
                );
            }
        }
    }

    Ok(ModelPatchSet {
        base_epoch: patch_set.epoch.clone(),
        patches,
    })
}

fn write_patch_set_blob(root: &Path, patch_set: &ModelPatchSet) -> Result<GitOid> {
    let payload = serde_json::to_vec(patch_set)
        .map_err(|e| anyhow::anyhow!("serialize patch-set JSON: {e}"))?;

    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let git_oid = maw_git::GitRepo::write_blob(&repo, &payload)
        .map_err(|e| anyhow::anyhow!("write_blob for patch-set failed: {e}"))?;

    GitOid::new(&git_oid.to_string())
        .map_err(|e| anyhow::anyhow!("invalid patch-set blob OID: {e}"))
}

fn git_hash_object(root: &Path, content: &[u8]) -> Option<GitOid> {
    let repo = maw_git::GixRepo::open(root).ok()?;
    let git_oid = maw_git::GitRepo::write_blob(&repo, content).ok()?;
    GitOid::new(&git_oid.to_string()).ok()
}

fn epoch_blob_oid(root: &Path, epoch: &EpochId, path: &Path) -> Result<GitOid> {
    let rev = format!("{}:{}", epoch.as_str(), path.to_string_lossy());
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let git_oid = repo
        .rev_parse(&rev)
        .map_err(|e| anyhow::anyhow!("rev-parse '{rev}' failed: {e}"))?;

    GitOid::new(&git_oid.to_string())
        .map_err(|e| anyhow::anyhow!("invalid blob OID for '{}': {e}", path.display()))
}

fn file_id_from_path(path: &Path) -> FileId {
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    FileId::new(u128::from_be_bytes(bytes))
}

fn file_id_from_blob(blob: &GitOid) -> FileId {
    let n = u128::from_str_radix(&blob.as_str()[..32], 16).unwrap_or(0);
    FileId::new(n)
}

// ---------------------------------------------------------------------------
// Helpers: merge-state management
// ---------------------------------------------------------------------------

/// Advance the merge-state file to the next phase.
fn advance_merge_state(manifold_dir: &Path, next_phase: MergePhase) -> Result<()> {
    let state_path = MergeStateFile::default_path(manifold_dir);
    let mut state =
        MergeStateFile::read(&state_path).map_err(|e| anyhow::anyhow!("read merge-state: {e}"))?;
    state
        .advance(next_phase, now_secs())
        .map_err(|e| anyhow::anyhow!("advance merge-state: {e}"))?;
    state
        .write_atomic(&state_path)
        .map_err(|e| anyhow::anyhow!("write merge-state: {e}"))?;
    Ok(())
}

/// Record the validation result in the merge-state file.
fn record_validation_result(
    manifold_dir: &Path,
    result: &maw_core::merge_state::ValidationResult,
) -> Result<()> {
    let state_path = MergeStateFile::default_path(manifold_dir);
    let mut state =
        MergeStateFile::read(&state_path).map_err(|e| anyhow::anyhow!("read merge-state: {e}"))?;
    state.validation_result = Some(result.clone());
    state.updated_at = now_secs();
    state
        .write_atomic(&state_path)
        .map_err(|e| anyhow::anyhow!("write merge-state: {e}"))?;
    Ok(())
}

/// Enter the COMMIT phase and record `epoch_after` in one atomic
/// merge-state write (bn-3w2b; see the call site).
fn enter_commit_phase(
    manifold_dir: &Path,
    candidate: &maw_core::model::types::GitOid,
) -> Result<()> {
    let state_path = MergeStateFile::default_path(manifold_dir);
    let mut state =
        MergeStateFile::read(&state_path).map_err(|e| anyhow::anyhow!("read merge-state: {e}"))?;
    let epoch_after = maw_core::model::types::EpochId::new(candidate.as_str())
        .map_err(|e| anyhow::anyhow!("invalid candidate OID: {e}"))?;
    state
        .advance_to_commit(epoch_after, now_secs())
        .map_err(|e| anyhow::anyhow!("advance merge-state: {e}"))?;
    state
        .write_atomic(&state_path)
        .map_err(|e| anyhow::anyhow!("write merge-state: {e}"))?;
    Ok(())
}

/// What crash recovery needs to finish this merge's CLEANUP (bn-1fcox).
struct MergeTargetContext<'a> {
    target_workspace: &'a str,
    updates_epoch: bool,
    destroy_after: bool,
}

fn record_merge_target_context(
    manifold_dir: &Path,
    target_branch: &str,
    epoch_before_override: Option<&EpochId>,
    ctx: Option<&MergeTargetContext<'_>>,
) -> Result<()> {
    let state_path = MergeStateFile::default_path(manifold_dir);
    let mut state =
        MergeStateFile::read(&state_path).map_err(|e| anyhow::anyhow!("read merge-state: {e}"))?;
    state.target_branch = Some(target_branch.to_owned());
    if let Some(ctx) = ctx {
        state.target_workspace = Some(ctx.target_workspace.to_owned());
        state.updates_epoch = Some(ctx.updates_epoch);
        state.destroy_after = Some(ctx.destroy_after);
    }
    if let Some(epoch_before) = epoch_before_override {
        state.epoch_before = epoch_before.clone();
    }
    state.updated_at = now_secs();
    state
        .write_atomic(&state_path)
        .map_err(|e| anyhow::anyhow!("write merge-state: {e}"))?;
    Ok(())
}

/// Abort the merge by writing abort reason and removing merge-state.
fn abort_merge(manifold_dir: &Path, reason: &str) {
    let state_path = MergeStateFile::default_path(manifold_dir);
    if state_path.exists() {
        if let Ok(mut state) = MergeStateFile::read(&state_path) {
            let _ = state.abort(reason, now_secs());
            let _ = state.write_atomic(&state_path);
        }
        // Clean up the merge-state file
        let _ = std::fs::remove_file(&state_path);
    }
}

/// Handle `maw ws merge --abort`.
///
/// bn-1fcox: same recovery decision as `--recover`. A merge that never
/// reached COMMIT, or whose COMMIT CAS provably did not land, is cleared; a
/// merge whose commit already landed cannot be aborted without hiding
/// committed work (Prime Invariant), so it is finished forward instead and
/// the output says so (`maw undo` reverts it). An unprovable ref state is
/// refused with the journal kept.
///
/// # Errors
/// Lock timeout, I/O / deserialization failure, or an unprovable ref state.
pub fn abort_in_progress_merge(root: &Path, fmt: OutputFormat) -> Result<()> {
    recover::explicit(root, fmt, recover::Trigger::Abort)
}

/// Handle `maw ws merge --recover` (bn-1fcox).
///
/// Under the epoch lock, finishes an interrupted merge whose COMMIT CAS
/// landed (CLEANUP: target checkout, `--destroy`, journal removal), aborts
/// one whose CAS provably did not land, clears pre-COMMIT / terminal
/// journals, and refuses (keeping the journal) when the refs prove neither.
///
/// # Errors
/// Lock timeout, I/O / deserialization failure, or an unprovable ref state.
pub fn recover_in_progress_merge(root: &Path, fmt: OutputFormat) -> Result<()> {
    recover::explicit(root, fmt, recover::Trigger::Recover)
}

/// Get current Unix timestamp in seconds.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_ancestor_commit(
    ws_path: &Path,
    maybe_ancestor: &str,
    maybe_descendant: &str,
) -> Result<bool> {
    let repo = maw_git::GixRepo::open(ws_path)
        .with_context(|| format!("failed to open repo at {}", ws_path.display()))?;
    let ancestor = repo
        .rev_parse(maybe_ancestor)
        .with_context(|| format!("rev-parse '{maybe_ancestor}' failed"))?;
    let descendant = repo
        .rev_parse(maybe_descendant)
        .with_context(|| format!("rev-parse '{maybe_descendant}' failed"))?;
    repo.is_ancestor(ancestor, descendant)
        .context("is_ancestor failed")
}

fn merge_base_commit(ws_path: &Path, left: &str, right: &str) -> Result<Option<String>> {
    let repo = maw_git::GixRepo::open(ws_path)
        .with_context(|| format!("failed to open repo at {}", ws_path.display()))?;
    let Some(l) = repo.rev_parse_opt(left).context("rev-parse left failed")? else {
        return Ok(None);
    };
    let Some(r) = repo
        .rev_parse_opt(right)
        .context("rev-parse right failed")?
    else {
        return Ok(None);
    };
    let base = repo.merge_base(l, r).context("merge_base failed")?;
    Ok(base.map(|o| o.to_string()))
}

#[derive(Debug, Clone)]
struct ActiveChangeHead {
    change_id: String,
    change_branch: String,
    head_oid: String,
}

pub fn resolve_workspace_head_oid(ws_path: &Path) -> Result<String> {
    let repo = maw_git::GixRepo::open(ws_path)
        .with_context(|| format!("failed to open repo at {}", ws_path.display()))?;
    let oid = repo
        .rev_parse("HEAD")
        .context("failed to resolve workspace HEAD")?;
    Ok(oid.to_string())
}

fn active_change_heads_not_on_branch(
    root: &Path,
    target_branch: &str,
) -> Result<Vec<ActiveChangeHead>> {
    let store = ChangesStore::open(root);
    let active_changes = store
        .list_active_records()
        .context("Failed to read active changes")?;

    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let target_ref = format!("refs/heads/{target_branch}");
    let target_head = repo
        .rev_parse_opt(&target_ref)
        .map_err(|e| anyhow::anyhow!("failed to read {target_ref}: {e}"))?
        .map(|oid| oid.to_string());

    let mut out = Vec::new();
    for record in active_changes {
        let change_branch = record.git.change_branch.trim().to_string();
        if change_branch.is_empty() || change_branch == target_branch {
            continue;
        }

        let change_ref = format!("refs/heads/{change_branch}");
        let Some(change_head) = repo
            .rev_parse_opt(&change_ref)
            .map_err(|e| anyhow::anyhow!("failed to read {change_ref}: {e}"))?
        else {
            continue;
        };
        let change_head_oid = change_head.to_string();

        if let Some(target_head_oid) = target_head.as_deref()
            && is_ancestor_commit(root, &change_head_oid, target_head_oid)?
        {
            // Already landed on target branch; not a cross-target risk.
            continue;
        }

        out.push(ActiveChangeHead {
            change_id: record.change_id,
            change_branch,
            head_oid: change_head_oid,
        });
    }

    Ok(out)
}

fn guard_unbound_sources_against_active_change_ancestry(
    root: &Path,
    target_branch: &str,
    source_workspaces: &[String],
    workspace_dirs: &BTreeMap<WorkspaceId, PathBuf>,
) -> Result<()> {
    let risky_change_heads = active_change_heads_not_on_branch(root, target_branch)?;
    if risky_change_heads.is_empty() {
        return Ok(());
    }

    let target_ref = format!("refs/heads/{target_branch}");
    let target_head_oid = maw_core::refs::read_ref(root, &target_ref)?;

    for ws_name in source_workspaces {
        let ws_meta = super::metadata::read(root, ws_name).unwrap_or_default();
        if ws_meta.change_id.is_some() {
            continue;
        }

        let ws_id = WorkspaceId::new(ws_name)
            .map_err(|e| anyhow::anyhow!("invalid workspace name '{ws_name}': {e}"))?;
        let ws_path = workspace_dirs.get(&ws_id).ok_or_else(|| {
            anyhow::anyhow!("authoritative path is missing for workspace '{ws_name}'")
        })?;
        let ws_head = resolve_workspace_head_oid(ws_path)?;

        for change in &risky_change_heads {
            if is_ancestor_commit(root, &change.head_oid, &ws_head)? {
                bail!(
                    "Workspace '{}' is not bound to a change, but its HEAD includes active change '{}' (branch '{}') which is not yet on '{}'.\n  \
                     Refusing merge into '{}' to avoid promoting change-only commits to trunk.\n  \
                     To fix: merge this workspace into its change target, or recreate it with an explicit source that does not include '{}'.",
                    ws_name,
                    change.change_id,
                    change.change_branch,
                    target_branch,
                    target_branch,
                    change.change_branch
                );
            }

            let Some(target_head) = target_head_oid
                .as_ref()
                .map(maw_core::model::types::GitOid::as_str)
            else {
                continue;
            };

            let Some(common_ancestor) = merge_base_commit(root, &change.head_oid, &ws_head)? else {
                continue;
            };

            if !is_ancestor_commit(root, &common_ancestor, target_head)? {
                let short_common = &common_ancestor[..common_ancestor.len().min(12)];
                bail!(
                    "Workspace '{}' is not bound to a change, but its HEAD shares unmerged ancestry with active change '{}' (branch '{}') via commit '{}' not yet on '{}'.\n  \
                     Refusing merge into '{}' to avoid promoting change-only commits to trunk.\n  \
                     To fix: merge this workspace into its change target, or recreate it with an explicit source that does not include '{}'.",
                    ws_name,
                    change.change_id,
                    change.change_branch,
                    short_common,
                    target_branch,
                    target_branch,
                    change.change_branch
                );
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers: workspace management
// ---------------------------------------------------------------------------

/// Update the default workspace to check out the new epoch commit.
///
/// Uses the snapshot-based composable helpers to safely update the default
/// workspace's working copy, preserving uncommitted user work (working-copy-preserving).
///
/// Algorithm:
/// 1. SNAPSHOT — if dirty, capture via `snapshot_working_copy()` (stash create
///    + pinned ref, no stash-stack pollution).
/// 2. CHECKOUT — native `checkout_to()` with branch attachment (tree is clean
///    after snapshot; uses `checkout_tree + set_head_to_branch`, no shell-out).
///    (bn-8flz)
/// 3. REPLAY — `replay_snapshot_with_merge_protection()` applies the snapshot. Conflicts become
///    markers in the working tree (working-copy-preserving — conflicts are data, not errors).
/// 4. CLEANUP — if replay was clean, delete the snapshot ref. If conflicts,
///    KEEP the ref as a recovery anchor and print conflicted file list.
///
/// CRITICAL: errors and conflicts during replay never abort the cleanup phase.
/// The merge COMMIT has already succeeded — remaining cleanup (workspace
/// destroy, GC, merge-state removal) MUST still run.
///
/// # Errors
///
/// Fails when the default workspace cannot be opened or anchored, the
/// checkout intent cannot be recorded, a resumed update cannot pin or clean
/// the interrupted tree, or an injected failpoint fires. The merge journal
/// then stays for `maw ws merge --recover` (bn-15fzo).
#[expect(
    clippy::too_many_arguments,
    reason = "cleanup step needs explicit merge context from earlier phases"
)]
#[expect(
    clippy::too_many_lines,
    reason = "cleanup step preserves failure-handling order after merge commit"
)]
pub fn update_default_workspace(
    default_ws_path: &Path,
    ws_name: &str,
    branch: &str,
    epoch_before: &str,
    epoch_after: &str,
    workspace_base_before: Option<&str>,
    repo_root: &Path,
    target_updates_epoch: bool,
    text_mode: bool,
    source_workspace_names: &[String],
) -> Result<()> {
    use super::working_copy::{
        SnapshotReplayResult, checkout_in_place, checkout_to, clean_snapshotted_working_copy,
        cleanup_snapshot, merge_in_place, plan_in_place, replay_snapshot_with_merge_protection,
        snapshot_working_copy_preserving_tree,
    };

    let record_workspace_epoch = || {
        let Ok(oid) = maw_core::model::types::GitOid::new(epoch_after) else {
            return;
        };
        let epoch_ref = maw_core::refs::workspace_epoch_ref(ws_name);
        if let Err(e) = maw_core::refs::write_ref(repo_root, &epoch_ref, &oid) {
            tracing::warn!(
                "failed to update workspace epoch ref '{}' for '{}': {e}",
                epoch_ref,
                ws_name
            );
            // Keep the checkout intent: without the epoch ref it is the only
            // record that the checkout ran (bn-15fzo).
            return;
        }
        checkout_intent::clear(repo_root, ws_name);
    };

    // bn-15fzo: an earlier run of this function for the SAME merged commit
    // was interrupted after it snapshotted the target (the snapshot resets the
    // tree to the anchor) — possibly after the checkout too. The on-disk tree
    // is then NOT the pre-merge state; the intent's snapshot, relative to the
    // intent's anchor, is. Resume from it instead of anchoring at
    // `epoch_before` against a tree that may already be the merged one.
    let resume = match checkout_intent::read(repo_root, ws_name)? {
        Some(intent) if intent.epoch_after == epoch_after => Some(intent),
        Some(stale) => {
            // An interrupted checkout of a different commit. Its snapshot is
            // pinned; say where, and start fresh.
            if let Some(pin) = stale.recovery_ref.as_deref().or(stale.snapshot.as_deref()) {
                eprintln!(
                    "  WARNING: an earlier interrupted update of '{ws_name}' (to {}) left its \
                     pre-merge edits pinned at {pin}",
                    &stale.epoch_after[..stale.epoch_after.len().min(12)]
                );
            }
            checkout_intent::clear(repo_root, ws_name);
            None
        }
        None => None,
    };

    let updated_message = || {
        if target_updates_epoch {
            if ws_name == "default" {
                "Default workspace updated to new epoch.".to_string()
            } else {
                format!("Workspace '{ws_name}' updated to new epoch.")
            }
        } else {
            format!("Workspace '{ws_name}' updated to branch '{branch}'.")
        }
    };

    let fallback_anchor = epoch_before.to_owned();
    let anchor_epoch = if let Some(base_before) = workspace_base_before {
        if base_before == epoch_before {
            base_before.to_owned()
        } else {
            match is_ancestor_commit(default_ws_path, base_before, epoch_before) {
                Ok(true) => base_before.to_owned(),
                Ok(false) => fallback_anchor,
                Err(e) => {
                    tracing::warn!(
                        "failed to verify target workspace base ancestry ({} -> {}): {e}",
                        base_before,
                        epoch_before
                    );
                    fallback_anchor
                }
            }
        }
    } else {
        let ref_name = maw_core::refs::workspace_epoch_ref(ws_name);
        match maw_core::refs::read_ref(repo_root, &ref_name) {
            Ok(Some(ws_epoch_oid)) => {
                let ws_epoch = ws_epoch_oid.as_str();
                if ws_epoch == epoch_before {
                    fallback_anchor
                } else {
                    match is_ancestor_commit(default_ws_path, ws_epoch, epoch_before) {
                        Ok(true) => ws_epoch.to_owned(),
                        Ok(false) => fallback_anchor,
                        Err(e) => {
                            tracing::warn!(
                                "failed to verify default workspace epoch ancestry ({} -> {}): {e}",
                                ws_epoch,
                                epoch_before
                            );
                            fallback_anchor
                        }
                    }
                }
            }
            _ => fallback_anchor,
        }
    };

    // bn-15fzo: resuming, the anchor is the one the snapshot was taken against.
    let anchor_epoch = resume
        .as_ref()
        .map_or(anchor_epoch, |intent| intent.anchor.clone());

    // Step 0: ANCHOR — detach HEAD at the default workspace base epoch
    // (or epoch_before fallback) without touching the
    // working tree.
    //
    // The COMMIT phase has already moved the branch ref to the new epoch, but
    // the working tree still has the old epoch's files (possibly with user
    // edits). If we snapshot now, `git stash create` would capture deltas
    // relative to the NEW epoch (the branch's current target), which includes
    // spurious "reversions" of the merge results.
    //
    // We need HEAD at the default workspace's own base epoch so the stash
    // captures only the ACTUAL user changes relative to that workspace state.
    //
    // When the global epoch advances via a non-default target, default may legitimately lag behind
    // epoch_before. Anchoring at epoch_before in that case turns legitimate
    // missing files into synthetic deletions during replay.
    //
    // We can't use `git checkout --detach` because it updates the working
    // tree (which fails with dirty files or destroys them with --force).
    // Instead we write the raw OID to the worktree's HEAD file — the
    // standard git plumbing for detaching without a tree update.
    {
        let ws_repo = maw_git::GixRepo::open(default_ws_path)
            .with_context(|| format!("failed to open repo at {}", default_ws_path.display()))?;
        let head_path = ws_repo.git_dir().join("HEAD");
        // Resuming (bn-15fzo): the tree may already be the merged one, so
        // anything left on disk is measured against the merged commit.
        let detach_at = if resume.is_some() {
            epoch_after
        } else {
            anchor_epoch.as_str()
        };
        std::fs::write(&head_path, format!("{detach_at}\n"))
            .with_context(|| format!("failed to write detached HEAD to {}", head_path.display()))?;

        // Reset the index to match HEAD (anchor_epoch) without touching the
        // working tree. This ensures gix `status()` / `worktree_state_commit`
        // see only user changes. Re-open after the HEAD rewrite so unstage_all
        // observes the new HEAD.
        let ws_repo_post = maw_git::GixRepo::open(default_ws_path).with_context(|| {
            format!(
                "failed to re-open repo at {} after HEAD rewrite",
                default_ws_path.display()
            )
        })?;
        if let Err(e) = ws_repo_post.unstage_all() {
            tracing::warn!("unstage_all failed during anchor step: {e}");
        }
    }

    // bn-1xmk: capture the trunk's uncommitted content in MEMORY before any
    // snapshot/checkout touches the tree. HEAD is now anchored at `anchor_epoch`
    // and the index is reset to it, so this is the true set of user edits
    // relative to the workspace's own base. This map is the authoritative user
    // state and the ultimate backstop for the post-replay fidelity repair
    // below — it does not depend on `git stash create` succeeding.
    // Resuming (bn-15fzo): the tree is NOT the pre-merge state (the snapshot
    // already reset it, and the checkout may have run), so there is no
    // in-memory pre-merge content to verify against; the intent's snapshot is
    // the authority.
    let (pre_merge_dirty, capture_incomplete) = if resume.is_some() {
        (Vec::new(), None)
    } else {
        capture_pre_merge_dirty(default_ws_path)
    };
    if !pre_merge_dirty.is_empty() {
        // Visibility: one loud line so a dirty-trunk merge is never silent.
        eprintln!(
            "  preserving {} uncommitted trunk file(s) across merge (recovery snapshot pinned)",
            pre_merge_dirty.len()
        );
    }

    // Durable recovery ref (bn-1xmk): pinned under refs/manifold/recovery/<ws>/
    // so `maw ws recover` lists it as a "pinned" row. Kept even on a clean
    // replay (subject to normal gc), unlike the ephemeral snapshot ref which is
    // deleted on clean replay and is invisible to recover.
    let mut durable_recovery_ref: Option<String> = None;

    // bn-1eg2u: what a resumed run found on disk beyond the interrupted
    // update, pinned; reported path by path once the replay is done.
    let mut residual_pin: Option<ResidualPin> = None;

    // bn-15fzo: resuming, the snapshot is the one the interrupted run took.
    let resumed = resume
        .as_ref()
        .map(|intent| {
            resume_interrupted_checkout(
                default_ws_path,
                repo_root,
                ws_name,
                branch,
                epoch_after,
                intent,
                text_mode,
            )
        })
        .transpose()?;
    let resuming = resumed.is_some();
    // bn-2ds48: the snapshot failed and the in-memory pin stands in for it.
    let mut in_fallback = false;

    // Step 1: SNAPSHOT — capture dirty state if any.
    // FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT (bn-3jqfk): `error` forces the
    // snapshot-failed fallback below (pin from memory + force checkout).
    // bn-15fzo: when resuming, the snapshot is the one the interrupted run took.
    let snapshot = match resumed.map_or_else(
        || {
            maw::fp!("FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT").and_then(|()| {
                snapshot_working_copy_preserving_tree(default_ws_path, repo_root, ws_name)
            })
        },
        |(snap, pinned, residual)| {
            durable_recovery_ref = pinned;
            residual_pin = residual;
            Ok(snap)
        },
    ) {
        Ok(snap) => snap,
        Err(e) => {
            // Snapshot failed. The COMMIT already succeeded so we must not
            // abort, but we also must not silently lose the user's edits.
            // Pin a durable recovery ref from the in-memory pre-merge content
            // (item a: the stash-None-despite-dirty case now surfaces here),
            // then force-checkout and repair committed-unchanged files from
            // memory so an untouched dirty trunk file survives byte-for-byte.
            eprintln!("  WARNING: snapshot_working_copy failed: {e:#}");
            // bn-1dlkd: the force checkout below discards everything on disk
            // that is not in the in-memory capture. If that capture is
            // incomplete (e.g. the same status failure that broke the
            // snapshot), or it could not be pinned, fail CLOSED: leave the
            // worktree untouched and keep the journal for `--recover`.
            if let Some(why) = &capture_incomplete {
                return Err(refuse_uncaptured_checkout(
                    default_ws_path,
                    ws_name,
                    branch,
                    epoch_after,
                    &format!(
                        "the snapshot failed ({e:#}) and the in-memory capture is incomplete ({why})"
                    ),
                ));
            }
            durable_recovery_ref =
                pin_pre_merge_recovery_ref(repo_root, ws_name, &anchor_epoch, &pre_merge_dirty);
            if !pre_merge_dirty.is_empty() && durable_recovery_ref.is_none() {
                return Err(refuse_uncaptured_checkout(
                    default_ws_path,
                    ws_name,
                    branch,
                    epoch_after,
                    &format!(
                        "the snapshot failed ({e:#}) and the recovery pin of the in-memory capture failed"
                    ),
                ));
            }
            // bn-1eg2u: record the intent before the force checkout, as the
            // main path does, with the in-memory pin as the snapshot (a
            // commit on the anchor, which the replay handles like a stash).
            // A crash from here on resumes by replaying the pin against the
            // anchor instead of re-snapshotting the merged tree.
            let pin_oid = match durable_recovery_ref.as_deref() {
                Some(pin) => Some(
                    maw_core::refs::read_ref(repo_root, pin)
                        .ok()
                        .flatten()
                        .map(|oid| oid.as_str().to_owned())
                        .ok_or_else(|| {
                            refuse_uncaptured_checkout(
                                default_ws_path,
                                ws_name,
                                branch,
                                epoch_after,
                                &format!(
                                    "the snapshot failed ({e:#}) and the recovery pin {pin} cannot be read back"
                                ),
                            )
                        })?,
                ),
                None => None,
            };
            let intent = checkout_intent::CheckoutIntent {
                epoch_after: epoch_after.to_owned(),
                anchor: anchor_epoch.clone(),
                snapshot: pin_oid,
                recovery_ref: durable_recovery_ref.clone(),
            };
            checkout_intent::write(repo_root, ws_name, &intent)
                .context("cannot record target checkout intent; keep the merge journal and retry maw ws merge --recover")?;
            eprintln!("  Falling back to force checkout (replaying trunk edits from memory)...");
            // The step-2 checkout below runs again and reports what it kept.
            let captured: Vec<PathBuf> = pre_merge_dirty.iter().map(|(p, _)| p.clone()).collect();
            let _ = force_checkout_fallback(default_ws_path, ws_name, branch, text_mode, &captured);
            // FP: crash inside the snapshot-failed fallback, after its force
            // checkout and before the replay of the pin (bn-1eg2u). The tree
            // is the merged tree; the user's edits exist only in the pin.
            maw::fp!("FP_CLEANUP_FALLBACK_AFTER_CHECKOUT")?;
            // bn-2ds48: from here on the fallback is the resumed update: the
            // pin (the anchor tree plus exactly the captured entries) is the
            // snapshot, replayed below with the driver-aware 3-way merge, so
            // a path the merge also changed is merged, not left at the
            // merged version. The capture was complete (checked above), so
            // the replay touches exactly what the pin holds.
            in_fallback = true;
            intent
                .snapshot
                .as_deref()
                .map(|oid| adopt_snapshot(repo_root, ws_name, oid))
        }
    };

    // Pin the durable recovery ref from the ephemeral snapshot's commit (the
    // ADMIN-safe stash built by `snapshot_working_copy`) so recovery survives a
    // clean replay too.
    if let Some(snap) = &snapshot
        && !resuming
        && !in_fallback
    {
        durable_recovery_ref =
            pin_recovery_ref_from_oid(repo_root, ws_name, &snap.oid).or_else(|| {
                pin_pre_merge_recovery_ref(repo_root, ws_name, &anchor_epoch, &pre_merge_dirty)
            });
    }

    // Persist replay intent BEFORE snapshot cleanup changes the tree. An
    // interrupted cleanup must resume from this snapshot, not snapshot the
    // partially cleaned tree as if it were the user's original edits.
    // bn-1v7b5: the files to merge if the target can be updated in place,
    // without touching an uncommitted file the merge leaves alone; and the
    // report of that checkout. `None`: reset, check out and replay.
    let mut in_place: Option<(Vec<PathBuf>, maw_git::CheckoutReport)> = None;
    if !resuming && !in_fallback {
        let intent = checkout_intent::CheckoutIntent {
            epoch_after: epoch_after.to_owned(),
            anchor: anchor_epoch.clone(),
            snapshot: snapshot.as_ref().map(|s| s.oid.clone()),
            recovery_ref: durable_recovery_ref.clone(),
        };
        checkout_intent::write(repo_root, ws_name, &intent)
            .context("cannot record target checkout intent; keep the merge journal and retry maw ws merge --recover")?;
        let planned = branch_is_at(default_ws_path, branch, epoch_after)
            .then(|| {
                plan_in_place(
                    default_ws_path,
                    snapshot.as_ref(),
                    &anchor_epoch,
                    epoch_after,
                )
            })
            .transpose()
            .map(Option::flatten)
            .and_then(|plan| {
                plan.map(|plan| {
                    checkout_in_place(
                        default_ws_path,
                        &anchor_epoch,
                        epoch_after,
                        Some(branch),
                        plan,
                    )
                })
                .transpose()
            });
        match planned {
            Ok(done) => in_place = done,
            Err(e) => tracing::warn!("in-place update failed, replaying instead: {e:#}"),
        }
        if in_place.is_none()
            && let Some(snapshot) = &snapshot
        {
            clean_snapshotted_working_copy(default_ws_path, snapshot)?;
        }
    }

    // Step 2: CHECKOUT — switch to the branch (tree is clean after snapshot).
    // bn-13aze: the directories it keeps in place (ignored or untracked
    // content where the merged tree has a file) are reported below.
    let checked_out = in_place.as_ref().map_or_else(
        || checkout_to(default_ws_path, branch, Some(branch)).map(|report| report.kept()),
        |(_, report)| Ok(report.kept()),
    );
    let kept_directories = match checked_out {
        Ok(kept) => kept,
        Err(e) => {
            // Checkout failed — fall back to force checkout.
            // This can happen when the merge introduces files that exist as
            // untracked in the (now-cleaned) working tree. `git checkout`
            // refuses to overwrite them, but they were already captured in the
            // snapshot. Force checkout gets us to the right tree; the snapshot
            // replay below will restore the user's versions and surface
            // conflicts. (bn-2fk0)
            tracing::warn!("checkout_to failed, using force checkout: {e:#}");
            // The snapshot (or the in-memory pin) holds every untracked path.
            let captured: Vec<PathBuf> = pre_merge_dirty.iter().map(|(p, _)| p.clone()).collect();
            force_checkout_fallback(default_ws_path, ws_name, branch, text_mode, &captured)
        }
    };
    let source_label = if source_workspace_names.len() == 1 {
        source_workspace_names[0].clone()
    } else {
        source_workspace_names.join(", ")
    };
    let report_kept = || {
        report_kept_paths(
            default_ws_path,
            ws_name,
            &source_label,
            &kept_directories,
            Some(&anchor_epoch),
            epoch_after,
        );
    };

    // LFS post-checkout pass: `checkout_to` now uses the native `checkout_tree`
    // (bn-8flz — no more git checkout CLI). Run our native smudge post-pass to
    // ensure every LFS-tracked file has SOMETHING on disk (real content if
    // object exists, pointer text if not). Pass epoch_after because HEAD may
    // still be at the old epoch if checkout_to failed and we fell through to
    // force_checkout_fallback.
    lfs_post_checkout(default_ws_path, epoch_after);

    // FP: crash after the target checkout, before the snapshot replay and the
    // per-workspace epoch ref write (bn-15fzo). The tree is the merged tree;
    // the user's pre-merge edits exist only in the pinned snapshot.
    maw::fp!("FP_CLEANUP_AFTER_DEFAULT_CHECKOUT")?;

    // Step 3: REPLAY — if there was a snapshot, replay it.
    let contested = in_place.as_ref().map(|(contested, _)| contested.as_slice());
    if snapshot.is_none() && contested.is_none_or(<[PathBuf]>::is_empty) {
        // Clean workspace — checkout was enough.
        report_kept();
        if let Some(pin) = &residual_pin {
            report_resume_residual(default_ws_path, ws_name, pin, &anchor_epoch, epoch_after);
        }
        record_workspace_epoch();
        if text_mode {
            println!("  {}", updated_message());
        }
        return Ok(());
    }
    let snapshot_oid = snapshot.as_ref().map_or("", |s| s.oid.as_str());
    let report_snapshot_ref = || {
        if let Some(snapshot) = &snapshot {
            eprintln!("  Snapshot preserved at: {}", snapshot.ref_name);
        }
    };

    // Always route through the merge-protection replay when there is a
    // snapshot. It applies the snapshot as is when nothing
    // overlaps, and otherwise runs driver-aware 3-way merges. This closes the
    // mode-(b) gap where a dirty trunk file whose committed content changed
    // (e.g. absorbed out-of-maw commits) was restored by a bare `stash_apply`
    // that bypassed `merge=union` drivers (bn-1xmk).
    let used_merge_protection = true;
    let replay_result = match (contested, &snapshot) {
        (Some(contested), _) => merge_in_place(
            default_ws_path,
            snapshot.as_ref(),
            &anchor_epoch,
            epoch_after,
            contested,
            &source_label,
            ws_name,
        ),
        (None, Some(snapshot)) => replay_snapshot_with_merge_protection(
            default_ws_path,
            snapshot,
            &anchor_epoch,
            epoch_after,
            source_workspace_names,
            ws_name,
        ),
        (None, None) => Ok(SnapshotReplayResult::Clean),
    };

    match replay_result {
        Ok(SnapshotReplayResult::Clean) => {
            // Step 4a: CLEANUP — replay was clean, delete snapshot ref.
            if let Err(e) = cleanup_snapshot(repo_root, ws_name) {
                // Non-fatal — the ref is harmless, just orphaned.
                tracing::warn!("failed to clean up snapshot ref: {e}");
            }
            if text_mode {
                println!("  {}", updated_message());
                println!("  User work replayed successfully.");
            }
        }
        Ok(SnapshotReplayResult::Conflicts(conflicts)) if used_merge_protection => {
            // Step 4b-protected: Conflicts from merge-vs-local overlap.
            // The merge succeeded and the epoch advanced. These conflicts
            // are between the merge result and uncommitted local edits that
            // were in the target workspace before the merge.
            // bn-2ygs0: symlink/type conflicts have no markers — report them
            // separately, with the exact command that restores the user's side.
            let (type_conflicts, marker_conflicts): (Vec<_>, Vec<_>) =
                conflicts.iter().partition(|c| c.type_conflict.is_some());
            if !type_conflicts.is_empty() {
                report_replay_type_conflicts(
                    &type_conflicts,
                    ws_name,
                    &source_label,
                    default_ws_path,
                    durable_recovery_ref.as_deref(),
                    snapshot_oid,
                    "To keep what is on disk, do nothing: the working copy is consistent.",
                );
            }
            if !marker_conflicts.is_empty() {
                eprintln!();
                eprintln!(
                    "  WARNING: {} file(s) in '{}' have local-vs-merge conflicts.",
                    marker_conflicts.len(),
                    ws_name,
                );
                eprintln!();
                eprintln!("  What happened: '{ws_name}' had uncommitted edits to files that");
                eprintln!(
                    "  '{source_label}' also modified. Both versions are in conflict markers:"
                );
                eprintln!();
                eprintln!("    <<<<<<< {source_label}   — from the merged workspace");
                eprintln!("    ||||||| base");
                eprintln!("    =======");
                eprintln!("    >>>>>>> {ws_name}   — uncommitted edits in {ws_name}");
                eprintln!();
                for c in &marker_conflicts {
                    eprintln!("    [{:>20}] {}", c.conflict_type, c.path);
                }
                eprintln!();
                eprintln!("  To fix (pick one):");
                eprintln!(
                    "    maw ws resolve {ws_name} --keep {source_label}    # keep merged version"
                );
                eprintln!("    maw ws resolve {ws_name} --keep {ws_name}    # keep local edits");
                eprintln!(
                    "    maw ws resolve {ws_name} --keep both    # keep both sides concatenated"
                );
                eprintln!(
                    "    maw ws resolve {ws_name} --list                  # list conflicted files"
                );
                eprintln!();
            }
            eprintln!("  The merge commit is safe — epoch has advanced. These conflicts only");
            eprintln!(
                "  affect the working copy at {}.",
                default_ws_path.display()
            );
            if text_mode {
                println!(
                    "  {} ({} local-vs-merge conflict(s) — see above to resolve).",
                    updated_message(),
                    conflicts.len()
                );
            }
        }
        Ok(SnapshotReplayResult::Conflicts(conflicts)) => {
            // Step 4b: Regular stash-replay conflicts (no merge protection).
            // KEEP snapshot ref as recovery anchor.
            eprintln!(
                "  WARNING: {} file(s) have conflicts after replay onto updated target:",
                conflicts.len()
            );
            for c in &conflicts {
                eprintln!("    [{:>20}] {}", c.conflict_type, c.path);
            }
            report_snapshot_ref();
            report_unreplayed_snapshot(
                default_ws_path,
                ws_name,
                snapshot_oid,
                durable_recovery_ref.as_deref(),
            );
            if text_mode {
                println!(
                    "  {} ({} conflict(s) — resolve manually).",
                    updated_message(),
                    conflicts.len()
                );
            }
        }
        Err(e) => {
            // Replay hard-failed. Snapshot ref is kept for recovery.
            eprintln!("  WARNING: replay_snapshot failed: {e:#}");
            report_snapshot_ref();
            if snapshot.is_none() {
                // Edited during the update; the merge above said what it left.
            } else if pre_merge_dirty.is_empty() {
                // bn-7xuvm: resumed (no in-memory capture, so no fidelity
                // repair below): every snapshot path not on disk as
                // snapshotted, with a command that works as printed. (The
                // snapshot is a single-parent commit, so the old
                // `git stash apply <oid>` hint always failed.)
                report_unreplayed_snapshot(
                    default_ws_path,
                    ws_name,
                    snapshot_oid,
                    durable_recovery_ref.as_deref(),
                );
            } else {
                // bn-2ds48 / bn-7xuvm: the fidelity repair below puts back
                // every path the merge left alone; name each merge-changed
                // path left at the merged version, with its restore command
                // from the pin.
                report_fallback_unreplayed(
                    default_ws_path,
                    ws_name,
                    &pre_merge_dirty,
                    &anchor_epoch,
                    epoch_after,
                    durable_recovery_ref.as_deref(),
                );
            }
            if text_mode {
                println!(
                    "  {} (replay failed, snapshot preserved).",
                    updated_message()
                );
            }
        }
    }

    // bn-1xmk: post-replay fidelity verification. For every trunk file that was
    // uncommitted-dirty before the merge AND whose committed content the merge
    // did NOT change, the user's uncommitted version is the sole authority and
    // must be present on disk byte-for-byte. If the replay produced anything
    // else (the events-journal clobber class), repair it from the in-memory
    // pre-merge content and print a loud, actionable recovery pointer.
    // bn-1v7b5: an in-place update never touched those files, so anything
    // different there now is a newer write by another program.
    if in_place.is_none() {
        verify_trunk_replay_fidelity(
            default_ws_path,
            repo_root,
            ws_name,
            &pre_merge_dirty,
            &anchor_epoch,
            epoch_after,
            durable_recovery_ref.as_deref(),
        );
    }

    report_kept();

    if let Some(pin) = &residual_pin {
        report_resume_residual(default_ws_path, ws_name, pin, &anchor_epoch, epoch_after);
    }

    record_workspace_epoch();

    Ok(())
}

/// Whether `branch` points at commit `oid`.
fn branch_is_at(ws_path: &Path, branch: &str, oid: &str) -> bool {
    maw_git::GixRepo::open(ws_path).is_ok_and(|repo| {
        matches!(
            (repo.rev_parse(branch), repo.rev_parse(oid)),
            (Ok(a), Ok(b)) if a == b
        )
    })
}

/// The tree of `rev` in the repo at `ws_path`, or `None` if it cannot be read.
fn tree_of(ws_path: &Path, rev: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(ws_path)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{tree}}"),
        ])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|t| !t.is_empty())
}

/// bn-15fzo: resume a target update of `epoch_after` that an earlier run
/// interrupted after its snapshot (and possibly after its checkout).
///
/// On entry HEAD is detached at `epoch_after` with the index reset to it.
/// Whatever the interrupted run left on disk is cleaned away — pinned first
/// when it is anything other than the anchor tree (crash before the checkout)
/// or the fully replayed snapshot (crash after the replay), e.g. a partial
/// replay or edits made since — and the interrupted run's snapshot is
/// returned for the caller to replay against the intent's anchor. Returns
/// the snapshot and its durable recovery ref, plus the pin of any residual
/// changes that were neither (bn-1eg2u).
fn resume_interrupted_checkout(
    ws_path: &Path,
    repo_root: &Path,
    ws_name: &str,
    branch: &str,
    epoch_after: &str,
    intent: &checkout_intent::CheckoutIntent,
    text_mode: bool,
) -> Result<(
    Option<super::working_copy::SnapshotRef>,
    Option<String>,
    Option<ResidualPin>,
)> {
    use super::working_copy::{
        clean_snapshotted_working_copy, cleanup_snapshot, snapshot_working_copy_preserving_tree,
    };

    let source = intent
        .recovery_ref
        .as_deref()
        .or(intent.snapshot.as_deref())
        .unwrap_or("none — it was clean");
    eprintln!("  resuming an interrupted update of '{ws_name}' (its pre-merge edits: {source})");

    let (residual_dirty, residual_incomplete) = capture_pre_merge_dirty(ws_path);
    // bn-13aze: what the interrupted checkout kept in place (HEAD is the
    // merged commit here); their "deletion" is not an edit made since.
    let kept_now: Vec<PathBuf> = maw_git::GixRepo::open(ws_path)
        .ok()
        .and_then(|repo| {
            let head = repo.rev_parse(epoch_after).ok()?;
            repo.directories_checkout_would_keep(head, ws_path).ok()
        })
        .unwrap_or_default();
    let mut residual_pin: Option<ResidualPin> = None;
    // FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT (bn-1dlkd): `error` drives the
    // resume's snapshot-failed branch, as it does the live update's.
    match maw::fp!("FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT")
        .and_then(|()| snapshot_working_copy_preserving_tree(ws_path, repo_root, ws_name))
    {
        Ok(Some(residual)) => {
            let residual_tree = tree_of(ws_path, &residual.oid);
            let expected = residual_tree.is_some()
                && (residual_tree == tree_of(ws_path, &intent.anchor)
                    || intent
                        .snapshot
                        .as_deref()
                        .is_some_and(|snap| tree_of(ws_path, snap) == residual_tree)
                    || only_known_entries(ws_path, epoch_after, &residual.oid, intent)
                    || only_kept_deletions(ws_path, epoch_after, &residual.oid, &kept_now));
            if !expected {
                let pin = pin_recovery_ref_from_oid(repo_root, ws_name, &residual.oid)
                    .context("cannot pin edits made since the interrupted checkout; retry maw ws merge --recover")?;
                eprintln!(
                    "  WARNING: '{ws_name}' held changes beyond the interrupted update \
                     (a partial replay, or edits made since). They are pinned at {pin}; \
                     the pre-merge edits are replayed from {source}."
                );
                residual_pin = Some(ResidualPin {
                    ref_name: pin,
                    oid: residual.oid.clone(),
                    replayed: intent.snapshot.clone(),
                });
            }
            clean_snapshotted_working_copy(ws_path, &residual)?;
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("  WARNING: snapshot of the interrupted tree failed: {e:#}");
            // bn-1dlkd: same fail-closed rule as the live update — never
            // force-checkout over residual edits that were not captured and
            // pinned. The intent stays for the next `--recover`.
            if let Some(why) = &residual_incomplete {
                return Err(refuse_uncaptured_checkout(
                    ws_path,
                    ws_name,
                    branch,
                    epoch_after,
                    &format!(
                        "the snapshot failed ({e:#}) and the in-memory capture is incomplete ({why})"
                    ),
                ));
            }
            let pin = pin_pre_merge_recovery_ref(repo_root, ws_name, epoch_after, &residual_dirty);
            if !residual_dirty.is_empty() && pin.is_none() {
                return Err(refuse_uncaptured_checkout(
                    ws_path,
                    ws_name,
                    branch,
                    epoch_after,
                    &format!(
                        "the snapshot failed ({e:#}) and the recovery pin of the in-memory capture failed"
                    ),
                ));
            }
            if let Some(pin) = pin {
                eprintln!("  Its content is pinned at {pin}.");
                residual_pin = maw_core::refs::read_ref(repo_root, &pin)
                    .ok()
                    .flatten()
                    .map(|oid| ResidualPin {
                        oid: oid.as_str().to_owned(),
                        ref_name: pin,
                        replayed: intent.snapshot.clone(),
                    });
            }
            // The caller's checkout runs again and reports what it kept.
            let captured: Vec<PathBuf> = residual_dirty.iter().map(|(p, _)| p.clone()).collect();
            let _ = force_checkout_fallback(ws_path, ws_name, branch, text_mode, &captured);
        }
    }

    // `snapshot_working_copy` moved the ephemeral snapshot ref; point it back
    // at the interrupted run's snapshot (kept on a conflicted replay).
    let snapshot = intent
        .snapshot
        .as_deref()
        .map(|oid| adopt_snapshot(repo_root, ws_name, oid));
    if snapshot.is_none()
        && let Err(e) = cleanup_snapshot(repo_root, ws_name)
    {
        tracing::warn!("failed to clean up snapshot ref: {e}");
    }
    Ok((snapshot, intent.recovery_ref.clone(), residual_pin))
}

/// bn-1v7b5: whether every path where `residual` (a snapshot on `head`)
/// differs from `head` is there as it was before the interrupted update: as in
/// its snapshot, or as in its anchor. An interrupted in-place update leaves
/// such a mix, and nothing else.
fn only_known_entries(
    ws_path: &Path,
    head: &str,
    residual: &str,
    intent: &checkout_intent::CheckoutIntent,
) -> bool {
    // Path to "<mode> <oid>" of the entry in `to`, for all that differ.
    let differing = |from: &str, to: &str| -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
        let out = std::process::Command::new("git")
            .current_dir(ws_path)
            .args([
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--raw",
                "--no-abbrev",
            ])
            .args([from, to])
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        let mut fields = out.stdout.split(|b| *b == 0).filter(|f| !f.is_empty());
        let mut entries = BTreeMap::new();
        // ":<old mode> <new mode> <old oid> <new oid> <status>", then the path.
        while let Some(meta) = fields.next() {
            let meta: Vec<&[u8]> = meta.split(|b| *b == b' ').collect();
            let (Some(mode), Some(oid), Some(path)) = (meta.get(1), meta.get(3), fields.next())
            else {
                return None;
            };
            entries.insert(path.to_vec(), [mode, b" ".as_slice(), oid].concat());
        }
        Some(entries)
    };
    let Some(left) = differing(head, residual) else {
        return false;
    };
    let before: Vec<_> = std::iter::once(intent.anchor.as_str())
        .chain(intent.snapshot.as_deref())
        .filter_map(|commit| differing(head, commit))
        .collect();
    left.iter()
        .all(|(path, entry)| before.iter().any(|b| b.get(path) == Some(entry)))
}

/// bn-13aze: whether `residual` (a snapshot on `head`) differs from `head`
/// ONLY by deleting the entries the interrupted checkout kept a directory or
/// file in place of (`kept`): a kept directory reads as the deletion of the
/// merged file, a kept file as the deletion of the merged entries under it.
/// Any other change (an addition, an edit) makes it `false`.
fn only_kept_deletions(ws_path: &Path, head: &str, residual: &str, kept: &[PathBuf]) -> bool {
    if kept.is_empty() {
        return false;
    }
    let Ok(out) = std::process::Command::new("git")
        .current_dir(ws_path)
        .args([
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            head,
            residual,
        ])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let fields: Vec<&[u8]> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .collect();
    if fields.is_empty() || !fields.len().is_multiple_of(2) {
        return false;
    }
    fields.chunks(2).all(|pair| {
        let Ok(path) = std::str::from_utf8(pair[1]) else {
            return false;
        };
        pair[0] == b"D"
            && kept
                .iter()
                .any(|k| Path::new(path) == k.as_path() || Path::new(path).starts_with(k))
    })
}

/// Point `ws_name`'s ephemeral snapshot ref at `oid` (kept on a conflicted
/// replay) and return it as the snapshot to replay: the interrupted run's
/// snapshot when resuming, or the in-memory recovery pin in the
/// snapshot-failed fallback (bn-2ds48).
fn adopt_snapshot(repo_root: &Path, ws_name: &str, oid: &str) -> super::working_copy::SnapshotRef {
    let ref_name = super::working_copy::snapshot_ref_name(ws_name);
    match GitOid::new(oid) {
        Ok(git_oid) => {
            if let Err(e) = maw_core::refs::write_ref(repo_root, &ref_name, &git_oid) {
                tracing::warn!("failed to restore snapshot ref '{ref_name}': {e}");
            }
        }
        Err(e) => tracing::warn!("invalid snapshot OID '{oid}' in checkout intent: {e}"),
    }
    super::working_copy::SnapshotRef {
        oid: oid.to_owned(),
        ref_name,
    }
}

/// Residual worktree changes a resumed target update found and pinned
/// (bn-1eg2u): edits made after the crash, or a partial replay.
struct ResidualPin {
    /// The durable recovery ref pinning them.
    ref_name: String,
    /// The pinned commit (its first parent is the merged commit).
    oid: String,
    /// The interrupted run's snapshot, which the replay reproduces.
    replayed: Option<String>,
}

/// Whether the worktree entry `disk` is the tree entry `entry` (mode, bytes).
fn disk_matches_tree_entry(
    disk: &DiskSide,
    entry: Option<&(maw_git::EntryMode, maw_git::GitOid, Vec<u8>)>,
) -> bool {
    match (disk, entry) {
        (DiskSide::Absent, None) => true,
        (DiskSide::Symlink(target), Some((maw_git::EntryMode::Link, _, content))) => {
            symlink_target_bytes(target) == *content
        }
        (DiskSide::File { bytes, mode }, Some((tree_mode, _, content))) => {
            bytes == content
                && match tree_mode {
                    maw_git::EntryMode::Blob => mode & 0o111 == 0,
                    maw_git::EntryMode::BlobExecutable => mode & 0o111 != 0,
                    _ => false,
                }
        }
        _ => false,
    }
}

/// After a resumed target update (bn-1eg2u): name every path whose pinned
/// residual version is lost from the worktree, with the exact command that
/// restores it.
///
/// The residual is NOT merged back automatically. It was captured against
/// the merged commit, but it may be (a) the anchor tree plus edits made after
/// a crash before the checkout, where every merged path reads as "reverted",
/// (b) a partial or complete replay of the pre-merge edits, which the replay
/// just redid, or (c) a mid-checkout mix of both. No single base makes a
/// 3-way merge of it correct in all three cases, and a wrong base would
/// silently revert merged content or duplicate replayed hunks. So it stays
/// pinned, and only what is genuinely new is listed: a path whose pinned
/// version is neither the anchor's nor the snapshot's (the pre-merge state the
/// replay reproduces) nor what is on disk now.
fn report_resume_residual(
    ws_path: &Path,
    ws_name: &str,
    pin: &ResidualPin,
    anchor_epoch: &str,
    epoch_after: &str,
) {
    let Ok(repo) = maw_git::GixRepo::open(ws_path) else {
        return;
    };
    let resolve = |rev: &str| repo.rev_parse(rev).ok();
    let (Some(after), Some(pinned), Some(anchor)) = (
        resolve(epoch_after),
        resolve(&pin.oid),
        resolve(anchor_epoch),
    ) else {
        return;
    };
    let tree = |commit| repo.read_commit(commit).ok().map(|c| c.tree_oid);
    let (Some(after_tree), Some(pinned_tree)) = (tree(after), tree(pinned)) else {
        return;
    };
    let Ok(changes) = repo.diff_trees(Some(after_tree), pinned_tree) else {
        return;
    };
    let entry_at = |commit, rel: &str| repo.read_blob_at_path(commit, rel).ok().flatten();
    let mut lost = Vec::new();
    for change in changes {
        let rel = change.path;
        let pinned_entry = entry_at(pinned, &rel);
        // bn-1v7b5: a crashed in-place update leaves the user's files as they
        // are, so the residual also holds versions the snapshot has.
        let is_known = std::iter::once(anchor)
            .chain(pin.replayed.as_deref().and_then(resolve))
            .any(|commit| match (&pinned_entry, &entry_at(commit, &rel)) {
                (None, None) => true,
                (Some((pm, po, _)), Some((am, ao, _))) => pm == am && po == ao,
                _ => false,
            });
        if is_known {
            continue;
        }
        let disk = DiskSide::capture_at(ws_path, Path::new(&rel)).ok();
        if disk
            .as_ref()
            .is_some_and(|d| disk_matches_tree_entry(d, pinned_entry.as_ref()))
        {
            continue;
        }
        let disk_is_merged = disk
            .as_ref()
            .is_some_and(|d| disk_matches_tree_entry(d, entry_at(after, &rel).as_ref()));
        lost.push((rel, pinned_entry.is_some(), disk_is_merged));
    }
    if lost.is_empty() {
        eprintln!(
            "  Nothing pinned at {} is missing from '{ws_name}' now (it held the replay's own output).",
            pin.ref_name
        );
        return;
    }
    eprintln!();
    eprintln!(
        "  WARNING: {} path(s) pinned at {} are not in '{ws_name}' as pinned (edits made after the interruption):",
        lost.len(),
        pin.ref_name
    );
    let ws_quoted = shell_quote_path(ws_path);
    for (rel, in_pin, disk_is_merged) in lost {
        let quoted = shell_quote_path(Path::new(&rel));
        eprintln!("    {rel}");
        if !in_pin {
            eprintln!("      yours: deleted");
            eprintln!("      restore yours: maw exec {ws_name} -- rm -f -- {quoted}");
        } else if ws_name == "default" {
            // `--restore-file` refuses to overwrite an uncommitted change;
            // the one on disk now is the replay's, and the user asked for
            // the pinned version instead.
            let force = if disk_is_merged { "" } else { "--force " };
            eprintln!(
                "      restore yours: maw ws recover --ref {} {force}--restore-file {quoted}",
                pin.ref_name
            );
        } else {
            eprintln!(
                "      inspect yours: git -C {ws_quoted} show {}:{quoted}",
                pin.oid
            );
        }
    }
}

/// After a failed dirty-trunk replay with no in-memory capture to repair
/// from (bn-7xuvm, the resumed update): name every path of the snapshot that
/// is not on disk as snapshotted, with a command that restores it and works
/// as printed. `snapshot_oid` is a commit whose first parent is the anchor
/// and whose tree is the anchor plus the user's edits; `recovery_ref`, when
/// set, pins the same tree.
pub fn report_unreplayed_snapshot(
    ws_path: &Path,
    ws_name: &str,
    snapshot_oid: &str,
    recovery_ref: Option<&str>,
) {
    use super::working_copy::blocking_parent_at;

    let Ok(repo) = maw_git::GixRepo::open(ws_path) else {
        return;
    };
    let Ok(snap) = repo.rev_parse(snapshot_oid) else {
        return;
    };
    let Ok(commit) = repo.read_commit(snap) else {
        return;
    };
    let base_tree = commit
        .parents
        .first()
        .and_then(|p| repo.read_commit(*p).ok())
        .map(|c| c.tree_oid);
    let Ok(changes) = repo.diff_trees(base_tree, commit.tree_oid) else {
        return;
    };
    let head = repo.rev_parse("HEAD").ok();
    let mut lost = Vec::new();
    for change in changes {
        let rel = change.path;
        let pinned = repo.read_blob_at_path(snap, &rel).ok().flatten();
        let disk = DiskSide::capture_at(ws_path, Path::new(&rel)).ok();
        if disk
            .as_ref()
            .is_some_and(|d| disk_matches_tree_entry(d, pinned.as_ref()))
        {
            continue;
        }
        // A swap must be restored as a unit. A blob diff calls file p ->
        // directory p/ a deletion plus additions; printing rm p followed
        // by restores of p/x makes the latter refuse the now-dirty parent.
        // Likewise, children deleted to make room for file p are not
        // independent deletions to run after restoring p.
        let rel = [
            Some(PathBuf::from(&rel)),
            blocking_parent_at(&repo, snapshot_oid, Path::new(&rel)),
            blocking_parent_at(&repo, "HEAD", Path::new(&rel)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|p| p.components().count())
        .expect("the changed path is present")
        .to_string_lossy()
        .into_owned();
        let in_snapshot = repo.find_entry_at_path(snap, &rel).ok().flatten().is_some();
        let disk = DiskSide::capture_at(ws_path, Path::new(&rel)).ok();
        let committed = head.and_then(|h| repo.read_blob_at_path(h, &rel).ok().flatten());
        let disk_is_committed = disk
            .as_ref()
            .is_some_and(|d| disk_matches_tree_entry(d, committed.as_ref()));
        lost.push((rel, in_snapshot, disk_is_committed));
    }
    lost.sort_by(|a, b| a.0.cmp(&b.0));
    lost.dedup_by(|a, b| a.0 == b.0);
    let roots: Vec<_> = lost.iter().map(|(rel, _, _)| PathBuf::from(rel)).collect();
    lost.retain(|(rel, _, _)| {
        !roots
            .iter()
            .any(|root| root != Path::new(rel) && Path::new(rel).starts_with(root))
    });
    if lost.is_empty() {
        return;
    }
    eprintln!();
    eprintln!(
        "  WARNING: {} uncommitted path(s) of '{ws_name}' were not replayed; the version on disk is not yours:",
        lost.len()
    );
    let ws_quoted = shell_quote_path(ws_path);
    for (rel, in_snapshot, disk_is_committed) in lost {
        let quoted = shell_quote_path(Path::new(&rel));
        eprintln!("    {rel}");
        if !in_snapshot {
            eprintln!("      yours: deleted");
            eprintln!("      restore yours: maw exec {ws_name} -- rm -f -- {quoted}");
        } else if let (Some(r), "default") = (recovery_ref, ws_name) {
            // `--restore-file` refuses to overwrite an uncommitted change
            // unless forced; a dirty entry here is a partial replay.
            let force = if disk_is_committed { "" } else { "--force " };
            eprintln!(
                "      restore yours: maw ws recover --ref {r} {force}--restore-file {quoted}"
            );
        } else {
            // `--restore-file` only targets the default workspace. This
            // writes the worktree only (nothing is staged).
            eprintln!(
                "      restore yours: git -C {ws_quoted} --literal-pathspecs restore --source={snapshot_oid} --worktree -- {quoted}"
            );
        }
    }
}

/// Print the dirty-replay type conflicts (bn-2ygs0): a symlink vs a file (or
/// a deletion), or two different symlink targets. They have no conflict
/// markers, so name both sides of each path and give the exact command that
/// puts the user's side back from the pinned recovery snapshot.
pub fn report_replay_type_conflicts(
    conflicts: &[&super::working_copy::WorkingCopyConflict],
    ws_name: &str,
    source_label: &str,
    ws_path: &Path,
    recovery_ref: Option<&str>,
    snapshot_oid: &str,
    keep_hint: &str,
) {
    use super::working_copy::{EntryKind, KeptSide};

    let snapshot_name = recovery_ref.unwrap_or(snapshot_oid);
    // bn-1eg2u: one restore command per file <-> directory group, printed
    // at its first member.
    let mut restored_groups: Vec<String> = Vec::new();
    eprintln!();
    eprintln!(
        "  WARNING: {} path(s) in '{ws_name}' have a type conflict (symlink vs file, file vs directory, or two symlink targets).",
        conflicts.len()
    );
    eprintln!(
        "  What happened: '{source_label}' and your uncommitted edits in '{ws_name}' changed"
    );
    eprintln!("  each path in ways that cannot be combined into one entry, so no conflict");
    eprintln!("  markers were written. Nothing is lost: your version is in the recovery");
    eprintln!("  snapshot {snapshot_name}.");
    eprintln!();
    for c in conflicts {
        let Some(tc) = &c.type_conflict else {
            continue;
        };
        let quoted = shell_quote_path(Path::new(&c.path));
        eprintln!("    {}", c.path);
        eprintln!("      merged ({source_label}): {}", tc.merged);
        eprintln!("      yours (uncommitted): {}", tc.local);
        if c.conflict_type == "directory_change" {
            // bn-3jqfk: a directory, or a file where a parent directory
            // would go, is in the way of one side; neither `--restore-file`
            // nor a single `rm` can swap them, so point at the user's copy.
            eprintln!("      on disk now: the merged version");
            // bn-1eg2u: `--restore-file` restores a whole directory and
            // replaces a committed file or directory in its way, so the
            // group's top-most path puts every one of its paths back.
            if let (Some(r), "default") = (recovery_ref, ws_name) {
                let root = directory_conflict_group_root(c, conflicts);
                if restored_groups.contains(&root) {
                    eprintln!("      restore yours: the command above (it restores all of {root})");
                } else {
                    eprintln!(
                        "      restore yours: maw ws recover --ref {r} --restore-file {}",
                        shell_quote_path(Path::new(&root))
                    );
                    restored_groups.push(root);
                }
                continue;
            }
            match (&tc.local, recovery_ref) {
                (EntryKind::Deleted | EntryKind::Directory | EntryKind::ReplacedBy { .. }, _) => {}
                (_, Some(r)) => {
                    eprintln!("      inspect yours: maw ws recover --ref {r} --show {quoted}");
                }
                (_, None) => eprintln!(
                    "      inspect yours: git -C {} show {snapshot_oid}:{quoted}",
                    shell_quote_path(ws_path)
                ),
            }
            continue;
        }
        match tc.kept {
            KeptSide::Merged => {
                eprintln!("      on disk now: the merged version");
                if tc.local == EntryKind::Deleted {
                    eprintln!("      restore yours: maw exec {ws_name} -- rm -f -- {quoted}");
                } else if let (Some(r), "default") = (recovery_ref, ws_name) {
                    eprintln!(
                        "      restore yours: maw ws recover --ref {r} --restore-file {quoted}"
                    );
                } else {
                    // `--restore-file` only targets the default workspace.
                    eprintln!(
                        "      inspect yours: git -C {} show {snapshot_oid}:{quoted}",
                        shell_quote_path(ws_path)
                    );
                }
            }
            KeptSide::Local => {
                eprintln!("      on disk now: your version (the merge deleted this path)");
                eprintln!(
                    "      take the merge's deletion: maw exec {ws_name} -- rm -f -- {quoted}"
                );
            }
        }
    }
    eprintln!();
    eprintln!("  {keep_hint}");
}

/// The top-most path of the file <-> directory group `conflict` belongs to
/// (bn-1eg2u): the highest `directory_change` path at or above it, or the
/// merged file or symlink that replaced one of their parent directories.
/// Restoring the user's side of that one path from the snapshot restores the
/// whole group, including the user's untouched and untracked files in it.
fn directory_conflict_group_root(
    conflict: &super::working_copy::WorkingCopyConflict,
    conflicts: &[&super::working_copy::WorkingCopyConflict],
) -> String {
    use super::working_copy::EntryKind;

    let depth = |p: &str| p.split('/').filter(|c| !c.is_empty()).count();
    let at_or_above = |above: &str| {
        conflict.path == above
            || conflict
                .path
                .strip_prefix(above)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    let mut root = conflict.path.clone();
    for other in conflicts
        .iter()
        .filter(|o| o.conflict_type == "directory_change" && at_or_above(&o.path))
    {
        let mut candidates = vec![other.path.clone()];
        if let Some(tc) = &other.type_conflict
            && let EntryKind::ReplacedBy { path, .. } = &tc.merged
        {
            candidates.push(path.clone());
        }
        for candidate in candidates {
            if depth(&candidate) < depth(&root) {
                root = candidate;
            }
        }
    }
    root
}

/// bn-13aze: report the paths a checkout kept in place instead of the
/// merged entry, because they held content that exists nowhere else, while
/// the merged entry is committed in `target`:
///
/// - a directory where the merged tree has a file or symlink (it held
///   ignored or uncaptured untracked content, or was empty);
/// - a file or symlink (ignored, or untracked and not captured) where the
///   merged tree has a directory.
///
/// Each is a `directory_change` conflict: the user's entry is on disk, the
/// merged one is not. The printed commands work as written: one shows the
/// merged entry, one puts it in place and refuses (changing nothing) while
/// the user's entry is still there.
///
/// With `base`, a path whose entry the merge did not change (`base` and
/// `target` agree) is the user's own uncommitted change, kept like any
/// other, and not reported.
pub fn report_kept_paths(
    ws_path: &Path,
    ws_name: &str,
    source_label: &str,
    kept: &[PathBuf],
    base: Option<&str>,
    target: &str,
) -> Vec<PathBuf> {
    if kept.is_empty() {
        return Vec::new();
    }
    let Ok(repo) = maw_git::GixRepo::open(ws_path) else {
        return Vec::new();
    };
    let Ok(target_oid) = repo.rev_parse(target) else {
        return Vec::new();
    };
    let base_oid = base.and_then(|b| repo.rev_parse(b).ok());
    let mut reported: Vec<(PathBuf, Option<maw_git::EntryMode>)> = Vec::new();
    for path in kept {
        let Some(rel) = path.to_str().map(|p| p.replace('\\', "/")) else {
            reported.push((path.clone(), None));
            continue;
        };
        let merged = repo.find_entry_at_path(target_oid, &rel).ok().flatten();
        if let Some(base_oid) = base_oid
            && repo.find_entry_at_path(base_oid, &rel).ok().flatten() == merged
        {
            continue;
        }
        reported.push((path.clone(), merged.map(|(mode, _)| mode)));
    }
    if reported.is_empty() {
        return Vec::new();
    }
    let ws_quoted = shell_quote_path(ws_path);
    eprintln!();
    eprintln!(
        "  WARNING: {} path(s) in '{ws_name}' have a directory_change conflict: the merged \
         version is a file where you have a directory, or a directory where you have a file, \
         and yours holds ignored or untracked content (or is empty) that exists nowhere else.",
        reported.len()
    );
    eprintln!("  Your version was kept; the merged one was NOT written. Nothing is lost:");
    eprintln!("  the merged version is committed in {target_oid}.");
    eprintln!();
    for (path, mode) in &reported {
        let quoted = shell_quote_path(path);
        let abs = shell_quote_path(&ws_path.join(path));
        let spec = shell_quote_path(Path::new(&format!("{target_oid}:{}", path.display())));
        let disk = match std::fs::symlink_metadata(ws_path.join(path)) {
            Ok(m) if m.file_type().is_symlink() => "symlink",
            Ok(m) if m.is_dir() => "directory",
            Ok(_) => "file",
            Err(_) => "absent",
        };
        // bn-k8848: the merged entry carries git's skip-worktree bit while it
        // is kept; git refuses the path without `--ignore-skip-worktree-bits`.
        let restore = format!(
            "git --literal-pathspecs -C {ws_quoted} restore --ignore-skip-worktree-bits --source={target_oid} --worktree -- {quoted}"
        );
        eprintln!("    {}", path.display());
        if *mode == Some(maw_git::EntryMode::Tree) {
            eprintln!("      merged ({source_label}): directory");
            eprintln!("      yours (on disk now): {disk}");
            eprintln!(
                "      list the merged files: git --literal-pathspecs -C {ws_quoted} ls-tree -r --name-only {target_oid} -- {quoted}"
            );
            eprintln!(
                "      take the merged version (move yours aside first): mkdir -- {abs} && {restore}"
            );
        } else {
            let kind = match mode {
                Some(maw_git::EntryMode::Link) => "symlink",
                Some(maw_git::EntryMode::BlobExecutable) => "executable file",
                _ => "file",
            };
            eprintln!("      merged ({source_label}): {kind}");
            eprintln!("      yours (on disk now): {disk}");
            eprintln!("      print the merged {kind}: git -C {ws_quoted} show {spec}");
            eprintln!(
                "      take the merged version (move yours aside first): test ! -e {abs} && test ! -L {abs} && {restore}"
            );
        }
    }
    eprintln!();
    eprintln!("  The take command refuses, changing nothing, while your version is in the way.");
    // bn-k8848: the conflict is recorded, so `maw ws status`, `ws list` and
    // `ws resolve --list` show it until it is resolved, and no capture of
    // this workspace reads your entry as a deletion of the merged one.
    eprintln!(
        "  Until then the merged version stays as committed. To keep yours and delete the \
         merged version in the next merge of '{ws_name}' instead:"
    );
    let all: Vec<String> = reported.iter().map(|(p, _)| shell_quote_path(p)).collect();
    eprintln!(
        "    maw ws resolve {ws_name} --accept-current -- {}",
        all.join(" ")
    );
    reported.into_iter().map(|(p, _)| p).collect()
}

/// Printed under every [`safe_switch_command`]: git still removes an EMPTY
/// directory in the way (bn-13aze).
pub const SAFE_SWITCH_NOTE: &str = "(git refuses to overwrite untracked or ignored files in the way; it \
     still removes an EMPTY directory there, so move one you want to keep aside first)";

/// bn-13aze: the manual "check this workspace out at `target`" command maw
/// prints when its own checkout failed. `git checkout <x>` (and `git switch`)
/// silently overwrite IGNORED files in the way by default, so a directory
/// maw kept for its ignored content (or an ignored file it kept) would be
/// destroyed; `--no-overwrite-ignore` makes git refuse instead, and git
/// refuses untracked files in the way and local changes it would lose anyway.
pub fn safe_switch_command(ws_path: &Path, target: &str, detach: bool) -> String {
    let detach = if detach { "--detach " } else { "" };
    format!(
        "git -C {} switch {detach}--no-overwrite-ignore {}",
        shell_quote_path(ws_path),
        shell_quote_path(Path::new(target))
    )
}

/// Last-resort force checkout when snapshot/replay fails.
///
/// This is the nuclear option — it destroys any uncommitted changes.
/// Only used when the snapshot-based path itself has errored.
///
/// `captured`: the untracked paths the caller pinned (bn-13aze): a directory
/// in the merged tree's way that holds only those (and committed files) is
/// replaced; one holding ignored content or other untracked files, or an
/// empty directory, is kept and returned.
fn force_checkout_fallback(
    ws_path: &Path,
    ws_name: &str,
    branch: &str,
    text_mode: bool,
    captured: &[PathBuf],
) -> Vec<PathBuf> {
    // Native: checkout_to_branch = checkout_tree + set_head_to_branch (atomic,
    // with reflog). Previously used checkout_tree + raw HEAD file write; now
    // uses the unified primitive so HEAD is written atomically with a reflog
    // entry. (bn-8flz)
    let try_fallback = || -> Result<Vec<PathBuf>> {
        let repo = maw_git::GixRepo::open(ws_path)
            .with_context(|| format!("failed to open workspace repo at {}", ws_path.display()))?;
        let commit = repo
            .rev_parse(branch)
            .with_context(|| format!("rev-parse '{branch}' failed"))?;
        let report = repo
            .checkout_to_branch_captured(commit, ws_path, branch, captured)
            .with_context(|| format!("checkout_to_branch '{branch}' failed"))?;
        Ok(report.kept())
    };

    match try_fallback() {
        Ok(kept) => {
            if text_mode {
                println!("  Workspace '{ws_name}' updated via force checkout fallback.");
            }
            kept
        }
        Err(e) => {
            eprintln!(
                "  WARNING: Fallback checkout also failed: {e:#}\n  \
                 The merge COMMIT succeeded (refs are updated), but workspace '{}' \
                 working copy could not be checked out.\n  \
                 To fix: {}\n  \
                 {SAFE_SWITCH_NOTE}",
                ws_name,
                safe_switch_command(ws_path, branch, false),
            );
            Vec::new()
        }
    }
}

// ---------------------------------------------------------------------------
// bn-1xmk: durable trunk-snapshot + honest replay helpers
// ---------------------------------------------------------------------------

/// One trunk path's uncommitted entry, captured in memory before the merge
/// touches the tree: a regular file (bytes + mode), a symlink (its link
/// text), or [`DiskSide::Absent`] for a path the user deleted (or replaced
/// with a directory, whose files are captured as their own paths).
///
/// bn-3jqfk: captured with `symlink_metadata`, never through a symlink — a
/// dirty symlink used to be recorded as its target's contents (and a dangling
/// one as a deletion), so the fallback recovery pin and the fidelity repair
/// replaced the user's link with a regular file.
type PreMergeDirty = Vec<(PathBuf, DiskSide)>;

/// Capture the trunk's uncommitted entries in memory (see [`PreMergeDirty`]).
/// Read against the *current* HEAD, which the caller has already anchored at
/// the workspace's base epoch, so this is the true set of user edits relative
/// to that base. A path that cannot be read is skipped (never recorded as a
/// deletion) rather than aborting the merge (the COMMIT has already
/// succeeded).
///
/// bn-1dlkd: returns, next to the capture, why it is INCOMPLETE (`Some`):
/// the status could not be read (an empty capture then means "unknown", not
/// "clean") or some dirty path could not be read. A caller that would
/// overwrite the worktree on the strength of this capture alone must refuse
/// when it is incomplete.
fn capture_pre_merge_dirty(ws_path: &Path) -> (PreMergeDirty, Option<String>) {
    if let Err(e) = maw::fp!("FP_UPDATE_DEFAULT_CAPTURE") {
        return (Vec::new(), Some(format!("{e:#}")));
    }
    let repo = match maw_git::GixRepo::open(ws_path) {
        Ok(repo) => repo,
        Err(e) => return (Vec::new(), Some(format!("cannot open the worktree: {e}"))),
    };
    let entries = match repo.status_head_to_worktree() {
        Ok(entries) => entries,
        Err(e) => return (Vec::new(), Some(format!("cannot read its status: {e}"))),
    };
    let mut incomplete: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for entry in entries {
        let rel = PathBuf::from(&entry.path);
        // Never treat admin/git trees as recoverable user content.
        if rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .is_some_and(|first| matches!(first, ".maw" | "repo.git" | ".manifold" | ".git"))
        {
            continue;
        }
        match DiskSide::capture_at(ws_path, &rel) {
            Ok(entry) => out.push((rel, entry)),
            Err(e) => {
                tracing::warn!(
                    "bn-1xmk: could not capture uncommitted '{}' before merge: {e:#}",
                    rel.display()
                );
                incomplete.push(format!("cannot read '{}': {e:#}", rel.display()));
            }
        }
    }
    let incomplete = (!incomplete.is_empty()).then(|| incomplete.join("; "));
    (out, incomplete)
}

/// bn-1dlkd: refuse to overwrite a target worktree whose uncommitted state
/// was not completely captured and pinned. Nothing on disk is touched; the
/// merge journal (and any checkout intent) stays, so `maw ws merge --recover`
/// finishes the update once the cause is fixed. Prints the actionable
/// explanation and returns the error the caller propagates (non-zero exit).
fn refuse_uncaptured_checkout(
    ws_path: &Path,
    ws_name: &str,
    branch: &str,
    epoch_after: &str,
    why: &str,
) -> anyhow::Error {
    let short = &epoch_after[..epoch_after.len().min(12)];
    let ws = shell_quote_path(ws_path);
    eprintln!();
    eprintln!("  ERROR: '{ws_name}' was NOT updated to the merged commit: its uncommitted");
    eprintln!("  edits could not be completely captured, and maw never overwrites a");
    eprintln!("  worktree whose edits it has not preserved.");
    eprintln!("  Cause: {why}");
    eprintln!();
    eprintln!("  The merge COMMIT succeeded: '{branch}' is at {short}. Every file in");
    eprintln!(
        "  {} is exactly as maw found it (HEAD is detached; nothing",
        ws_path.display()
    );
    eprintln!("  was checked out, reset or cleaned).");
    eprintln!();
    eprintln!("  To finish the update:");
    eprintln!("    1. fix what maw could not read (e.g. a tracked directory replaced by a");
    eprintln!("       symlink or special file), or set your edits aside:");
    eprintln!("         git -C {ws} stash push -u");
    eprintln!("    2. maw ws merge --recover");
    eprintln!("    3. (if you stashed) git -C {ws} stash pop");
    anyhow::anyhow!(
        "target workspace '{ws_name}' was not updated to {short} (uncommitted edits not \
         completely captured: {why}); the merge journal is kept — run `maw ws merge --recover`"
    )
}

/// Pin a durable recovery ref pointing at an existing commit/stash OID under
/// `refs/manifold/recovery/<ws>/<ts>` so `maw ws recover` surfaces it as a
/// pinned row. Returns the ref name on success. Best-effort: logs and returns
/// `None` on failure.
pub fn pin_recovery_ref_from_oid(repo_root: &Path, ws_name: &str, oid: &str) -> Option<String> {
    let git_oid = match GitOid::new(oid) {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("bn-1xmk: invalid snapshot OID '{oid}' for recovery pin: {e}");
            return None;
        }
    };
    let ref_name = super::capture::recovery_ref(ws_name, &super::now_timestamp_iso8601_precise());
    match maw_core::refs::write_ref(repo_root, &ref_name, &git_oid) {
        Ok(()) => {
            tracing::info!(ref_name = %ref_name, oid = %oid, "bn-1xmk: pinned durable trunk recovery ref");
            Some(ref_name)
        }
        Err(e) => {
            tracing::warn!("bn-1xmk: failed to pin durable recovery ref '{ref_name}': {e}");
            None
        }
    }
}

/// Commit message of the bn-1xmk in-memory pre-merge snapshot built by
/// [`pin_pre_merge_recovery_ref`].
///
/// Shared with `recover.rs`, which uses it to recognize a pinned commit as a
/// dirty-state snapshot (single parent, unlike a `git stash create` merge
/// commit) when counting the files a pinned row preserves (bn-2nhl).
pub(super) const PRE_MERGE_SNAPSHOT_MESSAGE: &str =
    "bn-1xmk: pre-merge trunk snapshot (in-memory recovery)";

/// Pin a durable recovery ref built from in-memory pre-merge content, for the
/// case where `snapshot_working_copy` could not produce a stash commit (item a).
/// Applies the user's dirty blobs onto the anchor-epoch tree and commits it, so
/// the edits are recoverable even when `git stash create` refused. Best-effort:
/// returns `None` on any failure.
fn pin_pre_merge_recovery_ref(
    repo_root: &Path,
    ws_name: &str,
    anchor_epoch: &str,
    pre_merge_dirty: &[(PathBuf, DiskSide)],
) -> Option<String> {
    if pre_merge_dirty.is_empty() {
        return None;
    }
    let repo = maw_git::GixRepo::open(repo_root).ok()?;
    let base_tree = repo
        .rev_parse(anchor_epoch)
        .ok()
        .and_then(|c| repo.read_commit(c).ok())
        .map(|c| c.tree_oid)?;

    // Removals first: a file the user replaced with a directory (or a
    // directory replaced with a file) must be out of the way before the new
    // entries go in. (bn-3jqfk)
    let mut removals: Vec<maw_git::TreeEdit> = Vec::new();
    let mut edits: Vec<maw_git::TreeEdit> = Vec::new();
    for (path, entry) in pre_merge_dirty {
        let path_str = path.to_string_lossy().replace('\\', "/");
        // bn-3jqfk: a symlink is pinned as a symlink (mode 120000, blob = the
        // link text), a file keeps its executable bit.
        let (mode, blob) = match entry {
            DiskSide::Absent => {
                removals.push(maw_git::TreeEdit::Remove { path: path_str });
                continue;
            }
            DiskSide::Symlink(target) => (
                maw_git::EntryMode::Link,
                repo.write_blob(&symlink_target_bytes(target)),
            ),
            DiskSide::File { bytes, mode } => (
                if mode & 0o111 == 0 {
                    maw_git::EntryMode::Blob
                } else {
                    maw_git::EntryMode::BlobExecutable
                },
                repo.write_blob(bytes),
            ),
        };
        // bn-1dlkd: a blob that cannot be written makes the pin incomplete;
        // report failure rather than pin a snapshot missing that edit.
        let oid = blob.ok()?;
        edits.push(maw_git::TreeEdit::Upsert {
            path: path_str,
            mode,
            oid,
        });
    }
    removals.append(&mut edits);
    let edits = removals;
    if edits.is_empty() {
        return None;
    }
    let tree = repo.edit_tree(base_tree, &edits).ok()?;
    let anchor_oid = repo.rev_parse(anchor_epoch).ok()?;
    let commit = repo
        .create_commit(tree, &[anchor_oid], PRE_MERGE_SNAPSHOT_MESSAGE, None)
        .ok()?;
    pin_recovery_ref_from_oid(repo_root, ws_name, &commit.to_string())
}

/// A symlink's target as the raw bytes git stores for it.
#[cfg(unix)]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().replace('\\', "/").into_bytes()
}

/// Describe a captured pre-merge entry for a report (bn-3jqfk).
fn describe_pre_merge_entry(entry: &DiskSide) -> String {
    match entry {
        DiskSide::Absent => "deleted".to_owned(),
        DiskSide::Symlink(target) => format!("symlink -> {}", target.display()),
        DiskSide::File { mode, .. } if mode & 0o111 != 0 => "executable regular file".to_owned(),
        DiskSide::File { .. } => "regular file".to_owned(),
    }
}

/// Filter-aware equality check for [`verify_trunk_replay_fidelity`] (bn-1ero).
///
/// `pre_bytes` is captured straight off disk *before* the merge touches the
/// tree, so for an LFS-tracked path it holds the smudged real content (the
/// same bytes `checkout_tree`'s smudge post-pass would have put there).
/// `final_bytes` is read straight off disk *after* replay, which writes
/// committed blob content more or less verbatim for paths the merge left
/// unchanged (see `working_copy.rs`'s replay paths) — for an LFS path that is
/// the **pointer text**, not the smudged content, even though nothing was
/// actually lost. Comparing those two forms byte-for-byte made the bn-1xmk
/// warning fire on essentially every dirty LFS-tracked trunk file.
///
/// Normalize both sides through the same clean filter `write_blob_with_path`
/// uses (real content -> pointer blob for `filter=lfs` paths, identity
/// otherwise — see `lfs_clean.rs`) and compare the resulting blob OIDs
/// instead of raw bytes. Real content and its own pointer stand-in normalize
/// to the same OID, so this only reports equal when the underlying content
/// truly is the same; a genuine edit (different content, different hash)
/// still normalizes to a different OID and is still caught. Absence vs.
/// presence is always a mismatch, and non-LFS content is unaffected (the
/// clean filter is a no-op there, so this reduces to the previous raw-byte
/// comparison).
fn trunk_replay_content_matches(
    repo: &maw_git::GixRepo,
    path: &Path,
    pre_bytes: Option<&[u8]>,
    final_bytes: Option<&[u8]>,
) -> bool {
    match (pre_bytes, final_bytes) {
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
        (Some(a), Some(b)) if a == b => true,
        (Some(a), Some(b)) => {
            let path_str = path.to_string_lossy().replace('\\', "/");
            match (
                repo.write_blob_with_path(a, &path_str),
                repo.write_blob_with_path(b, &path_str),
            ) {
                (Ok(oid_a), Ok(oid_b)) => oid_a == oid_b,
                // Couldn't normalize either side — fall back to the raw
                // comparison result we already know is false, rather than
                // silently treating a write failure as a match.
                _ => false,
            }
        }
    }
}

/// Whether the merge changed `path` itself, so the dirty replay (not the
/// fidelity repair) owns the user's pre-merge `entry` there: its committed
/// bytes changed, it turned from a symlink into a file or back (bn-2ygs0),
/// the merged tree has a directory there or a file where one of its parent
/// directories would go and the merge changed that obstacle (bn-3jqfk,
/// bn-ihi4h), or the merge flipped only the executable bit of a file the
/// user replaced with a symlink (bn-ihi4h: a type conflict).
fn merge_changed_path(
    repo: &maw_git::GixRepo,
    anchor_epoch: &str,
    epoch_after: &str,
    path: &Path,
    entry: &DiskSide,
) -> bool {
    let committed_anchor = repo.read_file_at_commit(anchor_epoch, path).ok().flatten();
    let committed_after = repo.read_file_at_commit(epoch_after, path).ok().flatten();
    committed_anchor != committed_after
        || super::working_copy::is_symlink_at(repo, anchor_epoch, path)
            != super::working_copy::is_symlink_at(repo, epoch_after, path)
        || super::working_copy::is_changed_collision_at(repo, anchor_epoch, epoch_after, path)
            != Some(false)
        || (matches!(entry, DiskSide::Symlink(_))
            && super::working_copy::file_mode_changed(repo, anchor_epoch, epoch_after, path))
}

/// Whether `path` belongs to a file <-> directory collision group of the dirty
/// trunk (bn-1dlkd): some uncommitted entry at, above or below `path` is a
/// file or symlink where the merged tree has a directory (or a file where one
/// of its parents would go) that the merge changed (bn-ihi4h: an obstacle the
/// merge left alone is the user's own swap, replayed in place). The replay leaves the whole group on the merged
/// side and reports it (bn-3jqfk `directory_change`); e.g. after
/// `rm -r d && ln -s x d` the deletion of `d/inner.txt` is part of the
/// symlink's change. Repairing only the deletion from memory would leave an
/// empty `d/` that is neither side, and contradict the report.
fn in_directory_collision_group(
    repo: &maw_git::GixRepo,
    anchor_epoch: &str,
    epoch_after: &str,
    path: &Path,
    pre_merge_dirty: &[(PathBuf, DiskSide)],
) -> bool {
    pre_merge_dirty.iter().any(|(other, entry)| {
        *entry != DiskSide::Absent
            && (path.starts_with(other) || other.starts_with(path))
            && super::working_copy::is_changed_collision_at(repo, anchor_epoch, epoch_after, other)
                != Some(false)
    })
}

/// Post-replay fidelity check: every pre-merge-dirty trunk path whose committed
/// content the merge did NOT change must end up with exactly the user's
/// uncommitted bytes on disk. Any raw-byte mismatch is repaired from the
/// authoritative in-memory content; whether that also prints a loud,
/// actionable WARNING depends on whether the mismatch is a genuine one or
/// "only" an LFS pointer/real-content representation difference (bn-1ero —
/// see `trunk_replay_content_matches`). This is the guard that turns the
/// events-journal silent-clobber class into an impossible-to-miss, self-healing
/// event (bn-1xmk).
#[expect(
    clippy::too_many_lines,
    reason = "one pass per path: compare, pin, repair, report"
)]
fn verify_trunk_replay_fidelity(
    ws_path: &Path,
    repo_root: &Path,
    ws_name: &str,
    pre_merge_dirty: &[(PathBuf, DiskSide)],
    anchor_epoch: &str,
    epoch_after: &str,
    recovery_ref: Option<&str>,
) {
    let Ok(repo) = maw_git::GixRepo::open(ws_path) else {
        return;
    };
    // Deletions first (bn-ihi4h): an untouched file <-> directory swap is a
    // deletion plus an entry at or under the same path, and the entry can be
    // put back only once the old one is gone.
    let ordered = pre_merge_dirty
        .iter()
        .filter(|(_, e)| *e == DiskSide::Absent)
        .chain(
            pre_merge_dirty
                .iter()
                .filter(|(_, e)| *e != DiskSide::Absent),
        );
    for (path, pre_entry) in ordered {
        // Only files the merge left committed-unchanged are unambiguously owned
        // by the user's uncommitted edits. If the merge changed the committed
        // content, the driver-aware 3-way replay owns the outcome.
        if merge_changed_path(&repo, anchor_epoch, epoch_after, path, pre_entry)
            || in_directory_collision_group(&repo, anchor_epoch, epoch_after, path, pre_merge_dirty)
        {
            continue;
        }

        let full = ws_path.join(path);
        // bn-3jqfk: compare whole entries without following a symlink (a
        // symlink is its link text, not its target's bytes).
        let final_entry = match DiskSide::capture_at(ws_path, path) {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!(
                    "bn-1xmk: could not read '{}' after replay: {e:#}",
                    path.display()
                );
                continue;
            }
        };
        if *pre_entry == final_entry {
            continue;
        }
        let (pre_bytes, final_bytes) = match (pre_entry, &final_entry) {
            (DiskSide::File { bytes: a, mode }, DiskSide::File { bytes: b, .. }) => {
                if a == b {
                    // Only the mode differs. The replay's exec-bit
                    // reconciliation (bn-3fcbu) normally settled it, but the
                    // snapshot-failed fallback has no replay: settle it here
                    // from the in-memory capture (bn-2nnuz).
                    settle_fidelity_exec_bit(
                        &repo,
                        ws_path,
                        path,
                        *mode,
                        anchor_epoch,
                        epoch_after,
                    );
                    continue;
                }
                (Some(a.as_slice()), Some(b.as_slice()))
            }
            _ => (None, None),
        };

        // bn-1ero: the raw bytes differ, but for an LFS-tracked path that can
        // simply be a representation mismatch — replay may have written the
        // committed pointer blob verbatim for a path the merge left
        // untouched (see `working_copy.rs`'s replay paths), while
        // `pre_bytes` holds the smudged real content the user actually had
        // on disk. `trunk_replay_content_matches` normalizes both sides
        // through the same clean filter `write_blob_with_path` uses and
        // compares the resulting OIDs, so it reports true only when the
        // underlying content truly is the same. Only file-vs-file can match.
        let logically_equal = pre_bytes.is_some()
            && trunk_replay_content_matches(&repo, path, pre_bytes, final_bytes);

        // bn-1v7b5: what the repair replaces may be a write another program
        // made during the update. Pin it unless a commit already holds it.
        let replaced_pin =
            if logically_equal || entry_is_committed(&repo, epoch_after, path, &final_entry) {
                None
            } else {
                pin_pre_merge_recovery_ref(
                    repo_root,
                    ws_name,
                    epoch_after,
                    &[(path.clone(), final_entry.clone())],
                )
            };

        // Repair from the authoritative in-memory content either way: even a
        // "logically equal" mismatch means the worktree ended up holding the
        // wrong *form* (pointer text instead of the real content the user
        // had), and every other maw materialization path promises real
        // content on disk for a resolvable LFS object. Only the ALARM below
        // is conditional on this being a genuine, unexplained mismatch.
        // A file-over-file repair keeps the on-disk mode; anything else
        // (a symlink, a deletion, a type change) replaces the entry without
        // following a link (bn-3jqfk).
        let repaired = match (pre_entry, &final_entry) {
            (DiskSide::File { bytes, mode }, DiskSide::File { .. }) => {
                let ok = std::fs::write(&full, bytes).is_ok();
                // bn-2nnuz: the on-disk mode is whatever the checkout (or
                // replay) left, not the user's: settle the exec bit too.
                settle_fidelity_exec_bit(&repo, ws_path, path, *mode, anchor_epoch, epoch_after);
                ok
            }
            _ => super::working_copy::write_worktree_entry(ws_path, path, pre_entry)
                .inspect_err(|e| {
                    tracing::warn!("bn-1xmk: repair of '{}' failed: {e:#}", path.display());
                })
                .is_ok(),
        };

        if logically_equal {
            // Same underlying content, just needed to be re-materialized in
            // its real-content form — not a data-loss event, so no alarm.
            continue;
        }

        eprintln!();
        eprintln!(
            "  WARNING (bn-1xmk): replay did not reproduce your uncommitted edits to '{}'.",
            path.display()
        );
        if repaired {
            eprintln!("  Your version was restored from the in-memory pre-merge snapshot.");
        } else {
            eprintln!("  Automatic repair FAILED — recover it manually (see below).");
        }
        if let Some(pin) = &replaced_pin {
            eprintln!(
                "  What it replaced (possibly written by another program during the merge) is \
                 pinned at {pin}\n    \
                 maw ws recover --ref {pin} --show {}",
                shell_quote_path(path)
            );
        }
        match recovery_ref {
            Some(r) => {
                eprintln!("  Recovery ref: {r}");
                eprintln!("  Inspect:  maw ws recover {ws_name}");
                eprintln!(
                    "  Restore:  maw ws recover --ref {r} --restore-file {}",
                    shell_quote_path(path)
                );
                if repaired {
                    // The repair already put the user's bytes back, so the
                    // destination is dirty at this path and `--restore-file`
                    // will (correctly) refuse without `--force`.
                    eprintln!(
                        "            (your version is already on disk — add --force to overwrite it from the snapshot)"
                    );
                }
            }
            None => {
                eprintln!("  Inspect recovery snapshots: maw ws recover {ws_name}");
            }
        }
    }
}

/// Whether `commit` holds exactly `entry`'s content at `path`.
fn entry_is_committed(
    repo: &maw_git::GixRepo,
    commit: &str,
    path: &Path,
    entry: &DiskSide,
) -> bool {
    let committed = repo.rev_parse(commit).ok().and_then(|oid| {
        repo.read_blob_at_path(oid, &path.to_string_lossy().replace('\\', "/"))
            .ok()
    });
    match (entry, committed) {
        (DiskSide::Absent, _) => true,
        (DiskSide::File { bytes, .. }, Some(Some((_, _, blob)))) => *bytes == blob,
        (DiskSide::Symlink(link), Some(Some((_, _, blob)))) => symlink_target_bytes(link) == blob,
        _ => false,
    }
}

/// Settle the executable bit of a user-edited regular file the merge left
/// committed-unchanged, as a 3-way result over the anchor, the merged commit
/// and the user's pre-merge capture: the user's bit wins when the user changed
/// it (or added the file); otherwise the merged commit's bit applies. Same
/// rule as the replay's `reconcile_replayed_exec_bits` (bn-3fcbu), from the
/// authoritative in-memory capture, so the snapshot-failed fallback — which
/// has no replay — cannot leave the checkout's mode behind. Best effort.
/// (bn-2nnuz)
fn settle_fidelity_exec_bit(
    repo: &maw_git::GixRepo,
    ws_path: &Path,
    path: &Path,
    user_mode: u32,
    anchor_epoch: &str,
    epoch_after: &str,
) {
    let user_exec = user_mode & 0o111 != 0;
    let exec_at = |commit: &str| -> Option<Option<bool>> {
        let oid = repo.rev_parse(commit).ok()?;
        let rel = path.to_str()?.replace('\\', "/");
        let entry = repo.read_blob_at_path(oid, &rel).ok()?;
        Some(entry.and_then(|(mode, _, _)| match mode {
            maw_git::EntryMode::Blob => Some(false),
            maw_git::EntryMode::BlobExecutable => Some(true),
            _ => None,
        }))
    };
    // Unreadable trees: keep the user's bit (their capture is authoritative).
    let want = match (exec_at(anchor_epoch), exec_at(epoch_after)) {
        (Some(Some(base)), Some(Some(merged))) if base == user_exec => merged,
        _ => user_exec,
    };
    if let Err(e) = super::working_copy::set_worktree_exec_bit(ws_path, path, want) {
        tracing::warn!(
            "bn-2nnuz: could not settle the executable bit of '{}': {e:#}",
            path.display()
        );
    }
}

/// After the snapshot-failed fallback (force checkout + repair from memory)
/// whose replay of the recovery pin also failed (bn-2ds48): name every
/// uncommitted trunk path the merge itself changed, whose user version
/// therefore could not be put back, with the command that restores it from
/// the in-memory recovery pin. Before bn-3jqfk the fallback said
/// nothing about these paths — the user's version was only in the pin.
fn report_fallback_unreplayed(
    ws_path: &Path,
    ws_name: &str,
    pre_merge_dirty: &[(PathBuf, DiskSide)],
    anchor_epoch: &str,
    epoch_after: &str,
    recovery_ref: Option<&str>,
) {
    let Ok(repo) = maw_git::GixRepo::open(ws_path) else {
        return;
    };
    let unreplayed: Vec<&(PathBuf, DiskSide)> = pre_merge_dirty
        .iter()
        .filter(|(path, entry)| {
            (merge_changed_path(&repo, anchor_epoch, epoch_after, path, entry)
                || in_directory_collision_group(
                    &repo,
                    anchor_epoch,
                    epoch_after,
                    path,
                    pre_merge_dirty,
                ))
                && DiskSide::capture_at(ws_path, path).ok().as_ref() != Some(entry)
        })
        .collect();
    if unreplayed.is_empty() {
        return;
    }
    eprintln!();
    eprintln!(
        "  WARNING: {} uncommitted path(s) in '{ws_name}' were also changed by the merge and could not be replayed (the snapshot failed, and so did the replay of the recovery pin).",
        unreplayed.len()
    );
    eprintln!("  The merged version is on disk. Your version is in the recovery pin:");
    // bn-1eg2u: one restore command per file <-> directory group.
    let mut restored_groups: Vec<PathBuf> = Vec::new();
    for (path, entry) in unreplayed {
        let quoted = shell_quote_path(path);
        let blocked = super::working_copy::is_directory_blocked_at(&repo, epoch_after, path)
            != Some(false)
            || in_directory_collision_group(
                &repo,
                anchor_epoch,
                epoch_after,
                path,
                pre_merge_dirty,
            );
        eprintln!("    {}", path.display());
        eprintln!(
            "      yours (uncommitted): {}",
            describe_pre_merge_entry_in(path, entry, pre_merge_dirty)
        );
        match (entry, recovery_ref) {
            (DiskSide::Absent, _) if !blocked => {
                eprintln!("      restore yours: maw exec {ws_name} -- rm -f -- {quoted}");
            }
            (_, Some(r)) if blocked && ws_name == "default" => {
                // `--restore-file` restores the whole directory from the pin
                // (untracked files included) and replaces the merged file or
                // directory in its way.
                let root = fallback_group_root(&repo, epoch_after, path, pre_merge_dirty);
                if restored_groups.contains(&root) {
                    eprintln!(
                        "      restore yours: the command above (it restores all of {})",
                        root.display()
                    );
                } else {
                    eprintln!(
                        "      restore yours: maw ws recover --ref {r} --restore-file {}",
                        shell_quote_path(&root)
                    );
                    restored_groups.push(root);
                }
            }
            (DiskSide::Absent, _) => {}
            (_, Some(r)) if blocked => {
                // A directory (or a file where a parent directory would go)
                // is in the way; `--restore-file` cannot replace it.
                eprintln!("      inspect yours: maw ws recover --ref {r} --show {quoted}");
            }
            (_, Some(r)) if ws_name == "default" => {
                eprintln!("      restore yours: maw ws recover --ref {r} --restore-file {quoted}");
            }
            (_, Some(r)) => {
                eprintln!("      inspect yours: maw ws recover --ref {r} --show {quoted}");
            }
            (_, None) => {
                eprintln!("      the recovery pin FAILED; your version was not preserved by maw");
            }
        }
    }
}

/// The top-most path of the file <-> directory group `path` belongs to in the
/// snapshot-failed fallback (bn-1eg2u): the highest uncommitted path at or
/// above it, or the merged file or symlink that replaced one of their parent
/// directories. Restoring that path from the pin restores the whole group.
fn fallback_group_root(
    repo: &maw_git::GixRepo,
    epoch_after: &str,
    path: &Path,
    pre_merge_dirty: &[(PathBuf, DiskSide)],
) -> PathBuf {
    let mut root = path.to_path_buf();
    for (other, _) in pre_merge_dirty.iter().filter(|(o, _)| path.starts_with(o)) {
        let mut candidates = vec![other.clone()];
        candidates.extend(super::working_copy::blocking_parent_at(
            repo,
            epoch_after,
            other,
        ));
        for candidate in candidates {
            if candidate.components().count() < root.components().count() {
                root = candidate;
            }
        }
    }
    root
}

/// [`describe_pre_merge_entry`], naming what took the place of a path the
/// user removed to make room for a directory or file (bn-1eg2u): "replaced
/// by directory p" / "replaced by file d" rather than "deleted".
fn describe_pre_merge_entry_in(
    path: &Path,
    entry: &DiskSide,
    pre_merge_dirty: &[(PathBuf, DiskSide)],
) -> String {
    if *entry != DiskSide::Absent {
        return describe_pre_merge_entry(entry);
    }
    let present = || {
        pre_merge_dirty
            .iter()
            .filter(|(_, e)| *e != DiskSide::Absent)
    };
    if let Some((parent, e)) = present().find(|(o, _)| o != path && path.starts_with(o)) {
        let kind = if matches!(e, DiskSide::Symlink(_)) {
            "symlink"
        } else {
            "file"
        };
        return format!("replaced by {kind} {}", parent.display());
    }
    if present().any(|(o, _)| o != path && o.starts_with(path)) {
        return format!("replaced by directory {}", path.display());
    }
    describe_pre_merge_entry(entry)
}

/// Run the native LFS smudge post-pass on a workspace after a `git checkout`
/// CLI call. Best-effort: logs and continues on error.
#[cfg(feature = "lfs")]
fn lfs_post_checkout(ws_path: &std::path::Path, target_commit: &str) {
    if let Err(e) = maw_git::lfs_smudge_worktree_at(ws_path, target_commit) {
        tracing::debug!("lfs post-checkout: {e}");
    }
}

#[cfg(not(feature = "lfs"))]
fn lfs_post_checkout(_ws_path: &std::path::Path, _target_commit: &str) {}

/// bn-20fp: convert an auto-rebase [`SiblingReport`] into its rich merge-JSON
/// row. Conflict-file names are derived best-effort for conflicted siblings via
/// the same effective-conflict-state helper `ws sync` uses.
///
/// [`SiblingReport`]: super::sync::auto_rebase::SiblingReport
fn sibling_report_to_json(
    root: &Path,
    report: &super::sync::auto_rebase::SiblingReport,
) -> SiblingMergeJson {
    use super::sync::auto_rebase::SiblingResult;

    let (action, replayed_commits, conflicted, overlap_hint, reason): (
        &'static str,
        usize,
        bool,
        Option<super::sync::auto_rebase::OverlapHint>,
        Option<String>,
    ) = match &report.result {
        SiblingResult::UpToDate => ("up_to_date", 0, false, None, None),
        SiblingResult::SkippedInUse => ("skipped_in_use", 0, false, None, None),
        SiblingResult::SkippedDirty => ("skipped_dirty", 0, false, None, None),
        SiblingResult::SkippedInProgress => ("skipped_in_progress", 0, false, None, None),
        SiblingResult::SkippedQuarantine => ("skipped_quarantine", 0, false, None, None),
        SiblingResult::RebasedClean { replayed, overlap } => {
            ("replayed", *replayed, false, overlap.clone(), None)
        }
        SiblingResult::RebasedCleanRefsOnly {
            replayed,
            reason,
            overlap,
        } => (
            "replayed",
            *replayed,
            false,
            overlap.clone(),
            Some(reason.clone()),
        ),
        SiblingResult::RebasedWithConflicts {
            replayed, overlap, ..
        } => ("conflicted", *replayed, true, overlap.clone(), None),
        SiblingResult::RebasedWithConflictsRefsOnly {
            replayed,
            reason,
            overlap,
            ..
        } => (
            "conflicted",
            *replayed,
            true,
            overlap.clone(),
            Some(reason.clone()),
        ),
        SiblingResult::Failed { reason } => ("failed", 0, false, None, Some(reason.clone())),
    };

    let conflict_files = if conflicted {
        let ws_path = maw_core::model::layout::LayoutFlavor::detect_with_env(root)
            .workspace_path(root, &report.name);
        super::conflict_state::effective_conflict_state(root, &report.name, &ws_path)
            .ok()
            .map(|s| {
                s.unresolved_paths()
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let post_sync_hook = report.post_sync_hook.as_ref().map(|h| SiblingPostSyncHook {
        workspace: report.name.clone(),
        ran: h.ran,
        exit_code: h.exit_code,
        timed_out: h.timed_out,
    });

    SiblingMergeJson {
        name: report.name.clone(),
        action,
        replayed_commits,
        conflicted,
        conflict_files,
        overlap_hint,
        post_sync_hook,
        reason,
    }
}

/// bn-20fp: outcome of [`handle_post_merge_destroy`] threaded back to the merge
/// caller so the final JSON/text output can carry `destroyed[]`, `cwd_destroyed`,
/// and the pinned recovery refs — and so the destroy-cwd warning can be printed
/// as the tail-visible final line rather than mid-CLEANUP.
#[derive(Debug, Default)]
struct PostMergeDestroyOutcome {
    /// Workspaces actually destroyed.
    destroyed: Vec<String>,
    /// Name of the destroyed workspace the caller's cwd was inside, if any.
    cwd_destroyed_ws: Option<String>,
    /// Recovery refs pinned while destroying.
    pinned_refs: Vec<String>,
}

/// Handle post-merge workspace destruction with confirmation check.
#[expect(
    clippy::too_many_lines,
    reason = "post-merge destroy handles confirmation, backend cleanup, and reporting"
)]
fn handle_post_merge_destroy(
    ws_to_merge: &[String],
    default_ws: &str,
    confirm: bool,
    backend: &impl WorkspaceBackend<Error: std::fmt::Display>,
    root: &Path,
    text_mode: bool,
    verbose: bool,
) -> Result<PostMergeDestroyOutcome> {
    let mut outcome = PostMergeDestroyOutcome::default();
    let ws_to_destroy: Vec<String> = ws_to_merge
        .iter()
        .filter(|ws| ws.as_str() != default_ws)
        .cloned()
        .collect();

    if confirm {
        if text_mode {
            println!();
            println!("Will destroy {} workspace(s):", ws_to_destroy.len());
            for ws in &ws_to_destroy {
                println!("  - {ws}");
            }
            println!();
        }
        print!("Continue? [y/N] ");
        io::stdout().flush()?;

        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            if text_mode {
                println!("Aborted. Workspaces kept. Merge commit still exists.");
            }
            return Ok(outcome);
        }
    }

    if text_mode {
        println!("  Cleaning up workspaces...");
    }
    // Belt-and-braces (C4 from sg3-layout-design §2.2): in addition to the
    // by-name guard above, canonicalize the resolved workspace path and
    // refuse to destroy if it canonicalizes to the privileged root. This
    // defends against a future caller passing the root path as a "source"
    // in the consolidated layout (where root IS the merge target).
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    for ws_name in &ws_to_destroy {
        if ws_name == default_ws {
            if text_mode {
                println!("    Skipping merge target workspace");
            }
            continue;
        }
        let Ok(ws_id) = WorkspaceId::new(ws_name) else {
            eprintln!("    WARNING: Invalid workspace name '{ws_name}', skipping");
            continue;
        };

        // --- Step 1: Get workspace metadata (path + base epoch) ---
        let ws_path = backend.workspace_path(&ws_id);

        // C4 path-based guard: never destroy the repo root, regardless of name.
        let canonical_ws = std::fs::canonicalize(&ws_path).unwrap_or_else(|_| ws_path.clone());
        if canonical_ws == canonical_root {
            if text_mode {
                println!("    Skipping '{ws_name}': resolves to repo root (privileged target)");
            }
            continue;
        }
        let base_epoch = match backend.status(&ws_id) {
            Ok(status) => status.base_epoch.to_epoch_id(),
            Err(e) => {
                eprintln!("    WARNING: Could not check workspace status before destroy: {e}");
                eprintln!(
                    "    Workspace '{ws_name}' preserved for manual cleanup. \
                     The merge itself succeeded."
                );
                // Emit structured recovery failure for agent parsing
                super::capture::emit_recovery_surface_failed(
                    ws_name, &e, true, // commit already succeeded before destroy
                );
                continue;
            }
        };

        // --- Step 2: Capture dirty state and pin recovery ref ---
        maw::fp!("FP_DESTROY_BEFORE_CAPTURE")?;
        let capture_result = capture_before_destroy(&ws_path, ws_name, base_epoch.oid());
        let capture = match capture_result {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "    WARNING: Failed to capture state for '{ws_name}' before destroy: {e}"
                );
                eprintln!(
                    "    Workspace '{ws_name}' preserved for manual cleanup. \
                     The merge itself succeeded."
                );
                eprintln!(
                    "    HINT: To attempt manual recovery, run: \
                     git -C {ws_path} stash list",
                    ws_path = ws_path.display()
                );
                // Emit structured recovery failure for agent parsing
                super::capture::emit_recovery_surface_failed(
                    ws_name, &e, true, // commit already succeeded before destroy
                );
                continue;
            }
        };

        // --- Step 3: Write append-only destroy record ---
        let final_head =
            super::capture::resolve_head(&ws_path).unwrap_or_else(|_| base_epoch.oid().clone());
        let artifact_path_result = write_destroy_record(
            root,
            ws_name,
            &base_epoch,
            &final_head,
            capture.as_ref(),
            DestroyReason::MergeDestroy,
        );
        if let Err(ref e) = artifact_path_result {
            tracing::warn!("Failed to write destroy record for '{ws_name}': {e}");
        }
        maw::fp!("FP_DESTROY_AFTER_RECORD")?;

        if let Some(ref c) = capture {
            // bn-20fp: record the pinned recovery ref for the merge JSON's
            // `recovery.pinned_refs`.
            outcome.pinned_refs.push(c.pinned_ref.clone());
            if verbose && text_mode {
                println!(
                    "    Captured '{ws_name}' state ({mode}) → {ref_name}",
                    mode = match c.mode {
                        super::capture::CaptureMode::WorktreeCapture => "worktree-snapshot",
                        super::capture::CaptureMode::HeadOnly => "head-only",
                    },
                    ref_name = c.pinned_ref
                );
            }
            if verbose {
                // Emit full recovery surface contract
                super::capture::emit_recovery_surface(
                    ws_name,
                    c,
                    artifact_path_result.as_deref().ok(),
                    true, // commit already succeeded before destroy
                    true, // merge succeeded
                );
            }
        }

        // FP: crash after capture but before workspace deletion.
        // A crash here means the recovery ref is pinned but the workspace
        // still exists on disk.
        maw::fp!("FP_CLEANUP_AFTER_CAPTURE")?;

        // bn-1aey: capture this BEFORE deletion — once the workspace
        // directory is gone, std::env::current_dir() can itself start
        // failing. Reuses the canonical_ws already computed by the C4
        // root-guard above.
        let cwd_was_inside = super::cwd_is_inside(&canonical_ws);

        // --- Step 4: Destroy the workspace ---
        match backend.destroy(&ws_id) {
            Ok(()) => {
                maw::fp!("FP_DESTROY_AFTER_DELETE")?;
                outcome.destroyed.push(ws_name.clone());
                if text_mode {
                    if capture.is_some() {
                        println!(
                            "    Destroyed: {ws_name} (snapshot saved \u{2192} maw ws recover {ws_name})"
                        );
                    } else {
                        println!("    Destroyed: {ws_name}");
                    }
                }
                // bn-20fp (item 4): do NOT print the destroy-cwd warning here,
                // mid-CLEANUP — the caller prints it as the true final line
                // (after the `[OK]` sentinel and the json-hint line) so
                // tail/grep-based scrapers see the highest-stakes signal.
                if cwd_was_inside {
                    outcome.cwd_destroyed_ws = Some(ws_name.clone());
                }
            }
            Err(e) => eprintln!("    WARNING: Failed to destroy {ws_name}: {e}"),
        }
    }

    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Tests — JSON conflict output
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::all, clippy::pedantic, clippy::nursery)]
mod tests {
    use std::path::PathBuf;

    use maw::merge::resolve::{ConflictReason, ConflictRecord, ConflictSide as ResolveSide};
    use maw_core::merge::types::ChangeKind;
    use maw_core::model::conflict::{AtomEdit, ConflictAtom, Region};
    use maw_core::model::types::WorkspaceId;

    use super::*;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn ws_id(name: &str) -> WorkspaceId {
        WorkspaceId::new(name).expect("operation should succeed")
    }

    // -----------------------------------------------------------------------
    // bn-13aze: the manual checkout hints never destroy kept content
    // -----------------------------------------------------------------------

    fn git_ok(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Run the printed `safe_switch_command` as printed (through `sh`), with
    /// a directory of ignored content where the target has a file and an
    /// ignored file where the target has a directory. It must refuse and
    /// leave both; once they are moved aside it checks the target out.
    #[test]
    fn safe_switch_command_refuses_over_kept_content_and_works_once_clear() {
        for detach in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path();
            git_ok(root, &["init", "-q", "-b", "main"]);
            git_ok(root, &["config", "user.email", "t@e.com"]);
            git_ok(root, &["config", "user.name", "T"]);
            std::fs::write(root.join(".gitignore"), ".env\nlog\n").unwrap();
            std::fs::create_dir(root.join("d")).unwrap();
            std::fs::write(root.join("d/a"), "a\n").unwrap();
            git_ok(root, &["add", "-A"]);
            git_ok(root, &["commit", "-q", "-m", "c1"]);
            git_ok(root, &["rm", "-q", "-r", "d"]);
            std::fs::write(root.join("d"), "file d\n").unwrap();
            std::fs::create_dir(root.join("log")).unwrap();
            std::fs::write(root.join("log/x"), "x\n").unwrap();
            git_ok(root, &["add", "-f", "d", "log/x"]);
            git_ok(root, &["commit", "-q", "-m", "c2"]);
            let c2 = git_ok(root, &["rev-parse", "HEAD"]);
            git_ok(root, &["checkout", "-q", "--detach", "HEAD~1"]);
            if !detach {
                git_ok(root, &["branch", "-q", "-f", "target", &c2]);
            }
            std::fs::write(root.join("d/.env"), "SECRET=1\n").unwrap();
            std::fs::write(root.join("log"), "user log\n").unwrap();
            let target = if detach { c2.as_str() } else { "target" };
            let cmd = safe_switch_command(root, target, detach);
            let run = || {
                std::process::Command::new("sh")
                    .arg("-c")
                    .arg(&cmd)
                    .output()
                    .expect("sh")
            };
            assert!(!run().status.success(), "{cmd} ran over kept content");
            assert_eq!(
                std::fs::read_to_string(root.join("d/.env")).unwrap(),
                "SECRET=1\n"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("log")).unwrap(),
                "user log\n"
            );
            std::fs::rename(root.join("d/.env"), root.join("env.mine")).unwrap();
            std::fs::rename(root.join("log"), root.join("log.mine")).unwrap();
            let ok = run();
            assert!(ok.status.success(), "{cmd}: {ok:?}");
            assert_eq!(std::fs::read_to_string(root.join("d")).unwrap(), "file d\n");
            assert_eq!(git_ok(root, &["rev-parse", "HEAD"]), c2);
        }
    }

    // -----------------------------------------------------------------------
    // bn-1du0: the merge plan must only list drivers that will actually fire
    // -----------------------------------------------------------------------

    /// Config with the built-in `regenerate` lockfile drivers plus an `ours`
    /// driver on `NOTES.md`.
    fn driver_plan_config() -> ManifoldConfig {
        ManifoldConfig::parse(
            "[[merge.drivers]]\nmatch = \"Cargo.lock\"\nkind = \"regenerate\"\n\
             command = \"cargo generate-lockfile\"\n\n\
             [[merge.drivers]]\nmatch = \"NOTES.md\"\nkind = \"ours\"\n",
        )
        .expect("config should parse")
    }

    #[test]
    fn plan_omits_regenerate_driver_for_cleanly_merged_path() {
        let overlaps = vec![PathBuf::from("Cargo.lock")];
        let infos = build_driver_infos(&overlaps, &BTreeSet::new(), &driver_plan_config());
        assert!(
            infos.is_empty(),
            "a cleanly merged lockfile must not advertise `cargo generate-lockfile`: {infos:?}"
        );
    }

    #[test]
    fn plan_lists_regenerate_driver_for_conflicting_path() {
        let overlaps = vec![PathBuf::from("Cargo.lock")];
        let conflicts: BTreeSet<PathBuf> = [PathBuf::from("Cargo.lock")].into_iter().collect();
        let infos = build_driver_infos(&overlaps, &conflicts, &driver_plan_config());
        assert_eq!(infos.len(), 1, "{infos:?}");
        assert_eq!(infos[0].kind, "regenerate");
        assert_eq!(infos[0].command.as_deref(), Some("cargo generate-lockfile"));
    }

    #[test]
    fn plan_lists_ours_driver_for_any_overlap() {
        let overlaps = vec![PathBuf::from("NOTES.md")];
        let infos = build_driver_infos(&overlaps, &BTreeSet::new(), &driver_plan_config());
        assert_eq!(infos.len(), 1, "{infos:?}");
        assert_eq!(infos[0].kind, "ours");
        assert_eq!(infos[0].command, None);
    }

    fn make_side(workspace: &str, kind: ChangeKind, content: Option<Vec<u8>>) -> ResolveSide {
        ResolveSide {
            workspace_id: ws_id(workspace),
            kind,
            content,
        }
    }

    fn content_record(
        path: &str,
        base: &str,
        alice_content: &str,
        bob_content: &str,
    ) -> ConflictRecord {
        ConflictRecord {
            path: PathBuf::from(path),
            base: Some(base.as_bytes().to_vec()),
            sides: vec![
                make_side(
                    "alice",
                    ChangeKind::Modified,
                    Some(alice_content.as_bytes().to_vec()),
                ),
                make_side(
                    "bob",
                    ChangeKind::Modified,
                    Some(bob_content.as_bytes().to_vec()),
                ),
            ],
            reason: ConflictReason::Diff3Conflict,
            atoms: vec![ConflictAtom::line_overlap(
                10,
                15,
                vec![
                    AtomEdit::new("alice", Region::lines(10, 13), "alice's lines"),
                    AtomEdit::new("bob", Region::lines(12, 15), "bob's lines"),
                ],
                "lines 10-15 overlap",
            )],
            bystanders: vec![],
        }
    }

    fn add_add_record(path: &str) -> ConflictRecord {
        ConflictRecord {
            path: PathBuf::from(path),
            base: None,
            sides: vec![
                make_side(
                    "alice",
                    ChangeKind::Added,
                    Some(b"alice's version".to_vec()),
                ),
                make_side("bob", ChangeKind::Added, Some(b"bob's version".to_vec())),
            ],
            reason: ConflictReason::AddAddDifferent,
            atoms: vec![],
            bystanders: vec![],
        }
    }

    fn modify_delete_record(path: &str) -> ConflictRecord {
        ConflictRecord {
            path: PathBuf::from(path),
            base: Some(b"original content".to_vec()),
            sides: vec![
                make_side(
                    "alice",
                    ChangeKind::Modified,
                    Some(b"modified content".to_vec()),
                ),
                make_side("bob", ChangeKind::Deleted, None),
            ],
            reason: ConflictReason::ModifyDelete,
            atoms: vec![],
            bystanders: vec![],
        }
    }

    fn missing_base_record(path: &str) -> ConflictRecord {
        ConflictRecord {
            path: PathBuf::from(path),
            base: None,
            sides: vec![
                make_side(
                    "alice",
                    ChangeKind::Modified,
                    Some(b"alice content".to_vec()),
                ),
                make_side("bob", ChangeKind::Modified, Some(b"bob content".to_vec())),
            ],
            reason: ConflictReason::MissingBase,
            atoms: vec![],
            bystanders: vec![],
        }
    }

    // -----------------------------------------------------------------------
    // conflict_record_to_json: content conflict (Diff3Conflict)
    // -----------------------------------------------------------------------

    #[test]
    fn content_conflict_json_has_correct_type_and_reason() {
        let record = content_record("src/main.rs", "base", "alice version", "bob version");
        let json = conflict_record_to_json(&record);

        assert_eq!(json.conflict_type, "content");
        assert_eq!(json.reason, "content");
        assert!(!json.reason_description.is_empty());
        assert_eq!(json.path, "src/main.rs");
    }

    #[test]
    fn content_conflict_json_workspace_attribution() {
        let record = content_record("main.rs", "base", "alice version", "bob version");
        let json = conflict_record_to_json(&record);

        // Workspaces should be attributed clearly
        assert_eq!(json.workspaces, vec!["alice", "bob"]);

        // Each side should carry workspace name and change kind
        assert_eq!(json.sides.len(), 2);
        let alice_side = json
            .sides
            .iter()
            .find(|s| s.workspace == "alice")
            .expect("operation should succeed");
        let bob_side = json
            .sides
            .iter()
            .find(|s| s.workspace == "bob")
            .expect("operation should succeed");

        assert_eq!(alice_side.change, "modified");
        assert_eq!(alice_side.content.as_deref(), Some("alice version"));
        assert!(!alice_side.is_binary);

        assert_eq!(bob_side.change, "modified");
        assert_eq!(bob_side.content.as_deref(), Some("bob version"));
        assert!(!bob_side.is_binary);
    }

    #[test]
    fn content_conflict_json_base_content() {
        let record = content_record("lib.rs", "original content here", "alice", "bob");
        let json = conflict_record_to_json(&record);

        // Base content should be included for context
        assert_eq!(json.base_content.as_deref(), Some("original content here"));
        assert!(!json.base_is_binary);
    }

    #[test]
    fn content_conflict_json_has_atoms() {
        let record = content_record("src/lib.rs", "base", "alice", "bob");
        let json = conflict_record_to_json(&record);

        // Atoms localize the conflict to specific regions
        assert!(!json.atoms.is_empty(), "content conflict should have atoms");
        let atom = &json.atoms[0];
        assert_eq!(atom.base_region, Region::lines(10, 15));
        assert_eq!(atom.edits.len(), 2);
    }

    #[test]
    fn content_conflict_json_has_resolution_strategies() {
        let record = content_record("src/lib.rs", "base", "alice", "bob");
        let json = conflict_record_to_json(&record);

        // Resolution strategies help agents decide what to do
        assert!(!json.resolution_strategies.is_empty());
        assert!(
            json.resolution_strategies
                .contains(&"edit_file_manually".to_string())
        );
        assert!(!json.suggested_resolution.is_empty());
    }

    // -----------------------------------------------------------------------
    // conflict_record_to_json: add/add conflict
    // -----------------------------------------------------------------------

    #[test]
    fn add_add_conflict_json_has_correct_type() {
        let record = add_add_record("src/new.rs");
        let json = conflict_record_to_json(&record);

        assert_eq!(json.conflict_type, "add_add");
        assert_eq!(json.reason, "add_add");
        assert_eq!(json.path, "src/new.rs");
    }

    #[test]
    fn add_add_conflict_json_no_base() {
        let record = add_add_record("new.rs");
        let json = conflict_record_to_json(&record);

        // No base content for add/add (file didn't exist before)
        assert!(json.base_content.is_none());
        assert!(!json.base_is_binary);
    }

    #[test]
    fn add_add_conflict_json_both_sides_present() {
        let record = add_add_record("util.rs");
        let json = conflict_record_to_json(&record);

        assert_eq!(json.sides.len(), 2);
        let alice = json
            .sides
            .iter()
            .find(|s| s.workspace == "alice")
            .expect("operation should succeed");
        let bob = json
            .sides
            .iter()
            .find(|s| s.workspace == "bob")
            .expect("operation should succeed");

        assert_eq!(alice.change, "added");
        assert_eq!(alice.content.as_deref(), Some("alice's version"));
        assert_eq!(bob.change, "added");
        assert_eq!(bob.content.as_deref(), Some("bob's version"));
    }

    #[test]
    fn add_add_conflict_json_resolution_strategies() {
        let record = add_add_record("new.rs");
        let json = conflict_record_to_json(&record);

        assert!(
            json.resolution_strategies
                .contains(&"keep_one_side".to_string())
        );
        assert!(
            json.resolution_strategies
                .contains(&"merge_content_manually".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // conflict_record_to_json: modify/delete conflict
    // -----------------------------------------------------------------------

    #[test]
    fn modify_delete_conflict_json_has_correct_type() {
        let record = modify_delete_record("src/old.rs");
        let json = conflict_record_to_json(&record);

        assert_eq!(json.conflict_type, "modify_delete");
        assert_eq!(json.reason, "modify_delete");
    }

    #[test]
    fn modify_delete_conflict_json_deletion_side_has_no_content() {
        let record = modify_delete_record("old.rs");
        let json = conflict_record_to_json(&record);

        let bob_side = json
            .sides
            .iter()
            .find(|s| s.workspace == "bob")
            .expect("operation should succeed");
        assert_eq!(bob_side.change, "deleted");
        assert!(bob_side.content.is_none());
        assert!(!bob_side.is_binary);
    }

    #[test]
    fn modify_delete_conflict_json_resolution_strategies() {
        let record = modify_delete_record("old.rs");
        let json = conflict_record_to_json(&record);

        assert!(
            json.resolution_strategies
                .contains(&"keep_modified".to_string())
        );
        assert!(
            json.resolution_strategies
                .contains(&"accept_deletion".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // conflict_record_to_json: binary content
    // -----------------------------------------------------------------------

    #[test]
    fn binary_content_side_is_flagged() {
        let mut record = content_record("image.png", "base", "alice", "bob");
        // Replace alice's content with non-UTF-8 bytes
        record.sides[0].content = Some(vec![0xFF, 0xFE, 0x00, 0x01]);
        record.base = Some(vec![0xFF, 0xD8, 0xFF, 0xE0]); // JPEG magic bytes

        let json = conflict_record_to_json(&record);

        let alice_side = json
            .sides
            .iter()
            .find(|s| s.workspace == "alice")
            .expect("operation should succeed");
        assert!(alice_side.is_binary, "binary content should be flagged");
        assert!(
            alice_side.content.is_none(),
            "binary content should not be included as text"
        );

        // Base content should also be marked binary
        assert!(json.base_is_binary);
        assert!(json.base_content.is_none());
    }

    // -----------------------------------------------------------------------
    // JSON roundtrip: agent can parse the output
    // -----------------------------------------------------------------------

    #[test]
    fn conflict_json_roundtrip() {
        let record = content_record("src/lib.rs", "base content", "alice edit", "bob edit");
        let conflict_json = conflict_record_to_json(&record);

        // Serialize to JSON
        let json_str =
            serde_json::to_string_pretty(&conflict_json).expect("operation should succeed");
        assert!(!json_str.is_empty());

        // Verify key fields are present in the JSON string
        assert!(json_str.contains("\"type\""), "type field must be present");
        assert!(json_str.contains("\"path\""), "path field must be present");
        assert!(
            json_str.contains("\"reason\""),
            "reason field must be present"
        );
        assert!(
            json_str.contains("\"workspaces\""),
            "workspaces field must be present"
        );
        assert!(
            json_str.contains("\"sides\""),
            "sides field must be present"
        );
        assert!(
            json_str.contains("\"atoms\""),
            "atoms field must be present"
        );
        assert!(
            json_str.contains("\"resolution_strategies\""),
            "resolution_strategies must be present"
        );
        assert!(
            json_str.contains("\"suggested_resolution\""),
            "suggested_resolution must be present"
        );
        assert!(
            json_str.contains("\"base_content\""),
            "base_content must be present"
        );
        assert!(
            json_str.contains("\"workspace\""),
            "workspace attribution in sides"
        );

        // Can parse it back as a generic JSON value (roundtrip)
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");
        assert_eq!(parsed["type"], "content");
        assert_eq!(parsed["path"], "src/lib.rs");
        assert!(parsed["workspaces"].is_array());
        assert!(parsed["sides"].is_array());
        assert!(parsed["atoms"].is_array());
        assert!(parsed["resolution_strategies"].is_array());
        assert!(parsed["base_content"].is_string());
    }

    #[test]
    fn merge_conflict_output_roundtrip() {
        let records = vec![
            content_record("src/lib.rs", "base", "alice", "bob"),
            add_add_record("src/new.rs"),
        ];
        let conflicts: Vec<ConflictJson> = records.iter().map(conflict_record_to_json).collect();
        let output = MergeConflictOutput {
            status: "conflict".to_string(),
            workspaces: vec!["alice".to_string(), "bob".to_string()],
            conflict_count: conflicts.len(),
            conflicts,
            message: "Merge has 2 unresolved conflict(s). Resolve them and retry.".to_string(),
            to_fix: "maw ws merge alice bob --into default".to_string(),
            resolve_command: None,
        };

        let json_str = serde_json::to_string_pretty(&output).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");

        assert_eq!(parsed["status"], "conflict");
        assert_eq!(parsed["conflict_count"], 2);
        assert!(parsed["conflicts"].is_array());
        assert_eq!(
            parsed["conflicts"]
                .as_array()
                .expect("operation should succeed")
                .len(),
            2
        );
        assert!(parsed["to_fix"].is_string());

        // Verify the conflicts array has the expected structure
        let first = &parsed["conflicts"][0];
        assert_eq!(first["type"], "content");
        assert!(first["sides"].is_array());
        assert!(first["atoms"].is_array());
        assert!(first["resolution_strategies"].is_array());
    }

    #[test]
    fn merge_success_output_roundtrip() {
        let output = MergeSuccessOutput {
            status: "success".to_string(),
            workspaces: vec!["alice".to_string()],
            branch: "manifold".to_string(),
            epoch: "a".repeat(40),
            unique_count: 3,
            shared_count: 1,
            resolved_count: 1,
            conflict_count: 0,
            conflicts: vec![],
            message: "Merged to manifold: adopt work from alice".to_string(),
            next: "maw push".to_string(),
            advice: vec![],
            sibling_conflicts: vec![],
            invariant: None,
            post_sync_hooks: vec![],
            merged_sha: "a".repeat(40),
            epoch_before: "b".repeat(40),
            epoch_after: "a".repeat(40),
            sources: vec!["alice".to_string()],
            destroyed: vec![],
            siblings: vec![],
            warnings: vec![],
            cwd_destroyed: false,
            recovery: MergeRecoveryJson::default(),
            driver_rewrites: vec![],
        };

        let json_str = serde_json::to_string_pretty(&output).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");

        assert_eq!(parsed["status"], "success");
        assert_eq!(parsed["conflict_count"], 0);
        assert!(
            parsed["conflicts"]
                .as_array()
                .expect("operation should succeed")
                .is_empty()
        );
        assert_eq!(parsed["branch"], "manifold");
        assert_eq!(parsed["next"], "maw push");
        assert_eq!(parsed["unique_count"], 3);
        assert!(parsed["advice"].is_array());
        // sibling_conflicts is skip_serializing_if empty — must not appear.
        assert!(parsed.get("sibling_conflicts").is_none());
        // bn-20fp: field-stability — the pre-existing keys keep their names,
        // and the new gap-fill keys are present.
        assert_eq!(parsed["merged_sha"], "a".repeat(40));
        assert_eq!(parsed["epoch_after"], parsed["epoch"]);
        assert_eq!(parsed["epoch_before"], "b".repeat(40));
        assert_eq!(parsed["sources"][0], "alice");
        assert_eq!(parsed["cwd_destroyed"], false);
        assert!(parsed["recovery"].is_object());
        // Empty additive collections are skip_serializing_if — must not appear.
        assert!(parsed.get("destroyed").is_none());
        assert!(parsed.get("siblings").is_none());
        assert!(parsed.get("warnings").is_none());
    }

    #[test]
    fn merge_success_output_includes_sibling_conflicts_when_present() {
        let output = MergeSuccessOutput {
            status: "success".to_string(),
            workspaces: vec!["alice".to_string()],
            branch: "manifold".to_string(),
            epoch: "a".repeat(40),
            unique_count: 1,
            shared_count: 0,
            resolved_count: 0,
            conflict_count: 0,
            conflicts: vec![],
            message: "Merged to manifold: adopt work from alice".to_string(),
            next: "maw push".to_string(),
            advice: vec![],
            sibling_conflicts: vec!["bob".to_string()],
            invariant: None,
            post_sync_hooks: vec![],
            merged_sha: "a".repeat(40),
            epoch_before: "b".repeat(40),
            epoch_after: "a".repeat(40),
            sources: vec!["alice".to_string()],
            destroyed: vec![],
            siblings: vec![SiblingMergeJson {
                name: "bob".to_string(),
                action: "conflicted",
                replayed_commits: 2,
                conflicted: true,
                conflict_files: vec!["src/engine.rs".to_string()],
                overlap_hint: Some(crate::workspace::sync::auto_rebase::OverlapHint {
                    count: 1,
                    sample_paths: vec!["src/engine.rs".to_string()],
                }),
                post_sync_hook: None,
                reason: None,
            }],
            warnings: vec!["1 sibling workspace(s) now have conflicts: bob".to_string()],
            cwd_destroyed: false,
            recovery: MergeRecoveryJson::default(),
            driver_rewrites: vec![],
        };

        let json_str = serde_json::to_string_pretty(&output).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");
        assert_eq!(parsed["sibling_conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["sibling_conflicts"][0], "bob");
        // bn-20fp: the rich per-sibling row carries action + conflict flags +
        // overlap so an orchestrator never has to grep the text output.
        assert_eq!(parsed["siblings"][0]["name"], "bob");
        assert_eq!(parsed["siblings"][0]["action"], "conflicted");
        assert_eq!(parsed["siblings"][0]["conflicted"], true);
        assert_eq!(parsed["siblings"][0]["replayed_commits"], 2);
        assert_eq!(parsed["siblings"][0]["conflict_files"][0], "src/engine.rs");
        assert_eq!(parsed["siblings"][0]["overlap_hint"]["count"], 1);
        assert_eq!(parsed["warnings"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn conflicts_output_roundtrip() {
        let records = vec![content_record("main.rs", "base", "alice", "bob")];
        let conflicts: Vec<ConflictJson> = records.iter().map(conflict_record_to_json).collect();
        let output = ConflictsOutput {
            status: "conflict".to_string(),
            workspaces: vec!["alice".to_string()],
            has_conflicts: true,
            conflict_count: 1,
            conflicts,
            message: "1 conflict(s) found. Resolve them before merging.".to_string(),
            to_fix: Some("maw ws merge alice --into default".to_string()),
        };

        let json_str = serde_json::to_string_pretty(&output).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");

        assert_eq!(parsed["status"], "conflict");
        assert_eq!(parsed["has_conflicts"], true);
        assert_eq!(parsed["conflict_count"], 1);
        assert!(parsed["to_fix"].is_string());
    }

    #[test]
    fn conflicts_output_clean_roundtrip() {
        let output = ConflictsOutput {
            status: "clean".to_string(),
            workspaces: vec!["alice".to_string()],
            has_conflicts: false,
            conflict_count: 0,
            conflicts: vec![],
            message: "No conflicts found.".to_string(),
            to_fix: None,
        };

        let json_str = serde_json::to_string_pretty(&output).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");

        assert_eq!(parsed["status"], "clean");
        assert_eq!(parsed["has_conflicts"], false);
        assert_eq!(parsed["conflict_count"], 0);
        assert!(parsed["to_fix"].is_null());
    }

    // -----------------------------------------------------------------------
    // Agent usability: confirm JSON contains all info to resolve
    // -----------------------------------------------------------------------

    /// This test verifies that an agent receiving only the JSON output can
    /// understand the conflict and determine how to resolve it.
    #[test]
    fn agent_can_understand_conflict_from_json_alone() {
        // Scenario: alice modified src/main.rs, bob modified the same overlapping lines
        let record = content_record(
            "src/main.rs",
            "fn process_order(id: u64) -> Result<Order> {\n    // original implementation\n}",
            "fn process_order(id: u64) -> Result<Order, Error> {\n    // alice's version\n}",
            "fn process_order(id: u64, opts: Options) -> Result<Order> {\n    // bob's version\n}",
        );
        let conflict_json = conflict_record_to_json(&record);
        let json_str =
            serde_json::to_string_pretty(&conflict_json).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");

        // Agent can identify: WHICH file has a conflict
        assert_eq!(parsed["path"], "src/main.rs");

        // Agent can identify: WHY there is a conflict
        assert!(
            !parsed["reason"]
                .as_str()
                .expect("operation should succeed")
                .is_empty()
        );
        assert!(
            !parsed["reason_description"]
                .as_str()
                .expect("operation should succeed")
                .is_empty()
        );

        // Agent can identify: WHO made each change
        let sides = parsed["sides"]
            .as_array()
            .expect("operation should succeed");
        let workspaces_in_sides: Vec<&str> = sides
            .iter()
            .map(|s| s["workspace"].as_str().expect("operation should succeed"))
            .collect();
        assert!(workspaces_in_sides.contains(&"alice"));
        assert!(workspaces_in_sides.contains(&"bob"));

        // Agent can read: WHAT each side contains
        for side in sides {
            assert!(side["content"].is_string() || side["is_binary"].as_bool().unwrap_or(false));
            assert!(
                !side["workspace"]
                    .as_str()
                    .expect("operation should succeed")
                    .is_empty()
            );
            assert!(
                !side["change"]
                    .as_str()
                    .expect("operation should succeed")
                    .is_empty()
            );
        }

        // Agent has: BASE content for reference
        assert!(parsed["base_content"].is_string());

        // Agent has: LOCALIZED conflict regions (atoms)
        let atoms = parsed["atoms"]
            .as_array()
            .expect("operation should succeed");
        assert!(
            !atoms.is_empty(),
            "atoms should pinpoint the conflict region"
        );
        let atom = &atoms[0];
        assert!(atom["base_region"].is_object());
        assert!(atom["edits"].is_array());
        assert!(atom["reason"].is_object());

        // Agent has: HOW to resolve it
        let strategies = parsed["resolution_strategies"]
            .as_array()
            .expect("operation should succeed");
        assert!(!strategies.is_empty());
        assert!(
            !parsed["suggested_resolution"]
                .as_str()
                .expect("operation should succeed")
                .is_empty()
        );
    }

    /// Verify that missing_base conflicts are also fully parseable.
    #[test]
    fn missing_base_conflict_json_is_parseable() {
        let record = missing_base_record("src/shared.rs");
        let conflict_json = conflict_record_to_json(&record);
        let json_str =
            serde_json::to_string_pretty(&conflict_json).expect("operation should succeed");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("operation should succeed");

        assert_eq!(parsed["reason"], "missing_base");
        assert!(
            parsed["base_content"].is_null(),
            "no base content for missing_base"
        );
        assert!(
            !parsed["sides"]
                .as_array()
                .expect("operation should succeed")
                .is_empty()
        );
        assert!(
            !parsed["suggested_resolution"]
                .as_str()
                .expect("operation should succeed")
                .is_empty()
        );
    }

    // -----------------------------------------------------------------------
    // assign_conflict_ids: determinism and structure
    // -----------------------------------------------------------------------

    #[test]
    fn assign_conflict_ids_deterministic() {
        let records = vec![
            content_record("src/lib.rs", "base", "alice", "bob"),
            add_add_record("src/new.rs"),
        ];
        let ids1 = assign_conflict_ids(&records);
        let ids2 = assign_conflict_ids(&records);

        assert_eq!(ids1.len(), 2);
        assert_eq!(ids2.len(), 2);
        assert_eq!(ids1[0].id, ids2[0].id);
        assert_eq!(ids1[1].id, ids2[1].id);
    }

    #[test]
    fn assign_conflict_ids_have_cf_prefix() {
        let records = vec![content_record("src/lib.rs", "base", "a", "b")];
        let ids = assign_conflict_ids(&records);

        assert!(ids[0].id.starts_with("cf-"), "id should start with cf-");
    }

    #[test]
    fn assign_conflict_ids_atoms_indexed() {
        let records = vec![content_record("src/lib.rs", "base", "a", "b")];
        let ids = assign_conflict_ids(&records);

        // content_record creates 1 atom
        assert_eq!(ids[0].atom_ids.len(), 1);
        assert!(
            ids[0].atom_ids[0].starts_with(&ids[0].id),
            "atom ID should start with file ID"
        );
        assert!(
            ids[0].atom_ids[0].ends_with(".0"),
            "first atom should end with .0"
        );
    }

    #[test]
    fn assign_conflict_ids_different_paths_different_ids() {
        let records = vec![
            content_record("src/lib.rs", "base", "a", "b"),
            content_record("src/main.rs", "base", "a", "b"),
        ];
        let ids = assign_conflict_ids(&records);

        assert_ne!(
            ids[0].id, ids[1].id,
            "different paths should get different IDs"
        );
    }

    // -----------------------------------------------------------------------
    // parse_resolutions: valid and invalid inputs
    // -----------------------------------------------------------------------

    #[test]
    fn parse_resolutions_workspace_name() {
        let raw = vec!["cf-abcd=alice".to_string()];
        let parsed = parse_resolutions(&raw).expect("operation should succeed");

        assert_eq!(parsed.len(), 1);
        assert!(matches!(&parsed["cf-abcd"], Resolution::Workspace(name) if name == "alice"));
    }

    #[test]
    fn parse_resolutions_workspace_name_with_hyphens() {
        let raw = vec!["cf-abcd=my-workspace".to_string()];
        let parsed = parse_resolutions(&raw).expect("operation should succeed");

        assert!(
            matches!(&parsed["cf-abcd"], Resolution::Workspace(name) if name == "my-workspace")
        );
    }

    #[test]
    fn parse_resolutions_content_path() {
        let raw = vec!["cf-abcd=content:/tmp/resolved.rs".to_string()];
        let parsed = parse_resolutions(&raw).expect("operation should succeed");

        assert!(
            matches!(&parsed["cf-abcd"], Resolution::Content(p) if p == Path::new("/tmp/resolved.rs"))
        );
    }

    #[test]
    fn parse_resolutions_atom_level() {
        let raw = vec!["cf-abcd.0=alice".to_string(), "cf-abcd.1=bob".to_string()];
        let parsed = parse_resolutions(&raw).expect("operation should succeed");

        assert_eq!(parsed.len(), 2);
        assert!(matches!(&parsed["cf-abcd.0"], Resolution::Workspace(n) if n == "alice"));
        assert!(matches!(&parsed["cf-abcd.1"], Resolution::Workspace(n) if n == "bob"));
    }

    #[test]
    fn parse_resolutions_invalid_no_equals() {
        let raw = vec!["cf-abcd".to_string()];
        assert!(parse_resolutions(&raw).is_err());
    }

    #[test]
    fn parse_resolutions_invalid_no_prefix() {
        let raw = vec!["abcd=ours".to_string()];
        assert!(parse_resolutions(&raw).is_err());
    }

    #[test]
    fn parse_resolutions_multiple() {
        let raw = vec![
            "cf-aaaa=alice".to_string(),
            "cf-bbbb=bob".to_string(),
            "cf-cccc=content:/tmp/resolved.rs".to_string(),
        ];
        let parsed = parse_resolutions(&raw).expect("operation should succeed");

        assert_eq!(parsed.len(), 3);
        assert!(matches!(&parsed["cf-aaaa"], Resolution::Workspace(n) if n == "alice"));
        assert!(matches!(&parsed["cf-bbbb"], Resolution::Workspace(n) if n == "bob"));
        assert!(matches!(&parsed["cf-cccc"], Resolution::Content(_)));
    }

    // -----------------------------------------------------------------------
    // apply_resolutions: strategy application
    // -----------------------------------------------------------------------

    #[test]
    fn apply_resolutions_first_workspace() {
        let records = vec![add_add_record("new.rs")];
        let conflicts = assign_conflict_ids(&records);
        let id = conflicts[0].id.clone();
        let mut resolutions = BTreeMap::new();
        resolutions.insert(id, Resolution::Workspace("alice".to_string()));

        let ws_dirs = BTreeMap::new();
        let (resolved, remaining) = apply_resolutions(&conflicts, &resolutions, &ws_dirs)
            .expect("operation should succeed");

        assert!(remaining.is_empty());
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[&PathBuf::from("new.rs")], b"alice's version");
    }

    #[test]
    fn apply_resolutions_second_workspace() {
        let records = vec![add_add_record("new.rs")];
        let conflicts = assign_conflict_ids(&records);
        let id = conflicts[0].id.clone();
        let mut resolutions = BTreeMap::new();
        resolutions.insert(id, Resolution::Workspace("bob".to_string()));

        let ws_dirs = BTreeMap::new();
        let (resolved, remaining) = apply_resolutions(&conflicts, &resolutions, &ws_dirs)
            .expect("operation should succeed");

        assert!(remaining.is_empty());
        assert_eq!(resolved[&PathBuf::from("new.rs")], b"bob's version");
    }

    #[test]
    fn apply_resolutions_unresolved_remains() {
        let records = vec![add_add_record("a.rs"), add_add_record("b.rs")];
        let conflicts = assign_conflict_ids(&records);
        let id_a = conflicts[0].id.clone();
        let mut resolutions = BTreeMap::new();
        resolutions.insert(id_a, Resolution::Workspace("alice".to_string()));

        let ws_dirs = BTreeMap::new();
        let (resolved, remaining) = apply_resolutions(&conflicts, &resolutions, &ws_dirs)
            .expect("operation should succeed");

        assert_eq!(resolved.len(), 1);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].record.path, PathBuf::from("b.rs"));
    }

    #[test]
    fn apply_resolutions_unknown_id_errors() {
        let records = vec![add_add_record("a.rs")];
        let conflicts = assign_conflict_ids(&records);
        let mut resolutions = BTreeMap::new();
        resolutions.insert(
            "cf-zzzz".to_string(),
            Resolution::Workspace("alice".to_string()),
        );

        let ws_dirs = BTreeMap::new();
        let result = apply_resolutions(&conflicts, &resolutions, &ws_dirs);
        assert!(result.is_err());
        let err = result.expect_err("operation should fail").to_string();
        assert!(err.contains("Unknown conflict ID"), "error: {err}");
    }

    #[test]
    fn apply_resolutions_workspace_strategy() {
        let records = vec![add_add_record("new.rs")];
        let conflicts = assign_conflict_ids(&records);
        let id = conflicts[0].id.clone();
        let mut resolutions = BTreeMap::new();
        resolutions.insert(id, Resolution::Workspace("bob".to_string()));

        let ws_dirs = BTreeMap::new();
        let (resolved, remaining) = apply_resolutions(&conflicts, &resolutions, &ws_dirs)
            .expect("operation should succeed");

        assert!(remaining.is_empty());
        assert_eq!(resolved[&PathBuf::from("new.rs")], b"bob's version");
    }

    // -----------------------------------------------------------------------
    // conflict_record_to_json_with_id: ID fields in JSON
    // -----------------------------------------------------------------------

    #[test]
    fn conflict_json_includes_id_when_provided() {
        let record = content_record("src/lib.rs", "base", "alice", "bob");
        let json =
            conflict_record_to_json_with_id(&record, Some("cf-test"), &["cf-test.0".to_string()]);

        assert_eq!(json.id.as_deref(), Some("cf-test"));
        assert_eq!(json.atom_ids, vec!["cf-test.0"]);
    }

    #[test]
    fn conflict_json_omits_id_when_none() {
        let record = content_record("src/lib.rs", "base", "alice", "bob");
        let json = conflict_record_to_json(&record);

        assert!(json.id.is_none());
        assert!(json.atom_ids.is_empty());

        // Verify serialization omits the id field
        let json_str = serde_json::to_string(&json).expect("operation should succeed");
        assert!(
            !json_str.contains("\"id\""),
            "id should be omitted when None"
        );
    }

    /// bn-35mr (Prime-Invariant adjacent): when an FF-absorbed path no
    /// longer exists at the target epoch, `ff_apply_one_path` must remove
    /// it from the worktree even when it is currently a *dangling*
    /// symlink. The pre-fix `Path::exists()` guard follows symlinks and
    /// reports `false` for a broken link, leaving a stale symlink that the
    /// next merge snapshot re-injects as an untracked add — undoing the
    /// epoch deletion. `git reset --keep` / `git checkout` (the commands
    /// the gix migration replaced) removed it; `symlink_metadata().is_ok()`
    /// restores that behaviour.
    #[cfg(unix)]
    #[test]
    fn ff_apply_one_path_removes_dangling_symlink_for_deleted_path() {
        // Seeded commit contains README.md but NOT `gone.txt`, so
        // read_blob_at_path(target, "gone.txt") => Ok(None) (deleted at
        // target), exercising the Ok(None) deletion branch.
        let (_dir, root, oid) = maw_git::test_support::init_test_repo_with_commit();
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        let target_git: maw_git::GitOid = oid.parse().expect("parse oid");

        let link = root.join("gone.txt");
        std::os::unix::fs::symlink("does-not-exist-target", &link)
            .expect("create dangling symlink");
        // Precondition: the link is dangling — exists() (the old guard)
        // sees nothing, but symlink_metadata() (the fix) sees the link.
        assert!(!link.exists(), "symlink target must be absent (dangling)");
        assert!(
            link.symlink_metadata().is_ok(),
            "the symlink itself must exist"
        );

        ff_apply_one_path(
            &repo,
            None,
            "test-ws",
            &root,
            target_git,
            std::path::Path::new("gone.txt"),
        );

        assert!(
            link.symlink_metadata().is_err(),
            "dangling symlink at an epoch-deleted path must be removed",
        );
    }

    /// FF-absorb writes raw blobs directly and therefore bypasses
    /// `checkout_tree`'s LFS post-pass. It must smudge a target-commit pointer
    /// before materializing the path.
    #[test]
    fn ff_apply_one_path_smudges_lfs_pointer() {
        use maw_git::GitRepo as _;

        let (_dir, root, repo) = repo_with_lfs_attrs();
        let base = repo.rev_parse("HEAD").expect("resolve HEAD");
        let base_tree = repo.read_commit(base).expect("read HEAD").tree_oid;
        let real_content = b"FF absorb should materialize real LFS bytes\n".to_vec();
        let pointer = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write LFS pointer");
        let tree = repo
            .edit_tree(
                base_tree,
                &[maw_git::TreeEdit::Upsert {
                    path: "data.bin".to_owned(),
                    mode: maw_git::EntryMode::Blob,
                    oid: pointer,
                }],
            )
            .expect("edit target tree");
        let target = repo
            .create_commit(tree, &[base], "target", None)
            .expect("create target commit");
        let attrs = repo.load_gitattributes_at_commit(&target.to_string());

        ff_apply_one_path(
            &repo,
            attrs.as_ref(),
            "test-ws",
            &root,
            target,
            std::path::Path::new("data.bin"),
        );

        assert_eq!(
            std::fs::read(root.join("data.bin")).expect("read materialized path"),
            real_content
        );
    }

    /// A dirty file or symlink at an ancestor path conflicts with a stale
    /// descendant even though their path strings are not equal. Advancing the
    /// sibling would otherwise write through the ancestor or strand its bytes
    /// behind a HEAD that claims the descendant exists.
    #[cfg(unix)]
    #[test]
    fn ff_dirty_stale_conflict_detects_directory_file_prefix_collision() {
        use maw_git::GitRepo as _;

        let (dir, root, base_text) = maw_git::test_support::init_test_repo_with_commit();
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        let base: maw_git::GitOid = base_text.parse().expect("parse base");
        let base_tree = repo.read_commit(base).expect("read base").tree_oid;
        let blob = repo.write_blob(b"incoming\n").expect("write blob");
        let target_tree = repo
            .edit_tree(
                base_tree,
                &[maw_git::TreeEdit::Upsert {
                    path: "shape/file.txt".to_owned(),
                    mode: maw_git::EntryMode::Blob,
                    oid: blob,
                }],
            )
            .expect("edit target tree");
        let target = repo
            .create_commit(target_tree, &[base], "target", None)
            .expect("create target commit");

        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).expect("create outside directory");
        std::os::unix::fs::symlink(&outside, root.join("shape"))
            .expect("create dirty ancestor symlink");
        assert!(
            dirty_paths_in_workspace(&root)
                .expect("inspect dirty paths")
                .contains(Path::new("shape")),
            "fixture must expose the ancestor symlink as a dirty path"
        );

        let target_core = GitOid::new(&target.to_string()).expect("core target oid");
        let dirty = dirty_paths_in_workspace(&root).expect("inspect dirty paths");
        assert_eq!(
            ff_dirty_stale_conflict(&root, "test-ws", &target_core, &dirty),
            vec![PathBuf::from("shape/file.txt")],
            "a dirty ancestor must block a stale descendant path"
        );
        assert!(
            std::fs::read_dir(&outside)
                .expect("read outside")
                .next()
                .is_none(),
            "classification must not materialize through the symlink"
        );
    }

    /// Dirty-path inspection is a safety proof, not a best-effort diagnostic.
    /// An unreadable workspace must stop FF absorb instead of looking clean.
    #[test]
    fn dirty_paths_in_workspace_fails_closed_when_repo_cannot_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing-workspace");

        let error = dirty_paths_in_workspace(&missing)
            .expect_err("an unreadable workspace must not be classified as clean");

        assert!(
            error.to_string().contains("failed to open workspace"),
            "unexpected error: {error}"
        );
    }

    // -----------------------------------------------------------------------
    // bn-1ero: trunk_replay_content_matches must be filter-aware
    // -----------------------------------------------------------------------

    /// Repo with `*.bin` tracked as LFS via a committed `.gitattributes`, so
    /// `write_blob_with_path` (and therefore `trunk_replay_content_matches`)
    /// can resolve the clean-filter rule from HEAD.
    fn repo_with_lfs_attrs() -> (tempfile::TempDir, std::path::PathBuf, maw_git::GixRepo) {
        let (dir, root) = maw_git::test_support::init_test_repo();
        std::fs::write(
            root.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .expect("write .gitattributes");
        let _ = maw_git::test_support::commit_all(&root, "attrs");
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        (dir, root, repo)
    }

    /// The exact bn-1ero false-alarm case: `pre_bytes` is the smudged real
    /// content a dirty trunk file had on disk before the merge; `final_bytes`
    /// is the pointer text the (unmodified, committed-unchanged) path ended
    /// up with after replay. Byte-for-byte they differ, but they represent
    /// the *same* underlying content — the comparison must recognize that
    /// and report a match, so the bn-1xmk warning does not fire spuriously.
    #[test]
    fn trunk_replay_content_matches_treats_pointer_and_real_content_as_equal() {
        let (_dir, _root, repo) = repo_with_lfs_attrs();
        let real_content = b"same underlying content, two representations\n".to_vec();

        let pointer_oid = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write_blob_with_path");
        let pointer_bytes = repo.read_blob(pointer_oid).expect("read pointer blob");
        assert!(maw_lfs::looks_like_pointer(&pointer_bytes));

        assert!(
            trunk_replay_content_matches(
                &repo,
                Path::new("data.bin"),
                Some(&real_content),
                Some(&pointer_bytes),
            ),
            "real content and its own pointer stand-in must compare equal"
        );
        // Symmetric: order of pre/final shouldn't matter for this comparison.
        assert!(trunk_replay_content_matches(
            &repo,
            Path::new("data.bin"),
            Some(&pointer_bytes),
            Some(&real_content),
        ));
    }

    /// A genuine edit to the LFS file's real content must still be caught:
    /// this is the "do not weaken the real mismatch detection" requirement.
    /// `pre_bytes` here is different content from whatever `final_bytes`
    /// normalizes to, so the clean-filtered OIDs must differ.
    #[test]
    fn trunk_replay_content_matches_still_flags_genuine_content_edit() {
        let (_dir, _root, repo) = repo_with_lfs_attrs();
        let original = b"original committed content\n".to_vec();
        let edited = b"the user's genuinely different edit\n".to_vec();

        let pointer_oid = repo
            .write_blob_with_path(&original, "data.bin")
            .expect("write_blob_with_path");
        let pointer_bytes = repo.read_blob(pointer_oid).expect("read pointer blob");

        assert!(
            !trunk_replay_content_matches(
                &repo,
                Path::new("data.bin"),
                Some(&edited),
                Some(&pointer_bytes),
            ),
            "a genuine content edit must still be reported as a mismatch"
        );
    }

    // -----------------------------------------------------------------------
    // bn-34wr: append-only refusal message names the real config path
    // -----------------------------------------------------------------------

    #[test]
    fn append_only_refusal_names_consolidated_config_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".maw").join("manifold")).expect("mkdir");

        let violations = vec![(PathBuf::from("CHANGELOG.md"), "deleted")];
        let msg = append_only_refusal_message(root, &violations);

        assert!(
            msg.contains(".maw/manifold/config.toml"),
            "consolidated layout must name .maw/manifold/config.toml, got: {msg}"
        );
        assert!(
            !msg.contains("] append_only in .manifold/config.toml"),
            "must not fall back to the hardcoded V2 path, got: {msg}"
        );
    }

    #[test]
    fn append_only_refusal_names_v2_config_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        // No `.maw/manifold/` marker => LayoutFlavor::detect defaults to V2.

        let violations = vec![(PathBuf::from("CHANGELOG.md"), "deleted")];
        let msg = append_only_refusal_message(root, &violations);

        assert!(
            msg.contains(".manifold/config.toml"),
            "V2 layout must name .manifold/config.toml, got: {msg}"
        );
    }

    /// Presence vs. absence is always a mismatch, regardless of LFS status.
    #[test]
    fn trunk_replay_content_matches_absence_presence_asymmetry_always_mismatches() {
        let (_dir, _root, repo) = repo_with_lfs_attrs();
        let content = b"some content\n".to_vec();

        assert!(!trunk_replay_content_matches(
            &repo,
            Path::new("data.bin"),
            Some(&content),
            None,
        ));
        assert!(!trunk_replay_content_matches(
            &repo,
            Path::new("data.bin"),
            None,
            Some(&content),
        ));
        assert!(trunk_replay_content_matches(
            &repo,
            Path::new("data.bin"),
            None,
            None,
        ));
    }

    /// Non-LFS paths are unaffected: the clean filter is a no-op there, so
    /// the comparison reduces to the original raw-byte behavior.
    #[test]
    fn trunk_replay_content_matches_raw_compare_for_non_lfs_path() {
        let (_dir, _root, repo) = repo_with_lfs_attrs();
        let a = b"hello\n".to_vec();
        let b = b"world\n".to_vec();

        assert!(trunk_replay_content_matches(
            &repo,
            Path::new("plain.txt"),
            Some(&a),
            Some(&a),
        ));
        assert!(!trunk_replay_content_matches(
            &repo,
            Path::new("plain.txt"),
            Some(&a),
            Some(&b),
        ));
    }
}
