pub(crate) mod checks; // pub(crate): advance.rs uses committed_ahead_of_epoch (bn-8flz)
mod cross_target;
pub(crate) mod links;
pub(crate) mod lock;
pub(crate) mod preview;
pub(crate) mod rebase; // pub(crate): advance.rs uses rebase_workspace (bn-8flz)
pub(crate) mod sanity;
mod undo;

use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use tracing::instrument;

use maw_core::backend::WorkspaceBackend;
use maw_core::model::types::WorkspaceId;
use maw_core::refs as manifold_refs;
use maw_git::GitRepo as _;

use crate::format::OutputFormat;

use super::{MawConfig, get_backend, repo_root};

use checks::{
    SyncOutcome, committed_ahead_of_epoch, dirty_status_entries, format_dirty_paths,
    is_default_workspace, sync_worktree_to_epoch, sync_worktree_to_epoch_quiet,
    workspace_name_from_cwd,
};
use cross_target::cross_target_sync_risk;
pub use cross_target::refuse_cross_target;
use rebase::rebase_workspace;

/// Merge quarantines (`merge-quarantine-<id>`) are never synced (bn-2dyz).
fn is_quarantine(name: &str) -> bool {
    maw_core::merge::quarantine_id::merge_id_from_name(name).is_some()
}

pub use rebase::{
    RebaseConflict, RebaseConflicts, RebaseOutcome, delete_rebase_conflicts, read_rebase_conflicts,
};

// bn-8flz: rebase_workspace and committed_ahead_of_epoch are now pub(crate)
// (promoted from pub(super)) so advance.rs can access them via
// super::sync::rebase::rebase_workspace and super::sync::checks::committed_ahead_of_epoch
// respectively, without needing re-exports here.
// See crates/maw-cli/src/workspace/advance.rs.

/// A workspace that a sync leaves as it is, because it has open conflicts. All of it
/// is on stdout. One line goes to stderr too, for who reads only that (bn-mq6j).
///
/// If it is behind, it has uncommitted changes, or somebody changed such a file
/// and did not resolve it: else the sync would have replaced them (bn-1c0yx).
fn print_open_conflicts(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    state: &super::conflict_state::EffectiveConflictState,
    is_stale: bool,
) {
    let (is, from) = if is_stale {
        ("was not synced: it", " from an earlier sync")
    } else {
        ("is up to date, but", "")
    };
    let left = super::conflict_state::conflicts_in_files(root, ws_name, ws_path, state);
    let (what, next, paths) = if left.is_empty() {
        let commit = super::resolve_structured::commit_command(ws_name);
        let what = "has resolved conflicts that are not committed";
        (what.to_owned(), commit, state.unresolved_paths())
    } else {
        let what = format!("has {} unresolved conflict(s){from}", left.len());
        let next = format!("How to resolve them: maw ws conflicts {ws_name}");
        (what, next, left)
    };
    let head = format!("WARNING: Workspace '{ws_name}' {is} {what}");
    let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    eprintln!("{head}: {}. {next}", preview::name_some(&paths));
    println!("{head}:");
    for path in paths {
        println!("  - {path}");
    }
    println!("  {next}");
    if is_stale {
        println!("  Then: maw ws sync {ws_name}");
    }
    if let Some(command) = undo::possible(root, ws_name, ws_path) {
        println!("  Or go back to before that sync: {command}");
    }
}

/// Verify recorded conflict metadata against reality via the shared
/// effective-conflict-state helper and print [`STALE_CLEAR_NOTICE`] when a
/// stale sidecar (manual resolution committed) was cleared. Verification
/// failures are non-fatal — sync proceeds and just logs a warning.
///
/// Returns the effective conflict state so the caller can surface residual
/// conflicts without re-computing it.
///
/// [`STALE_CLEAR_NOTICE`]: super::conflict_state::STALE_CLEAR_NOTICE
fn report_cleared_stale_sidecar(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
) -> Option<super::conflict_state::EffectiveConflictState> {
    match super::conflict_state::effective_conflict_state(root, ws_name, ws_path) {
        Ok(state) => {
            if state.cleared_stale_sidecar {
                println!("{}", super::conflict_state::STALE_CLEAR_NOTICE);
            }
            Some(state)
        }
        Err(e) => {
            tracing::warn!(
                workspace = %ws_name,
                error = %e,
                "sync: could not verify effective conflict state"
            );
            None
        }
    }
}

/// Structured, machine-parseable result of a `maw ws sync` invocation (bn-mq6j item 4).
///
/// Enough for an agent to mechanically detect committed-conflict state
/// without scraping text output — the jj-style conflicts-are-data model
/// means sync always exits 0, even when it leaves the workspace conflicted,
/// so `conflict_count` / `conflicted_paths` are the machine-readable
/// substitute for a non-zero exit code.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncJsonOutput {
    /// Workspace that was synced (or would have been, for skip/refuse cases).
    pub workspace: String,
    /// One of: `no_epoch`, `not_found`, `default_skip`, `up_to_date`,
    /// `residual_conflicts`, `refused_data_loss`, `cross_target_skip`,
    /// `rebased`, `synced`, `undone`, `error`.
    pub action: String,
    /// Whether the workspace was behind the current epoch before this sync.
    pub stale: bool,
    /// Number of commits replayed onto the new epoch (0 unless `action ==
    /// "rebased"`).
    pub replayed: usize,
    /// Number of unresolved conflict-as-data entries in the workspace after
    /// this sync (including conflicts that predate this run).
    pub conflict_count: usize,
    /// Paths carrying unresolved conflict markers, if any.
    ///
    /// bn-20fp naming note: the merge sibling schema calls the equivalent field
    /// `conflict_files`; this pre-existing `conflicted_paths` name is retained
    /// for stability (bn-mq6j contract). New fields added below (`overlap_hint`)
    /// DO match the merge sibling schema's names.
    pub conflicted_paths: Vec<String>,
    /// bn-2cvx / bn-20fp: semantic-risk hint `{count, sample_paths}` when this
    /// sync's replay rode over paths the workspace itself also touches. Same
    /// field name and shape as the merge sibling entry's `overlap_hint`. Absent
    /// unless `action == "rebased"` and an overlap was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap_hint: Option<preview::OverlapHint>,
    /// Files that had an open conflict before this sync, and have none now: main
    /// stopped disagreeing (bn-1c0yx).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts_gone: Vec<String>,
    /// The command that takes the workspace back to before its last sync, if
    /// that replayed commits (bn-ohrj3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_command: Option<String>,
    /// With `action == "undone"`: the ref that has the state before the undo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_ref: Option<String>,
    /// Human-readable summary of what happened.
    pub message: String,
}

fn print_sync_json(output: &SyncJsonOutput) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(output)?);
    Ok(())
}

#[instrument]
/// # Errors
///
/// Returns an error if workspace synchronization fails.
pub fn sync(name: Option<&str>, all: bool, no_rebase: bool, format: OutputFormat) -> Result<()> {
    // bn-13rc: a rebasing sync mutates the workspace HEAD/worktree against the
    // current epoch. Acquire the repo-level epoch lock FIRST (ordering rule in
    // `crate::epoch_lock`), then let the per-workspace rebase lock be taken
    // deeper in the pipeline. `--no-rebase` is status-only (read-only) and must
    // NOT take the lock. Held via RAII across the whole (possibly multi-ws)
    // operation.
    // bn-2rnq: hold the lock AND the pre-mutation sibling snapshot together for
    // the rebasing path. `--no-rebase` is read-only — no lock, no audit.
    let audit_ctx = if no_rebase {
        None
    } else {
        let root = repo_root()?;
        // bn-hcbc8: refuse an unparseable config before any lock or mutation.
        super::require_manifold_config(&root, "maw ws sync")?;
        let lock = crate::epoch_lock::EpochLock::acquire(&root, "ws sync")?;
        let pre = super::invariant_audit::capture(&root);
        Some((root, lock, pre))
    };

    // Run the sync itself, then — before returning — verify no sibling's
    // committed work was orphaned. The dispatch prints its own output; the audit
    // adds the one-line proof to stderr and fails on a violation.
    if format == OutputFormat::Json {
        if all {
            sync_all_json(no_rebase)?;
        } else {
            let output = build_sync_json(name, no_rebase)?;
            print_sync_json(&output)?;
        }
    } else if all {
        sync_all(no_rebase)?;
    } else {
        sync_one_text(name, no_rebase)?;
    }

    if let Some((root, _lock, pre)) = &audit_ctx {
        // For a single-workspace sync the named workspace is the operand; for
        // `--all` every workspace is rebased, so there are no excluded operands
        // and the audit verifies each captured workspace was preserved.
        let subjects: Vec<&str> = name.filter(|_| !all).into_iter().collect();
        super::invariant_audit::finish(root, pre, &subjects, "ws sync")?;
    }

    Ok(())
}

/// Whether the workspace has open conflicts that a sync does not replace by those
/// it has with main now (bn-1c0yx): it is up to date, has uncommitted changes, or
/// a commit on top changed such a file and did not resolve it.
fn keeps_its_conflicts(
    root: &Path,
    ws_name: &str,
    state: &super::conflict_state::EffectiveConflictState,
    ws_path: &Path,
    is_stale: bool,
) -> bool {
    state.is_conflicted()
        && !(is_stale && links::can_replace(root, ws_name, ws_path, &state.unresolved_paths()))
}

/// `maw ws sync [<name>] --undo` (see [`mod@undo`]).
///
/// # Errors
///
/// Returns an error if there is nothing to undo, or if it was not undone.
pub fn undo_sync(name: Option<&str>, format: OutputFormat) -> Result<()> {
    let root = repo_root()?;
    let name = match name {
        Some(name) => name.to_owned(),
        None => workspace_name_from_cwd(&root, &std::env::current_dir()?),
    };
    let ws_id = WorkspaceId::new(&name).map_err(|e| anyhow::anyhow!("{e}"))?;
    super::refuse_quarantine_operand(&name, "maw ws sync")?;
    if is_default_workspace(&name) {
        anyhow::bail!(
            "Name the workspace whose sync to undo: '{name}' is the default workspace, which is never synced.\n  \
             Check: maw ws list"
        );
    }
    if !get_backend()?.exists(&ws_id) {
        anyhow::bail!("Workspace '{name}' not found.\n  Check: maw ws list");
    }
    // As in `sync`: nothing moves with a config that cannot be read (bn-hcbc8).
    super::require_manifold_config(&root, "maw ws sync --undo")?;
    let _lock = crate::epoch_lock::EpochLock::acquire(&root, "ws sync")?;
    let pre = super::invariant_audit::capture(&root);
    let output = undo::undo(&root, &name)?;
    if format == OutputFormat::Json {
        print_sync_json(&output)?;
    } else {
        println!("{}", output.message);
    }
    super::invariant_audit::finish(&root, &pre, &[&name], "ws sync")?;
    Ok(())
}

/// Sync a single workspace, printing plain-text progress (the historical
/// `maw ws sync <name>` behavior). Split out of [`sync`] so the JSON path
/// (`build_sync_json`) can share none of this printing.
fn sync_one_text(name: Option<&str>, no_rebase: bool) -> Result<()> {
    let root = repo_root()?;
    let backend = get_backend()?;

    // Get the current epoch
    let current_epoch = manifold_refs::read_epoch_current(&root)
        .map_err(|e| anyhow::anyhow!("Failed to read current epoch: {e}"))?;

    let Some(current_epoch) = current_epoch else {
        println!("No epoch ref set. Run `maw init` first.");
        return Ok(());
    };

    let workspace_name = name.map_or_else(
        || {
            let cwd = std::env::current_dir().unwrap_or_else(|_| root.clone());
            workspace_name_from_cwd(&root, &cwd)
        },
        ToString::to_string,
    );
    let ws_id = WorkspaceId::new(&workspace_name).map_err(|e| anyhow::anyhow!("{e}"))?;

    if is_default_workspace(&workspace_name) {
        print_default_sync_skip(&root, &workspace_name);
        return Ok(());
    }
    // bn-2dyz: never rebase a merge quarantine's candidate.
    super::refuse_quarantine_operand(&workspace_name, "maw ws sync")?;

    if !backend.exists(&ws_id) {
        println!("Workspace '{workspace_name}' not found.");
        return Ok(());
    }

    let ws_status = backend.status(&ws_id).map_err(|e| anyhow::anyhow!("{e}"))?;
    let ws_path = maw_core::model::layout::LayoutFlavor::detect_with_env(&root)
        .workspace_path(&root, &workspace_name);

    // bn-8zqz: verify recorded conflict metadata against reality REGARDLESS
    // of staleness — a manual resolution commit on a stale workspace must
    // still clear its stale sidecar (the old `!is_stale` guard blocked
    // legitimate clearing). Uses the same shared helper as the merge gate,
    // `ws conflicts`, and `resolve --list`, so all surfaces agree.
    //
    // bn-6xpz: reuse the returned state on the no-op path to surface any
    // residual committed conflicts instead of silently claiming "up to date".
    let conflict_state = report_cleared_stale_sidecar(&root, &workspace_name, &ws_path);
    if let Some(ref state) = conflict_state
        && keeps_its_conflicts(&root, &workspace_name, state, &ws_path, ws_status.is_stale)
    {
        print_open_conflicts(&root, &workspace_name, &ws_path, state, ws_status.is_stale);
        return Ok(());
    }

    if !ws_status.is_stale {
        println!("Workspace '{workspace_name}' is up to date.");
        return Ok(());
    }

    if let Some(active_change) = cross_target_sync_risk(
        &root,
        &workspace_name,
        ws_status.base_epoch.as_str(),
        current_epoch.as_str(),
    )? {
        println!(
            "Workspace '{workspace_name}' is behind current epoch, but that epoch tracks active change '{}' ({}) not yet on trunk.",
            active_change.change_id, active_change.change_branch
        );
        println!(
            "  Refusing to sync this unbound workspace to avoid pulling change-only commits into a trunk-targeted flow."
        );
        println!(
            "  To continue change work, create/use a change-bound workspace: maw ws create --change {} <name>",
            active_change.change_id
        );
        println!(
            "  To continue trunk-only work, keep this workspace on its current base and merge with --into default."
        );
        return Ok(());
    }

    // Safety: don't sync over committed work. If the workspace has commits not
    // yet in epoch (diverged after a concurrent merge), default behavior is to
    // rebase those commits onto the new epoch. With --no-rebase, refuse rather
    // than discard committed work — the destructive path is not silent.
    // NOTE: We compare against the workspace's *original* base epoch, not the
    // current epoch. The workspace HEAD is based on the old epoch, so comparing
    // against the new epoch would report 0 commits ahead (HEAD is behind it),
    // causing us to skip the rebase and fast-forward — silently dropping commits.
    match committed_ahead_of_epoch(&ws_path, &ws_status.base_epoch) {
        None => {
            // Could not determine commit count — refuse to sync to prevent data loss.
            println!(
                "WARNING: Could not determine committed work for '{workspace_name}' \
                 (git failed). Refusing to sync to avoid data loss."
            );
            println!("  Check workspace state manually, then retry.");
            return Ok(());
        }
        Some(ahead) if ahead > 0 => {
            if no_rebase {
                anyhow::bail!(
                    "Workspace '{workspace_name}' has {ahead} committed commit(s) ahead of epoch; \
                     --no-rebase would discard committed work.\n  \
                     Run `maw ws sync {workspace_name}` (default rebases) to replay them onto the \
                     new epoch, or destroy and recreate the workspace if you really want to drop \
                     these commits."
                );
            }
            rebase_workspace(
                &root,
                &workspace_name,
                ws_status.base_epoch.as_str(),
                current_epoch.as_str(),
                &ws_path,
                ahead,
                true,
                "sync",
            )?;
            return Ok(());
        }
        Some(_) => {}
    }

    println!("Workspace '{workspace_name}' is stale (behind main), syncing...");
    println!();

    // In the git worktree model, "syncing" means updating the worktree's
    // HEAD to point to the current epoch via detached checkout.
    // No CAS guard needed here: `maw ws sync` is user-initiated and the
    // ancestor-refusal pre-flight in sync_worktree_to_epoch_inner is the
    // relevant safety check for this path.
    sync_worktree_to_epoch(&root, &workspace_name, current_epoch.as_str(), None)?;

    println!();
    println!("Workspace synced successfully.");

    Ok(())
}

/// Sync a single workspace and return a [`SyncJsonOutput`] instead of
/// printing text. Shared by `ws sync --format json` (prints one object) and
/// `ws sync --all --format json` (collects one per stale workspace).
///
/// Mirrors [`sync_one_text`]'s branches exactly, but every rebase runs
/// without printing so no stray text lands on stdout/stderr ahead of the JSON
/// payload.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors sync_one_text's staleness/conflict branches 1:1; factoring them out would obscure the parity between the text and JSON paths"
)]
fn build_sync_json(name: Option<&str>, no_rebase: bool) -> Result<SyncJsonOutput> {
    let root = repo_root()?;
    let backend = get_backend()?;

    let current_epoch = manifold_refs::read_epoch_current(&root)
        .map_err(|e| anyhow::anyhow!("Failed to read current epoch: {e}"))?;

    let Some(current_epoch) = current_epoch else {
        return Ok(SyncJsonOutput {
            action: "no_epoch".to_string(),
            message: "No epoch ref set. Run `maw init` first.".to_string(),
            ..Default::default()
        });
    };

    let workspace_name = name.map_or_else(
        || {
            let cwd = std::env::current_dir().unwrap_or_else(|_| root.clone());
            workspace_name_from_cwd(&root, &cwd)
        },
        ToString::to_string,
    );
    let ws_id = WorkspaceId::new(&workspace_name).map_err(|e| anyhow::anyhow!("{e}"))?;

    super::refuse_quarantine_operand(&workspace_name, "maw ws sync")?;
    if is_default_workspace(&workspace_name) {
        let branch = MawConfig::load_or_warn(&root).branch().to_string();
        return Ok(SyncJsonOutput {
            workspace: workspace_name.clone(),
            action: "default_skip".to_string(),
            message: format!(
                "Workspace '{workspace_name}' is the default branch workspace (tracks '{branch}'); detached-epoch sync skipped."
            ),
            ..Default::default()
        });
    }

    if !backend.exists(&ws_id) {
        return Ok(SyncJsonOutput {
            workspace: workspace_name.clone(),
            action: "not_found".to_string(),
            message: format!("Workspace '{workspace_name}' not found."),
            ..Default::default()
        });
    }

    let ws_status = backend.status(&ws_id).map_err(|e| anyhow::anyhow!("{e}"))?;
    let ws_path = maw_core::model::layout::LayoutFlavor::detect_with_env(&root)
        .workspace_path(&root, &workspace_name);

    // bn-8zqz: verify (and, as a side effect, clear stale) conflict metadata
    // against reality, same as the text path.
    let conflict_state =
        super::conflict_state::effective_conflict_state(&root, &workspace_name, &ws_path).ok();

    if let Some(ref state) = conflict_state
        && keeps_its_conflicts(&root, &workspace_name, state, &ws_path, ws_status.is_stale)
    {
        let n = state.conflict_count();
        return Ok(SyncJsonOutput {
            workspace: workspace_name.clone(),
            action: "residual_conflicts".to_string(),
            stale: ws_status.is_stale,
            conflict_count: n,
            conflicted_paths: state
                .unresolved_paths()
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            undo_command: undo::possible(&root, &workspace_name, &ws_path),
            message: if ws_status.is_stale {
                format!(
                    "Workspace '{workspace_name}' was not synced: it has {n} unresolved conflict(s) from an earlier sync. Resolve: maw ws resolve {workspace_name} --list"
                )
            } else {
                format!(
                    "Workspace '{workspace_name}' is up to date, but has {n} unresolved conflict(s)."
                )
            },
            ..Default::default()
        });
    }

    if !ws_status.is_stale {
        return Ok(SyncJsonOutput {
            workspace: workspace_name.clone(),
            action: "up_to_date".to_string(),
            message: format!("Workspace '{workspace_name}' is up to date."),
            ..Default::default()
        });
    }

    if let Some(active_change) = cross_target_sync_risk(
        &root,
        &workspace_name,
        ws_status.base_epoch.as_str(),
        current_epoch.as_str(),
    )? {
        return Ok(SyncJsonOutput {
            workspace: workspace_name.clone(),
            action: "cross_target_skip".to_string(),
            stale: true,
            message: format!(
                "Workspace '{workspace_name}' is behind current epoch, but that epoch tracks active change '{}' ({}) not yet on trunk.",
                active_change.change_id, active_change.change_branch
            ),
            ..Default::default()
        });
    }

    match committed_ahead_of_epoch(&ws_path, &ws_status.base_epoch) {
        None => {
            return Ok(SyncJsonOutput {
                workspace: workspace_name.clone(),
                action: "refused_data_loss".to_string(),
                stale: true,
                message: format!(
                    "Could not determine committed work for '{workspace_name}' (git failed); refusing to sync to avoid data loss."
                ),
                ..Default::default()
            });
        }
        Some(ahead) if ahead > 0 => {
            if no_rebase {
                anyhow::bail!(
                    "Workspace '{workspace_name}' has {ahead} committed commit(s) ahead of epoch; \
                     --no-rebase would discard committed work.\n  \
                     Run `maw ws sync {workspace_name}` (default rebases) to replay them onto the \
                     new epoch, or destroy and recreate the workspace if you really want to drop \
                     these commits."
                );
            }
            // bn-20fp: compute the bn-2cvx overlap hint BEFORE the rebase
            // mutates the workspace — same field the merge sibling entry
            // carries, for schema consistency.
            let overlap_hint = maw_git::GixRepo::open(&ws_path)
                .and_then(|repo| repo.rev_parse("HEAD"))
                .ok()
                .and_then(|head| {
                    preview::compute_overlap_hint(
                        &root,
                        ws_status.base_epoch.as_str(),
                        head,
                        current_epoch.as_str(),
                    )
                });
            let outcome = rebase_workspace(
                &root,
                &workspace_name,
                ws_status.base_epoch.as_str(),
                current_epoch.as_str(),
                &ws_path,
                ahead,
                false,
                "sync",
            )?;
            let final_state =
                super::conflict_state::effective_conflict_state(&root, &workspace_name, &ws_path)
                    .ok();
            let (conflict_count, conflicted_paths) = final_state.map_or_else(
                || (outcome.conflicts, Vec::new()),
                |s| {
                    (
                        s.conflict_count(),
                        s.unresolved_paths()
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect(),
                    )
                },
            );
            return Ok(SyncJsonOutput {
                undo_command: undo::possible(&root, &workspace_name, &ws_path),
                recovery_ref: None,
                conflicts_gone: outcome
                    .gone
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect(),
                workspace: workspace_name,
                action: "rebased".to_string(),
                stale: true,
                replayed: outcome.replayed,
                conflict_count,
                conflicted_paths,
                message: if conflict_count > 0 {
                    format!(
                        "{} commit(s) replayed, {conflict_count} unresolved conflict(s) committed in this workspace.",
                        outcome.replayed
                    )
                } else {
                    format!("{} commit(s) replayed cleanly.", outcome.replayed)
                },
                overlap_hint,
            });
        }
        Some(_) => {}
    }

    // Quiet: stdout holds the JSON.
    sync_worktree_to_epoch_quiet(&root, &workspace_name, current_epoch.as_str())?;

    Ok(SyncJsonOutput {
        workspace: workspace_name.clone(),
        action: "synced".to_string(),
        stale: true,
        message: format!("Workspace '{workspace_name}' synced successfully."),
        ..Default::default()
    })
}

/// `ws sync --all --format json`: one [`SyncJsonOutput`] per stale
/// non-default workspace, emitted as a JSON array.
fn sync_all_json(no_rebase: bool) -> Result<()> {
    let backend = get_backend()?;

    let workspaces = backend.list().map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut results: Vec<SyncJsonOutput> = Vec::new();

    for ws in &workspaces {
        let name = ws.id.as_str();
        if !ws.state.is_stale() || is_default_workspace(name) || is_quarantine(name) {
            continue;
        }
        match build_sync_json(Some(name), no_rebase) {
            Ok(output) => results.push(output),
            Err(e) => results.push(SyncJsonOutput {
                workspace: name.to_string(),
                action: "error".to_string(),
                message: e.to_string(),
                ..Default::default()
            }),
        }
    }

    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}

/// Sync all workspaces at once
#[expect(
    clippy::too_many_lines,
    reason = "sync-all command aggregates per-workspace outcomes for reporting"
)]
fn sync_all(no_rebase: bool) -> Result<()> {
    let root = repo_root()?;
    let backend = get_backend()?;

    let current_epoch = manifold_refs::read_epoch_current(&root)
        .map_err(|e| anyhow::anyhow!("Failed to read current epoch: {e}"))?;

    let Some(current_epoch) = current_epoch else {
        println!("No epoch ref set. Run `maw init` first.");
        return Ok(());
    };

    let workspaces = backend.list().map_err(|e| anyhow::anyhow!("{e}"))?;

    if workspaces.is_empty() {
        println!("No workspaces found.");
        return Ok(());
    }

    let stale_count = workspaces
        .iter()
        .filter(|ws| {
            ws.state.is_stale()
                && !is_default_workspace(ws.id.as_str())
                && !is_quarantine(ws.id.as_str())
        })
        .count();

    if stale_count == 0 {
        println!("All {} workspace(s) are up to date.", workspaces.len());
        return Ok(());
    }

    println!(
        "Syncing {} stale workspace(s) of {} total...",
        stale_count,
        workspaces.len()
    );
    println!();

    let mut synced = 0;
    let mut rebased = 0;
    let mut skipped_with_work: Vec<String> = Vec::new();
    let mut skipped_cross_target: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for ws in &workspaces {
        if !ws.state.is_stale()
            || is_default_workspace(ws.id.as_str())
            || is_quarantine(ws.id.as_str())
        {
            continue;
        }

        let name = ws.id.as_str();

        // Per-workspace decision: rebase committed work by default; with
        // --no-rebase, skip workspaces with committed work (no destructive
        // reset). If git fails (None), treat as "has work" to prevent data
        // loss. Compare against the workspace's base epoch (not current
        // epoch) — see committed_ahead_of_epoch docs.
        let ws_path = maw_core::model::layout::LayoutFlavor::detect_with_env(&root)
            .workspace_path(&root, name);
        let ws_status = backend.status(&ws.id).map_err(|e| anyhow::anyhow!("{e}"))?;
        if super::conflict_state::effective_conflict_state(&root, name, &ws_path)
            .is_ok_and(|state| keeps_its_conflicts(&root, name, &state, &ws_path, true))
        {
            skipped_with_work.push(format!(
                "{name} (unresolved conflicts from an earlier sync \u{2014} maw ws resolve {name} --list)"
            ));
            continue;
        }
        let ahead_count = match committed_ahead_of_epoch(&ws_path, &ws_status.base_epoch) {
            None => {
                skipped_with_work.push(format!(
                    "{name} (could not determine commit count \u{2014} skipped for safety)"
                ));
                continue;
            }
            Some(ahead) if ahead > 0 => {
                if no_rebase {
                    skipped_with_work
                        .push(format!("{name} ({ahead} commit(s) ahead; --no-rebase)"));
                    continue;
                }
                Some(ahead)
            }
            Some(_) => None,
        };

        if let Some(active_change) = cross_target_sync_risk(
            &root,
            name,
            ws_status.base_epoch.as_str(),
            current_epoch.as_str(),
        )? {
            skipped_cross_target.push(format!(
                "{name} (epoch tracks active change '{}' / {})",
                active_change.change_id, active_change.change_branch
            ));
            continue;
        }

        if let Some(ahead) = ahead_count {
            match rebase_workspace(
                &root,
                name,
                ws_status.base_epoch.as_str(),
                current_epoch.as_str(),
                &ws_path,
                ahead,
                true,
                "sync-all",
            ) {
                Ok(_) => {
                    rebased += 1;
                }
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        } else {
            match sync_worktree_to_epoch(&root, name, current_epoch.as_str(), None) {
                Ok(_) => {
                    synced += 1;
                }
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
    }

    if !skipped_with_work.is_empty() {
        println!();
        let header = if no_rebase {
            "Skipped (committed work not yet merged; --no-rebase prevents replay):"
        } else {
            "Skipped (committed work not yet merged \u{2014} merge first):"
        };
        println!("{header}");
        for s in &skipped_with_work {
            println!("  - {s}");
        }
    }

    if !skipped_cross_target.is_empty() {
        println!();
        println!("Skipped (cross-target safety; active change epoch not yet on trunk):");
        for s in &skipped_cross_target {
            println!("  - {s}");
        }
    }

    let skipped_total = skipped_with_work.len() + skipped_cross_target.len();

    println!();
    println!(
        "Results: {} synced, {} rebased, {} already current, {} skipped, {} errors",
        synced,
        rebased,
        workspaces.len() - stale_count,
        skipped_total,
        errors.len()
    );

    if skipped_total > 0 {
        println!("Result: INCOMPLETE (safety skips detected; see skipped sections above).");
    }

    if !errors.is_empty() {
        println!();
        println!("Errors:");
        for err in &errors {
            println!("  - {err}");
        }
        anyhow::bail!(
            "sync --all failed for {} workspace(s); resolve listed errors and retry",
            errors.len()
        );
    }

    if skipped_total > 0 {
        anyhow::bail!(
            "sync --all incomplete: {skipped_total} workspace(s) were skipped by safety checks; merge or resolve them, then rerun maw ws sync --all"
        );
    }

    Ok(())
}

/// The default workspace tracks the configured branch and never does a
/// detached-epoch sync — explain why instead of silently no-oping.
fn print_default_sync_skip(root: &Path, workspace_name: &str) {
    let branch = MawConfig::load_or_warn(root).branch().to_string();
    println!("Workspace '{workspace_name}' is the default branch workspace (tracks '{branch}').");
    println!("Skipping detached-epoch sync for default workspace.");
}

/// bn-1abp: the stale-epoch warning is useful exactly once per maw
/// invocation. Agents reported it printing repeatedly — including while
/// running the exact `git add` / `git commit` remediation it recommends —
/// which turns a useful signal into noise. This process-local latch
/// guarantees AT MOST ONE stale-workspace warning block per maw process,
/// no matter how many code paths consult [`auto_sync_if_stale`].
static STALE_WARNING_EMITTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Returns `true` exactly once per process; afterwards always `false`.
fn claim_stale_warning_slot() -> bool {
    !STALE_WARNING_EMITTED.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// Auto-sync a stale workspace before running a git command in it.
///
/// In the git worktree model, this updates the worktree HEAD to the current epoch.
/// Returns `Ok(())` whether or not it was stale (idempotent).
///
/// This is how a workspace gets main's changes without asking for them
/// (bn-1gy5s): commits of its own are replayed, but only if that is clean and
/// nothing is uncommitted. A conflict waits for `maw ws sync`.
///
/// The stale-workspace WARNING blocks are emitted at most once per maw
/// process (bn-1abp) — repeated calls stay silent but still skip the sync.
///
/// # Concurrency (bn-29z8 Defect B)
///
/// This function runs as a pre-hook for every `maw exec <ws> -- git ...`
/// invocation. Worker agents batch parallel tool calls, so multiple `git add` /
/// `git commit` commands can be in-flight concurrently. The TOCTOU hazard:
///
/// - `is_stale` → true
/// - `committed_ahead_of_epoch` → 0  (captures HEAD = A)
/// - concurrent `git commit` lands; HEAD moves to B
/// - dirty check → clean  (HEAD = B, index = B)
/// - `sync_worktree_to_epoch` → checkout epoch  (B orphaned)
///
/// Fix: acquire the workspace rebase lock (try-lock only — never block the
/// user's command) BEFORE the ahead-check, capture HEAD under the lock, and
/// pass it as `expected_head_hex` to `sync_worktree_to_epoch`. The CAS check
/// inside that function re-reads HEAD immediately before the checkout and aborts
/// the sync if it moved, preserving the concurrent commit.
///
/// If the lock is already held (another maw process is rebasing this workspace),
/// skip the auto-sync — running the command against a stale workspace is safe.
///
/// Defect C (design): exec auto-sync continues to MUTATE (move HEAD). It
/// already prints what it does ("auto-syncing..."). The alternative — demoting
/// it to a notice — would break the common agent pattern of committing in a
/// stale workspace, so we keep mutation but make it race-safe with the lock+CAS.
///
/// # Errors
///
/// Returns an error if stale workspace synchronization fails.
#[expect(
    clippy::too_many_lines,
    reason = "bn-29z8: the lock+CAS guard adds necessary sequential steps; splitting would obscure the invariant"
)]
pub fn auto_sync_if_stale(name: &str, _path: &Path) -> Result<()> {
    // bn-2dyz: a quarantine is fixed in place at its recorded epoch
    // (`maw exec merge-quarantine-<id> -- ...`); never auto-rebase it.
    if is_default_workspace(name) || is_quarantine(name) {
        return Ok(());
    }

    let root = repo_root()?;
    let backend = get_backend()?;

    let Ok(ws_id) = WorkspaceId::new(name) else {
        return Ok(()); // Invalid name, skip
    };

    if !backend.exists(&ws_id) {
        return Ok(());
    }

    let ws_status = backend.status(&ws_id).map_err(|e| anyhow::anyhow!("{e}"))?;

    if !ws_status.is_stale {
        return Ok(());
    }

    let current_epoch = manifold_refs::read_epoch_current(&root)
        .map_err(|e| anyhow::anyhow!("Failed to read current epoch: {e}"))?;

    let Some(current_epoch) = current_epoch else {
        return Ok(());
    };

    // bn-29z8 Defect B: acquire the per-workspace rebase lock BEFORE reading
    // HEAD and performing the ahead-check. Try-lock only — if another process
    // holds the lock, skip the auto-sync rather than blocking the user's command.
    let ws_path =
        maw_core::model::layout::LayoutFlavor::detect_with_env(&root).workspace_path(&root, name);

    let lock = match lock::WorkspaceRebaseLock::try_acquire(&root, name) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            // Another maw process is rebasing this workspace. Skip auto-sync
            // — the command runs against the current (possibly stale) HEAD.
            // This is safe: the rebase will complete and the next invocation
            // will see the updated state.
            eprintln!(
                "note: auto-sync for workspace '{name}' skipped (workspace lock held by another process)"
            );
            return Ok(());
        }
        Err(e) => {
            // Lock infrastructure failure — skip auto-sync rather than fail
            // the user's command.
            tracing::warn!(
                workspace = %name,
                error = %e,
                "auto_sync_if_stale: failed to acquire workspace lock; skipping auto-sync"
            );
            return Ok(());
        }
    };

    // Under the lock: perform all checks and capture HEAD atomically.
    // Safety: never fast-forward over committed work. When the epoch advances
    // laterally (another workspace merged while this one has commits), the
    // workspace is stale AND has diverged commits, which must be replayed.
    // NOTE: Compare against base epoch, not current — see bn-18dj.
    let Some(ahead) = committed_ahead_of_epoch(&ws_path, &ws_status.base_epoch) else {
        drop(lock);
        if claim_stale_warning_slot() {
            eprintln!(
                "WARNING: Workspace '{name}' is behind main (another merge advanced repository state), \
                 but git could not determine commit count. Skipping auto-sync to preserve committed work."
            );
            eprintln!(
                "  The lead agent should merge this workspace: maw ws merge {name} --into default --message \"<msg>\""
            );
        }
        return Ok(());
    };

    if git_operation_in_progress(&ws_path) {
        eprintln!(
            "note: workspace '{name}' is behind main; not synced during a git \
             merge, rebase, cherry-pick, revert or bisect"
        );
        return Ok(());
    }

    if let Some(active_change) = cross_target_sync_risk(
        &root,
        name,
        ws_status.base_epoch.as_str(),
        current_epoch.as_str(),
    )? {
        drop(lock);
        if claim_stale_warning_slot() {
            eprintln!(
                "WARNING: Workspace '{name}' is behind current epoch, but epoch tracks active change '{}' ({}) not yet on trunk.",
                active_change.change_id, active_change.change_branch
            );
            eprintln!(
                "  Skipping auto-sync for this unbound workspace to avoid pulling change-only commits into trunk-targeted work."
            );
            eprintln!(
                "  Use a change-bound workspace instead: maw ws create --change {} <name>",
                active_change.change_id
            );
            eprintln!(
                "  If this workspace should stay trunk-only, continue without syncing and merge with --into default."
            );
        }
        return Ok(());
    }

    // Safety: don't auto-sync over uncommitted changes — warn and let the
    // command run against the stale workspace instead of blocking it entirely.
    let dirty_entries = dirty_status_entries(&ws_path).unwrap_or_default();
    if !dirty_entries.is_empty() {
        drop(lock);
        if claim_stale_warning_slot() {
            eprintln!(
                "WARNING: Workspace '{name}' is behind main, but has uncommitted changes. \
                 Skipping auto-sync to preserve uncommitted work."
            );
            eprintln!("{}", format_dirty_paths(&dirty_entries));
            eprintln!("  Commit or stash changes, then run: maw ws sync {name}");
        }
        return Ok(());
    }

    if ahead > 0 {
        // The epoch lock comes before the workspace's.
        drop(lock);
        return replay_before_command(&root, name, &ws_path);
    }

    // bn-29z8 Defect B (CAS): capture HEAD OID NOW, under the lock, AFTER all
    // the skip checks passed. This is the "expected" value for the CAS in
    // sync_worktree_to_epoch_inner. If a concurrent git commit lands between
    // here and the checkout (i.e. after we release the lock), the CAS detects
    // the move and skips the sync.
    //
    // Note: the lock guards against concurrent MAW processes; we cannot hold
    // the lock across the git subprocess (it may run maw itself). The CAS
    // provides the final safety net for the small window between lock release
    // and the actual checkout syscall.
    let expected_head_hex: Option<String> = {
        use maw_git::GitRepo as _;
        maw_git::GixRepo::open(&ws_path)
            .ok()
            .and_then(|repo| repo.rev_parse_opt("HEAD").ok().flatten())
            .map(|oid| format!("{oid}"))
    };

    // Release the lock before the checkout. The CAS guard in
    // sync_worktree_to_epoch_inner provides the remaining safety.
    drop(lock);

    eprintln!("Workspace '{name}' is behind main \u{2014} auto-syncing before running command...");

    let outcome = sync_worktree_to_epoch(
        &root,
        name,
        current_epoch.as_str(),
        expected_head_hex.as_deref(),
    )?;

    match outcome {
        SyncOutcome::Synced => {
            eprintln!("Workspace '{name}' synced. Proceeding with command.");
            if let Some(before) = expected_head_hex {
                print_changed_files(&ws_path, &before, current_epoch.as_str());
            }
            eprintln!();
        }
        SyncOutcome::SkippedHeadMoved => {
            // Already printed a "note: skipped" line inside sync_worktree_to_epoch.
            // The command proceeds against the now-current HEAD.
        }
    }

    Ok(())
}

/// The rest of [`auto_sync_if_stale`] for a workspace with commits of its own.
///
/// Whatever stands in the way, the user's command then runs on the workspace
/// as it is; `maw exec` reports a conflict or a failed replay right after this.
fn replay_before_command(root: &Path, name: &str, ws_path: &Path) -> Result<()> {
    // Not while an epoch mutation runs: it may be merging this workspace. The
    // next git command tries again.
    let Ok(Some(_epoch_lock)) = crate::epoch_lock::EpochLock::try_acquire(root, "exec auto-sync")
    else {
        return Ok(());
    };
    let Ok(Some(_lock)) = lock::WorkspaceRebaseLock::try_acquire(root, name) else {
        return Ok(());
    };
    // Everything again, now that it cannot change under us.
    let epoch = manifold_refs::read_epoch_current(root)?;
    let base = manifold_refs::read_ref(root, &manifold_refs::workspace_epoch_ref(name))?;
    let (Some(epoch), Some(base)) = (epoch, base) else {
        return Ok(());
    };
    if cross_target_sync_risk(root, name, base.as_str(), epoch.as_str())?.is_some() {
        return Ok(());
    }
    let ready = preview::current_standing(root, name, ws_path)
        .is_ok_and(|standing| standing.behind && standing.conflict.is_none())
        && super::conflict_state::effective_conflict_state(root, name, ws_path)
            .is_ok_and(|state| !keeps_its_conflicts(root, name, &state, ws_path, true))
        && dirty_status_entries(ws_path).is_ok_and(|dirty| dirty.is_empty());
    if !ready {
        return Ok(());
    }
    let Ok(replay) = rebase::replay(root, name, base.as_str(), epoch.as_str(), ws_path, false)
    else {
        return Ok(());
    };
    if !replay.conflicts().is_empty() {
        return Ok(());
    }
    if undo::was_undone(root, name, ws_path) {
        eprintln!(
            "note: workspace '{name}' is behind main, and is not synced because its last sync was undone.\n  \
             When you want main's changes: maw ws sync {name}"
        );
        return Ok(());
    }
    eprintln!(
        "Workspace '{name}' is behind main \u{2014} replaying its {} commit(s) onto it before running command...",
        replay.replayed
    );
    match rebase::move_to_replay(root, name, ws_path, &replay, false, "exec") {
        Ok(outcome) => {
            eprintln!("Workspace '{name}' synced. Proceeding with command.");
            for path in outcome.gone {
                eprintln!("  No longer in conflict with main: {}", path.display());
            }
            print_changed_files(ws_path, &replay.head.to_string(), &replay.tip.to_string());
            if let Some(hint) =
                preview::compute_overlap_hint(root, base.as_str(), replay.head, epoch.as_str())
            {
                eprintln!("  {}", hint.advice());
            }
            eprintln!("  To go back to before this sync: {}", undo::command(name));
        }
        Err(e) => eprintln!("WARNING: {e:#}\n  Proceeding with command."),
    }
    eprintln!();
    Ok(())
}

/// Tell the agent which files a sync before its command changed on disk.
fn print_changed_files(ws_path: &Path, before: &str, after: &str) {
    let changed = || -> Result<Vec<String>> {
        let repo = maw_git::GixRepo::open(ws_path)?;
        let paths =
            super::ff_absorb::compute_ff_changed_paths(&repo, &before.parse()?, &after.parse()?)?;
        Ok(paths.iter().map(|p| p.display().to_string()).collect())
    };
    match changed() {
        Ok(paths) if !paths.is_empty() => eprintln!(
            "  {} file(s) changed, re-read them before editing: {}",
            paths.len(),
            preview::name_some(&paths)
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "could not list the files a sync changed"),
    }
}

/// The conflict line for the workspace whose top directory is `ws_path`, after a
/// commit there. `None` in the middle of a rebase and the like, which makes one
/// commit after the other.
///
/// # Errors
///
/// Returns an error if the replay onto main fails.
pub fn conflict_after_commit(root: &Path, ws_path: &Path) -> Result<Option<String>> {
    let name = workspace_name_from_cwd(root, ws_path);
    if git_operation_in_progress(ws_path) {
        return Ok(None);
    }
    preview::conflict_line(root, &name, ws_path)
}

/// Whether git is in the middle of an operation that goes over several
/// commands. It has HEAD where it needs it, often with a clean worktree.
pub(crate) fn git_operation_in_progress(ws_path: &Path) -> bool {
    const STATE: [&str; 6] = [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ];
    maw_git::GixRepo::open(ws_path)
        .is_ok_and(|repo| STATE.iter().any(|name| repo.git_dir().join(name).exists()))
}

#[cfg(test)]
mod tests {
    /// bn-1abp: the stale-warning latch fires exactly once per process.
    /// (No other unit test in this binary touches the latch; the
    /// integration-level guarantee — one warning per `maw` invocation —
    /// is covered in tests/sync.rs.)
    #[test]
    fn stale_warning_slot_claims_exactly_once() {
        assert!(
            super::claim_stale_warning_slot(),
            "first claim should win the slot"
        );
        assert!(
            !super::claim_stale_warning_slot(),
            "second claim must lose the slot"
        );
        assert!(!super::claim_stale_warning_slot());
    }
}
