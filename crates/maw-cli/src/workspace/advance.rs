//! `maw ws advance <name>` — rebase a persistent workspace onto the latest epoch.
//!
//! Persistent workspaces can survive across epoch advances. When the mainline
//! epoch advances, a persistent workspace becomes stale. `maw ws advance` rebases
//! the workspace's changes (committed OR uncommitted) onto the new epoch.
//!
//! ## Algorithm (bn-8flz — orphan-safe choke-point)
//!
//! 1. Check that the workspace is persistent (mode = persistent).
//! 2. Get the workspace's current base epoch from `refs/manifold/epoch/ws/<name>`.
//! 3. Get the current epoch from `refs/manifold/epoch/current`.
//! 4. If already up-to-date, exit early.
//! 5. Detect committed-ahead work: count commits in `base_epoch..HEAD`.
//!    - If N > 0: route through `rebase_workspace_run` (the guarded sync replay
//!      path, which refuses a dirty workspace and names the files). This is
//!      the same path `maw ws sync` uses and is guarded by the bn-20sa
//!      never-abandon guard + oplog.
//!    - If N == 0: snapshot uncommitted changes, native `checkout_detach` to
//!      the new epoch (fast-forward), then 3-way merge the snapshot onto it
//!      (bn-k02to). No orphan risk here.
//! 6. Update the per-workspace epoch ref.
//! 7. Report conflicts if any (working-copy-preserving — left as markers).
//!
//! The fix closes the bn-8flz orphan bug: previously, step 5 was missing
//! entirely — `checkout_to(new_epoch)` ran unconditionally over committed work.

use std::path::Path;

use anyhow::{Context, Result, bail};
use maw_git::GitRepo as _;
use serde::Serialize;

use crate::format::OutputFormat;
use maw_core::model::types::{BaseEpoch, WorkspaceMode};
use maw_core::refs as manifold_refs;

use super::advance_conflicts::{self, AdvanceConflictEntry, AdvanceConflictRecord};
use super::sync::rebase::{
    RebaseConflict, RebaseConflicts, rebase_workspace_for_advance, write_rebase_conflicts,
};
use super::working_copy::{
    SnapshotRef, SnapshotReplayResult, WorkingCopyConflict, checkout_in_place,
    clean_snapshotted_working_copy, cleanup_snapshot, local_edits_of_deleted_paths, merge_in_place,
    plan_in_place, replay_snapshot_three_way, snapshot_base, snapshot_working_copy_preserving_tree,
};
use super::{DEFAULT_WORKSPACE, metadata, repo_root, workspace_path};

// ---------------------------------------------------------------------------
// Conflict info
// ---------------------------------------------------------------------------

/// Type alias preserving the original name for backward compatibility.
pub type AdvanceConflict = WorkingCopyConflict;

/// Result of a `maw ws advance` operation.
#[derive(Clone, Debug, Serialize)]
pub struct AdvanceResult {
    /// Name of the workspace that was advanced.
    pub workspace: String,
    /// Old base epoch (OID before advance).
    pub old_epoch: String,
    /// New base epoch (OID after advance).
    pub new_epoch: String,
    /// Whether the advance completed without conflicts.
    pub success: bool,
    /// Files with conflicts (empty on success).
    pub conflicts: Vec<AdvanceConflict>,
    /// Ref pinning the uncommitted files as they were before the advance.
    /// Set only when there were conflicts replaying them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_ref: Option<String>,
    /// Human-readable summary message.
    pub message: String,
    /// bn-2rnq: Prime-Invariant audit result. Omitted when the audit is
    /// disabled (`invariant.audit = false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant: Option<super::invariant_audit::AuditReport>,
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

/// Run `maw ws advance <name>`.
///
/// Rebases committed or uncommitted changes onto the latest epoch (a workspace
/// with both is refused: commit first).
/// Reports conflicts as structured data if they occur.
///
/// bn-8flz: the orphan bug was that committed-ahead commits were silently
/// overwritten by `checkout_to(new_epoch)`. Fixed by detecting committed work
/// and routing through `rebase_workspace_run` (the guarded sync path).
#[allow(clippy::too_many_lines)]
pub fn advance(name: &str, format: OutputFormat) -> Result<()> {
    if name == DEFAULT_WORKSPACE {
        bail!(
            "Cannot advance the default workspace — it is always up to date.\n  \
             The default workspace is updated automatically during merge."
        );
    }

    let root = repo_root()?;
    // bn-13rc: advance rewrites the per-workspace epoch ref and (for
    // committed-ahead work) replays through the guarded rebase path — take the
    // repo-level epoch lock first, held until this function returns.
    let _epoch_lock = crate::epoch_lock::EpochLock::acquire(&root, "ws advance")?;
    // bn-2rnq: snapshot sibling HEADs before rebasing this workspace.
    let invariant_pre = super::invariant_audit::capture(&root);
    let ws_path = workspace_path(name)?;

    if !ws_path.exists() {
        bail!(
            "Workspace '{name}' not found at {}.\n  \
             Check existing workspaces: maw ws list",
            ws_path.display()
        );
    }

    // Read metadata — advance only works for persistent workspaces.
    let meta = metadata::read(&root, name)
        .with_context(|| format!("Failed to read metadata for workspace '{name}'"))?;

    if meta.mode != WorkspaceMode::Persistent {
        bail!(
            "Workspace '{name}' is ephemeral (the default mode).\n  \
             Only persistent workspaces can be advanced.\n  \
             \n  To create a persistent workspace: maw ws create --from main <name> --persistent\n  \
             To advance a persistent workspace after epoch change: maw ws advance <name>"
        );
    }

    // Read the workspace's *base* epoch from the epoch ref (not HEAD, which may
    // be ahead due to committed-ahead commits). This is the same ref that `sync`
    // uses for committed_ahead_of_epoch: see bn-18dj for why HEAD is wrong here.
    let old_epoch = {
        let epoch_ref = manifold_refs::workspace_epoch_ref(name);
        match manifold_refs::read_ref(&root, &epoch_ref)
            .with_context(|| format!("Failed to read epoch ref for workspace '{name}'"))?
        {
            Some(oid) => oid.as_str().to_owned(),
            None => {
                // No per-workspace epoch ref (pre-migration workspace or first
                // advance). Fall back to HEAD so advance still works.
                get_worktree_head(&ws_path)
                    .with_context(|| format!("Failed to get HEAD of workspace '{name}'"))?
            }
        }
    };

    // Get the current epoch from refs/manifold/epoch/current.
    let current_epoch =
        manifold_refs::read_epoch_current(&root).with_context(|| "Failed to read current epoch")?;

    let Some(current_epoch) = current_epoch else {
        bail!(
            "No epoch ref found. Run `maw init` to initialize the repository.\n  \
             Then retry: maw ws advance {name}"
        );
    };

    // Already up to date?
    if old_epoch == current_epoch.as_str() {
        let report = super::invariant_audit::finish(&root, &invariant_pre, &[name], "ws advance")?;
        let conflicts = unresolved_conflicts(&root, name, &ws_path)?;
        // Not a success while an earlier advance is unresolved (bn-ss681): a
        // caller that retries must not take "nothing to do" for "all is well".
        if !conflicts.is_empty() {
            return finish_with_conflicts(
                &AdvanceResult {
                    workspace: name.to_owned(),
                    old_epoch: old_epoch.clone(),
                    new_epoch: old_epoch,
                    success: false,
                    message: format!(
                        "Workspace '{name}' is already at the current epoch, but has {} unresolved conflict(s).",
                        conflicts.len()
                    ),
                    conflicts,
                    recovery_ref: recorded_recovery_ref(&ws_path)?,
                    invariant: report.is_enabled().then_some(report),
                },
                format,
            );
        }
        if format == OutputFormat::Json {
            let result = AdvanceResult {
                workspace: name.to_owned(),
                old_epoch: old_epoch.clone(),
                new_epoch: old_epoch,
                success: true,
                conflicts: vec![],
                recovery_ref: None,
                message: format!("Workspace '{name}' is already at the current epoch."),
                invariant: report.is_enabled().then_some(report),
            };
            println!("{}", format.serialize(&result)?);
        } else {
            println!("Workspace '{name}' is already at the current epoch.");
            println!("  Epoch: {}...", &current_epoch.as_str()[..12]);
            println!();
            println!("Nothing to do.");
        }
        return Ok(());
    }

    let new_epoch = current_epoch.as_str().to_owned();
    let old_short = &old_epoch[..12.min(old_epoch.len())];
    let new_short = &new_epoch[..12.min(new_epoch.len())];

    if !matches!(format, OutputFormat::Json) {
        println!("Advancing workspace '{name}'...");
        println!("  From epoch: {old_short}...");
        println!("  To epoch:   {new_short}...");
        println!();
    }

    // bn-8flz: detect committed-ahead work BEFORE any HEAD movement.
    //
    // If the workspace has commits beyond its base epoch, route through
    // `rebase_workspace_run` — the same guarded path used by `maw ws sync`.
    // This path: (a) replays committed commits onto new_epoch, (b) refuses if
    // there are uncommitted changes on top, (c) writes
    // oplog + epoch ref, (d) applies the bn-20sa never-abandon guard.
    //
    // Previously this check did not exist, so `checkout_to(new_epoch)` ran
    // unconditionally, orphaning committed commits while printing "successfully."
    let base_epoch_typed =
        BaseEpoch::new(&old_epoch).map_err(|e| anyhow::anyhow!("invalid base epoch: {e}"))?;
    let committed_ahead =
        super::sync::checks::committed_ahead_of_epoch(&ws_path, &base_epoch_typed)
            .unwrap_or(u32::MAX); // treat "can't determine" as "has work" → rebase path

    // A conflict without markers, or an advance that did not finish, must be
    // settled first on this path too (bn-ss681): committing the file is not a
    // decision, and once replayed it looks like ordinary work. Committed
    // conflict markers do not stop a rebase: they are carried along, and
    // reported below.
    if committed_ahead > 0
        && let Some(record) = advance_conflicts::read(&ws_path)
            .map_err(|e| anyhow::anyhow!("Cannot read the conflict state of '{name}': {e:#}"))?
    {
        bail!(
            "Workspace '{name}' has unresolved conflict(s) from an earlier advance; nothing was changed.\n\
             {}  Then retry: maw ws advance {name}",
            advance_conflicts::instructions(name, &record)
        );
    }

    if committed_ahead > 0 {
        // Committed-ahead path: route through rebase_workspace_run.
        // This replays committed commits ONTO new_epoch using the structured
        // merge engine. It refuses a dirty workspace before changing anything.
        if !matches!(format, OutputFormat::Json) {
            println!("  Workspace has {committed_ahead} committed commit(s) ahead of base epoch.");
            println!("  Replaying commits onto new epoch via rebase...");
            println!();
        }

        let kept_before = super::kept::current(&ws_path)?;
        let outcome = rebase_workspace_for_advance(
            &root,
            name,
            &old_epoch,
            &new_epoch,
            &ws_path,
            committed_ahead,
            !matches!(format, OutputFormat::Json),
        )
        // One message, not a context chain: the cause names the dirty files
        // and how to fix them, and only the outermost context is printed.
        .map_err(|e| {
            anyhow::anyhow!("Failed to rebase workspace '{name}' onto new epoch: {e:#}")
        })?;

        // Epoch ref is updated by rebase_workspace_run. The rebase records its
        // conflicts and carries on; report them (bn-1c98f).
        let report = super::invariant_audit::finish(&root, &invariant_pre, &[name], "ws advance")?;
        let mut conflicts = unresolved_conflicts(&root, name, &ws_path)?;
        // Directories or files this advance kept in place of the epoch's
        // entry (bn-k8848), reported as on the path without commits.
        for c in super::kept::current(&ws_path)? {
            let path = c.path.display().to_string();
            if !kept_before.iter().any(|b| b.path == c.path)
                && !conflicts.iter().any(|x| x.path == path)
            {
                conflicts.push(WorkingCopyConflict {
                    path,
                    conflict_type: "directory_change".to_owned(),
                    type_conflict: None,
                });
            }
        }
        if !conflicts.is_empty() || outcome.conflicts > 0 {
            return finish_with_conflicts(
                &AdvanceResult {
                    workspace: name.to_owned(),
                    old_epoch: old_epoch.clone(),
                    new_epoch: new_epoch.clone(),
                    success: false,
                    message: format!(
                        "Workspace '{name}' advanced (with rebase) from epoch {old_short}... to {new_short}... with {} conflict(s).",
                        conflicts.len().max(outcome.conflicts)
                    ),
                    conflicts,
                    recovery_ref: None,
                    invariant: report.is_enabled().then_some(report),
                },
                format,
            );
        }
        let message = format!(
            "Workspace '{name}' advanced (with rebase) from epoch {old_short}... to {new_short}... successfully."
        );
        let result = AdvanceResult {
            workspace: name.to_owned(),
            old_epoch: old_epoch.clone(),
            new_epoch: new_epoch.clone(),
            success: true,
            conflicts: vec![],
            recovery_ref: None,
            message,
            invariant: report.is_enabled().then_some(report),
        };
        match format {
            OutputFormat::Json => println!("{}", format.serialize(&result)?),
            OutputFormat::Text => print_advance_text(&result),
            OutputFormat::Pretty => print_advance_pretty(&result),
        }
        return Ok(());
    }

    // Fast-forward path (0 committed-ahead): snapshot uncommitted changes, then
    // native checkout_detach to the new epoch, then replay snapshot.
    // This is safe: with 0 committed-ahead, moving HEAD to new_epoch cannot
    // orphan anything.

    // A conflict from an earlier operation must be settled first: a replay on
    // top would nest markers, and would replace the snapshot and the record
    // that the unresolved files depend on.
    let state = super::conflict_state::effective_conflict_state(&root, name, &ws_path)
        .map_err(|e| anyhow::anyhow!("Cannot read the conflict state of '{name}': {e:#}"))?;
    if state.is_conflicted() {
        bail!(
            "Workspace '{name}' has {} unresolved conflict(s); nothing was changed.\n  \
             Resolve them first: maw ws resolve {name} --list\n  \
             Then retry: maw ws advance {name}",
            state.conflict_count()
        );
    }
    super::resolve_structured::clear_conflict_sidecars(&root, name)?;

    // Step 1: Snapshot uncommitted changes (stash create + pinned ref), and
    // record that an advance is under way before anything changes.
    let snapshot = snapshot_working_copy_preserving_tree(&ws_path, &root, name)
        .with_context(|| format!("Failed to snapshot workspace '{name}' before advance"))?;
    let pin = begin_advance(&root, &ws_path, name, snapshot.as_ref(), &new_epoch)?;
    // bn-1v7b5: update in place when possible, so that a file the new epoch
    // leaves alone is never touched: another program may write to it now.
    let in_place = advance_in_place(&ws_path, snapshot.as_ref(), &new_epoch)
        .inspect_err(|e| tracing::warn!("in-place update failed, replaying instead: {e:#}"))
        .unwrap_or_default();
    if let Some(snapshot) = &snapshot
        && in_place.is_none()
    {
        clean_snapshotted_working_copy(&ws_path, snapshot).map_err(|e| {
            anyhow::anyhow!(
                "Failed to clear workspace '{name}' for the advance: {e:#}\n  \
                 Your uncommitted files are preserved at {}\n  \
                 Next: maw ws resolve {name} --list",
                pin.as_deref().unwrap_or(&snapshot.ref_name)
            )
        })?;
    }

    // The merge base for the replay is the commit the snapshot was taken on:
    // that is HEAD, which can lag the epoch ref. Read it before anything moves.
    let anchor = snapshot
        .as_ref()
        .map_or_else(|| Ok(old_epoch.clone()), |s| snapshot_base(&ws_path, s))?;

    // Step 2: Native checkout_detach to the new epoch (no shell-out, bn-8flz).
    // bn-13aze: it keeps directories holding ignored or untracked content
    // where the new epoch has a file; they are reported after the replay.
    let kept_directories = if let Some(done) = &in_place {
        done.report.kept()
    } else {
        let repo = maw_git::GixRepo::open(&ws_path)
            .with_context(|| format!("Failed to open repo for advance of workspace '{name}'"))?;
        let epoch_oid = repo
            .rev_parse(&new_epoch)
            .with_context(|| format!("Failed to resolve new epoch '{new_epoch}'"))?;
        match repo.checkout_detach(epoch_oid, &ws_path) {
            Ok(report) => report.kept(),
            Err(e) => {
                // Checkout failed. The snapshot ref is preserved for recovery.
                // bn-13aze: one restore command per path that works as
                // printed (the old `git stash apply <oid>` hint could not:
                // the snapshot is not a stash commit).
                if let Some(ref snap) = snapshot {
                    super::merge::report_unreplayed_snapshot(
                        &ws_path,
                        name,
                        &snap.oid,
                        pin.as_deref(),
                    );
                }
                return Err(anyhow::anyhow!(
                    "Failed to checkout new epoch in workspace '{name}': {e}\n  \
                     Next: maw ws resolve {name} --list"
                ));
            }
        }
    };

    // Update the per-workspace epoch ref to the new epoch.
    // Silent failure leaves a stale ref → downstream misreports state (bn-3pkx).
    if let Ok(oid) = maw_core::model::types::GitOid::new(&new_epoch) {
        let epoch_ref = manifold_refs::workspace_epoch_ref(name);
        if let Err(e) = manifold_refs::write_ref(&root, &epoch_ref, &oid) {
            tracing::warn!(
                workspace = %name,
                epoch_ref = %epoch_ref,
                oid = %oid,
                error = %e,
                "failed to update workspace epoch ref after advance — downstream commands may see a stale epoch"
            );
        }
    }

    // Step 3: Replay the snapshot if there was one, merging every file that
    // the new epoch also changed (bn-k02to).
    let replayed = if snapshot.is_none()
        && in_place
            .as_ref()
            .is_none_or(|done| done.contested.is_empty())
    {
        Ok(vec![])
    } else {
        replay_dirty_files(
            &ws_path,
            name,
            snapshot.as_ref(),
            in_place.as_ref(),
            pin.as_deref(),
            &anchor,
            &new_epoch,
        )
    };

    // bn-13aze: the kept directories the epoch changed are directory_change
    // conflicts (the user's directory on disk, the epoch's file committed).
    let kept = super::merge::report_kept_paths(
        &ws_path,
        name,
        "epoch",
        &kept_directories,
        Some(&anchor),
        &new_epoch,
    );
    let mut conflicts = replayed?;
    // bn-k8848: a kept path has its own record, which stops a merge that would
    // change the epoch's entry there. It needs no accepting here: that would
    // make deleting the epoch's entry the only way to merge. If its record
    // cannot be read, it is recorded as a conflict of this advance.
    let in_force = super::kept::current(&ws_path).unwrap_or_default();
    let mut protected = Vec::new();
    for path in kept {
        let recorded = in_force.iter().any(|c| c.path == path);
        let path = path.display().to_string();
        // The replay may already have reported the same clash.
        if conflicts.iter().any(|c| c.path == path) {
            continue;
        }
        if recorded {
            protected.push(path.clone());
        }
        conflicts.push(WorkingCopyConflict {
            path,
            conflict_type: "directory_change".to_owned(),
            type_conflict: None,
        });
    }

    finish_advance(
        &root,
        &ws_path,
        name,
        &anchor,
        &new_epoch,
        pin.as_deref(),
        &conflicts,
        &protected,
    );
    let success = conflicts.is_empty();
    let recovery_ref = if success { None } else { pin };

    let message = if success {
        format!(
            "Workspace '{name}' advanced from epoch {old_short}... to {new_short}... successfully."
        )
    } else {
        format!(
            "Workspace '{name}' advanced from {old_short}... to {new_short}... with {} conflict(s).\n  \
             Resolve conflicts in {}, then continue working.",
            conflicts.len(),
            ws_path.display()
        )
    };

    let report = super::invariant_audit::finish(&root, &invariant_pre, &[name], "ws advance")?;
    let result = AdvanceResult {
        workspace: name.to_owned(),
        old_epoch: old_epoch.clone(),
        new_epoch: new_epoch.clone(),
        success,
        conflicts,
        recovery_ref,
        message,
        invariant: report.is_enabled().then_some(report),
    };

    match format {
        OutputFormat::Json => {
            println!("{}", format.serialize(&result)?);
        }
        OutputFormat::Text => {
            print_advance_text(&result);
        }
        OutputFormat::Pretty => {
            print_advance_pretty(&result);
        }
    }

    if !success {
        // Propagate conflict as non-zero exit for script use.
        bail!("Advance completed with conflicts. Resolve them before continuing.");
    }

    Ok(())
}

/// Print a result with conflicts and fail, so that scripts see it too.
fn finish_with_conflicts(result: &AdvanceResult, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", format.serialize(result)?),
        OutputFormat::Text => print_advance_text(result),
        OutputFormat::Pretty => print_advance_pretty(result),
    }
    bail!(
        "Workspace '{0}' has unresolved conflicts.\n  \
         Resolve them: maw ws resolve {0} --list",
        result.workspace
    )
}

/// Every unresolved conflict of the workspace, from the same evidence that
/// `ws merge` and `ws status` use.
fn unresolved_conflicts(
    root: &Path,
    name: &str,
    ws_path: &Path,
) -> Result<Vec<WorkingCopyConflict>> {
    use maw_core::model::conflict::Conflict;

    // Read before the state, which clears a sidecar that is out of date.
    let tree = super::resolve_structured::read_conflict_tree_sidecar(root, name);
    let state = super::conflict_state::effective_conflict_state(root, name, ws_path)
        .map_err(|e| anyhow::anyhow!("Cannot read the conflict state of '{name}': {e:#}"))?;
    let record = advance_conflicts::read(ws_path)?;
    Ok(state
        .unresolved_paths()
        .into_iter()
        .map(|path| {
            let shown = path.display().to_string();
            let recorded = record
                .iter()
                .flat_map(|r| &r.conflicts)
                .find(|c| c.path == shown)
                .map(|c| c.conflict_type.clone());
            let conflict_type = recorded.unwrap_or_else(|| {
                match tree.as_ref().and_then(|t| t.conflicts.get(&path)) {
                    Some(Conflict::ModifyDelete { .. }) => "delete_mod_conflict",
                    _ => "content",
                }
                .to_owned()
            });
            WorkingCopyConflict {
                path: shown,
                conflict_type,
                type_conflict: None,
            }
        })
        .collect())
}

fn recorded_recovery_ref(ws_path: &Path) -> Result<Option<String>> {
    Ok(advance_conflicts::read(ws_path)?.and_then(|r| r.recovery_ref))
}

// ---------------------------------------------------------------------------
// Replay of uncommitted files
// ---------------------------------------------------------------------------

/// Before an advance changes anything: pin the snapshot under
/// `refs/manifold/recovery/<ws>/` (the snapshot ref has a fixed name, so the
/// next advance or merge would overwrite it) and write the `interrupted`
/// record that keeps the workspace out of merges until the advance is done.
/// Returns the pin. On failure the workspace is left as it was.
fn begin_advance(
    root: &Path,
    ws_path: &Path,
    name: &str,
    snapshot: Option<&SnapshotRef>,
    new_epoch: &str,
) -> Result<Option<String>> {
    let pin = snapshot.and_then(|s| super::merge::pin_recovery_ref_from_oid(root, name, &s.oid));
    let recorded = if snapshot.is_some() && pin.is_none() {
        Err(anyhow::anyhow!("could not pin the uncommitted files"))
    } else {
        advance_conflicts::write(
            ws_path,
            &AdvanceConflictRecord::interrupted(new_epoch, pin.clone()),
        )
    };
    if let Err(e) = recorded {
        if snapshot.is_some() {
            // Taking the snapshot staged everything; nothing else has changed.
            if let Ok(repo) = maw_git::GixRepo::open(ws_path)
                && let Err(e) = repo.unstage_all()
            {
                tracing::warn!("failed to unstage after a refused advance: {e}");
            }
            drop_snapshot(root, name, pin.as_deref());
        }
        bail!(
            "Cannot advance workspace '{name}': {e:#}. No file was changed.\n  Check: maw doctor"
        );
    }
    Ok(pin)
}

/// Delete the snapshot ref and the recovery pin of a snapshot no one needs.
fn drop_snapshot(root: &Path, name: &str, pin: Option<&str>) {
    if let Err(e) = cleanup_snapshot(root, name) {
        tracing::warn!("failed to clean up snapshot ref: {e}");
    }
    if let Some(pin) = pin
        && let Err(e) = manifold_refs::delete_ref(root, pin)
    {
        tracing::warn!("failed to clean up recovery pin {pin}: {e}");
    }
}

/// An advance that updated the worktree in place (bn-1v7b5).
struct InPlaceAdvance {
    /// The commit the workspace was at.
    anchor: String,
    /// The files still to be merged.
    contested: Vec<std::path::PathBuf>,
    report: maw_git::CheckoutReport,
}

/// Move the workspace from HEAD to `new_epoch` in place; `None` if a file
/// needs the snapshot replay. See [`plan_in_place`].
fn advance_in_place(
    ws_path: &Path,
    snapshot: Option<&SnapshotRef>,
    new_epoch: &str,
) -> Result<Option<InPlaceAdvance>> {
    let anchor = maw_git::GixRepo::open(ws_path)
        .and_then(|repo| repo.rev_parse("HEAD"))
        .map_err(|e| anyhow::anyhow!("resolve HEAD of {}: {e}", ws_path.display()))?
        .to_string();
    let Some(plan) = plan_in_place(ws_path, snapshot, &anchor, new_epoch)? else {
        return Ok(None);
    };
    let (contested, report) = checkout_in_place(ws_path, &anchor, new_epoch, None, plan)?;
    Ok(Some(InPlaceAdvance {
        anchor,
        contested,
        report,
    }))
}

/// Merge the snapshotted uncommitted files onto the checked-out `new_epoch`
/// and report the conflicts. The snapshot stays pinned at `pin`.
fn replay_dirty_files(
    ws_path: &Path,
    name: &str,
    snapshot: Option<&SnapshotRef>,
    in_place: Option<&InPlaceAdvance>,
    pin: Option<&str>,
    anchor: &str,
    new_epoch: &str,
) -> Result<Vec<WorkingCopyConflict>> {
    let label = "epoch (current)";
    let replayed = match (in_place, snapshot) {
        (Some(done), _) => merge_in_place(
            ws_path,
            snapshot,
            &done.anchor,
            new_epoch,
            &done.contested,
            label,
            name,
        ),
        (None, Some(snapshot)) => {
            replay_snapshot_three_way(ws_path, snapshot, anchor, new_epoch, label, name)
        }
        (None, None) => Ok(SnapshotReplayResult::Clean),
    }
    .and_then(|r| {
        let deleted = snapshot.map_or_else(
            || Ok(Vec::new()),
            |s| local_edits_of_deleted_paths(ws_path, s, anchor, new_epoch),
        )?;
        Ok((r, deleted))
    });
    let (result, deleted_in_epoch) = match replayed {
        Ok(r) => r,
        Err(e) => {
            let Some(snapshot) = snapshot else {
                bail!(
                    "Workspace '{name}' is at the new epoch, but a file edited during the \
                     advance could not be merged: {e:#}\n  \
                     Next: maw ws resolve {name} --list"
                );
            };
            super::merge::report_unreplayed_snapshot(ws_path, name, &snapshot.oid, pin);
            bail!(
                "Workspace '{name}' is at the new epoch, but its uncommitted changes could not \
                 be replayed: {e:#}\n  They are preserved at {}\n  \
                 Next: maw ws resolve {name} --list",
                pin.unwrap_or(&snapshot.ref_name)
            );
        }
    };

    let mut conflicts = match result {
        SnapshotReplayResult::Clean => vec![],
        SnapshotReplayResult::Conflicts(c) => c,
    };
    // The user edited a file the epoch deleted: theirs stays on disk.
    let mut kept_edits = Vec::new();
    for path in deleted_in_epoch {
        let shown = path.display().to_string();
        if !conflicts.iter().any(|c| c.path == shown) {
            conflicts.push(WorkingCopyConflict {
                path: shown.clone(),
                conflict_type: "delete_mod_conflict".to_owned(),
                type_conflict: None,
            });
            kept_edits.push(shown);
        }
    }
    if !conflicts.is_empty() {
        report_replay_conflicts(ws_path, name, snapshot, pin, &conflicts, &kept_edits);
    }
    Ok(conflicts)
}

/// Record the outcome in place of the `interrupted` record.
///
/// Every conflict stays unresolved for `ws merge`, `ws status` and `ws list`:
/// a file where the marker scan finds markers goes to the rebase sidecar,
/// which clears itself once they are gone; every other one to the advance
/// record, which only the user clears. If the outcome cannot be recorded, the
/// `interrupted` record stays, so the workspace is still refused. The
/// `protected` paths have a record of their own (see [`super::kept`]).
#[allow(clippy::too_many_arguments)]
fn finish_advance(
    root: &Path,
    ws_path: &Path,
    name: &str,
    old_epoch: &str,
    new_epoch: &str,
    pin: Option<&str>,
    conflicts: &[WorkingCopyConflict],
    protected: &[String],
) {
    let unresolved: Vec<WorkingCopyConflict> = conflicts
        .iter()
        .filter(|c| !protected.contains(&c.path))
        .cloned()
        .collect();
    match record_outcome(root, ws_path, name, old_epoch, new_epoch, pin, &unresolved) {
        Ok(record) => {
            if !record.conflicts.is_empty() {
                eprintln!(
                    "  {} conflict(s) have no conflict markers:",
                    record.conflicts.len()
                );
                eprint!("{}", advance_conflicts::instructions(name, &record));
            }
            if conflicts.is_empty() {
                drop_snapshot(root, name, pin);
            }
        }
        Err(e) => {
            eprintln!(
                "  WARNING: could not record the outcome of the advance: {e:#}\n  \
                 `maw ws merge {name}` refuses until you have checked the workspace and accept it:\n    \
                 maw ws resolve {name} --accept-current -- ."
            );
        }
    }
}

fn record_outcome(
    root: &Path,
    ws_path: &Path,
    name: &str,
    old_epoch: &str,
    new_epoch: &str,
    pin: Option<&str>,
    conflicts: &[WorkingCopyConflict],
) -> Result<AdvanceConflictRecord> {
    // The same scan that later decides whether the sidecar is still current.
    let scanned = if conflicts.is_empty() {
        Vec::new()
    } else {
        super::resolve::find_conflicted_files(ws_path)?
    };
    let (marked, unmarked): (Vec<_>, Vec<_>) = conflicts
        .iter()
        .partition(|c| scanned.iter().any(|p| p == Path::new(&c.path)));
    if !marked.is_empty() {
        let sidecar = RebaseConflicts {
            conflicts: marked
                .iter()
                .map(|c| RebaseConflict {
                    path: c.path.clone(),
                    original_commit: new_epoch.to_owned(),
                    base: None,
                    ours: None,
                    theirs: None,
                })
                .collect(),
            rebase_from: old_epoch.to_owned(),
            rebase_to: new_epoch.to_owned(),
        };
        write_rebase_conflicts(root, name, &sidecar)?;
    }
    let record = AdvanceConflictRecord {
        epoch: new_epoch.to_owned(),
        recovery_ref: pin.map(ToOwned::to_owned),
        conflicts: unmarked
            .iter()
            .map(|c| AdvanceConflictEntry {
                path: c.path.clone(),
                conflict_type: c.conflict_type.clone(),
            })
            .collect(),
    };
    advance_conflicts::write(ws_path, &record)?;
    Ok(record)
}

/// Tell the user (on stderr, so JSON stdout stays parseable) what each
/// conflict left on disk and how to pick a side.
fn report_replay_conflicts(
    ws_path: &Path,
    name: &str,
    snapshot: Option<&SnapshotRef>,
    pin: Option<&str>,
    conflicts: &[WorkingCopyConflict],
    kept_edits: &[String],
) {
    let quote = |p: &str| super::merge::shell_quote_path(Path::new(p));
    // None: every conflict is with an edit made during the advance, and has
    // markers.
    let snapshot_oid = snapshot.map_or("", |s| s.oid.as_str());
    let (typed, plain): (Vec<_>, Vec<_>) =
        conflicts.iter().partition(|c| c.type_conflict.is_some());
    if !typed.is_empty() {
        super::merge::report_replay_type_conflicts(
            &typed,
            name,
            "epoch",
            ws_path,
            pin,
            snapshot_oid,
            "To keep what is on disk, accept it with the command below.",
        );
    }
    if !plain.is_empty() {
        eprintln!();
        eprintln!(
            "  WARNING: {} file(s) with uncommitted changes in '{name}' conflict with the new epoch:",
            plain.len()
        );
        for c in &plain {
            eprintln!("    [{:>20}] {}", c.conflict_type, c.path);
            if kept_edits.contains(&c.path) {
                eprintln!("      the epoch deleted this file; your edited version is on disk");
                eprintln!(
                    "      take the deletion: maw exec {name} -- rm -f -- {}",
                    quote(&c.path)
                );
            } else if c.conflict_type == "delete_mod_conflict" {
                eprintln!("      you deleted this file; the epoch changed it");
                eprintln!(
                    "      keep your deletion: maw exec {name} -- rm -f -- {}",
                    quote(&c.path)
                );
            } else if !advance_conflicts::has_markers(&ws_path.join(&c.path)) {
                eprintln!("      cannot be merged as text; the epoch's version is on disk");
                eprintln!(
                    "      take yours: git -C {} --literal-pathspecs restore --source={} --worktree -- {}",
                    super::merge::shell_quote_path(ws_path),
                    snapshot_oid,
                    quote(&c.path)
                );
            }
        }
        eprintln!();
        eprintln!("  To resolve files with conflict markers (pick one):");
        eprintln!("    maw ws resolve {name} --list          # list conflicted files");
        eprintln!("    maw ws resolve {name} --keep epoch    # keep the epoch's version");
        eprintln!("    maw ws resolve {name} --keep {name}    # keep your version");
        eprintln!("    maw ws resolve {name} --keep both     # keep both sides");
    }
    let Some(snapshot) = snapshot else {
        return;
    };
    eprintln!();
    eprintln!("  Your files as they were before the advance are preserved:");
    if let Some(r) = pin {
        eprintln!("    maw ws recover --ref {r} --show <path>");
    } else {
        eprintln!(
            "    git -C {} show {}:<path>",
            super::merge::shell_quote_path(ws_path),
            snapshot.oid
        );
    }
    eprintln!();
}

// ---------------------------------------------------------------------------
// Git helpers
// ---------------------------------------------------------------------------

/// Get the HEAD OID of a worktree (the workspace's current base epoch).
fn get_worktree_head(ws_path: &Path) -> Result<String> {
    let repo = maw_git::GixRepo::open(ws_path)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", ws_path.display()))?;
    let oid = repo
        .rev_parse("HEAD")
        .map_err(|e| anyhow::anyhow!("rev_parse HEAD failed: {e}"))?;
    Ok(oid.to_string())
}

// ---------------------------------------------------------------------------
// Output formatters
// ---------------------------------------------------------------------------

fn print_advance_text(result: &AdvanceResult) {
    println!("{}", result.message);
    println!();
    if result.conflicts.is_empty() {
        println!("Next: maw exec {} -- <command>", result.workspace);
    } else {
        println!("Conflicts:");
        for c in &result.conflicts {
            println!("  [{:>20}] {}", c.conflict_type, c.path);
        }
        println!();
        println!(
            "Next: resolve each conflict (maw ws resolve {} --list), then continue working.",
            result.workspace
        );
    }
}

fn print_advance_pretty(result: &AdvanceResult) {
    let (green, yellow, bold, gray, reset) =
        ("\x1b[32m", "\x1b[33m", "\x1b[1m", "\x1b[90m", "\x1b[0m");

    if result.success {
        println!("{green}✓{reset} {bold}Advance complete{reset}");
        println!("{}", result.message);
        println!();
        println!(
            "{gray}Next: maw exec {} -- <command>{reset}",
            result.workspace
        );
    } else {
        println!("{yellow}⚠ Advance completed with conflicts{reset}");
        println!("{}", result.message);
        println!();
        println!("{bold}Conflicts:{reset}");
        for c in &result.conflicts {
            println!("  {yellow}[{:>20}]{reset} {}", c.conflict_type, c.path);
        }
        println!();
        println!(
            "Next: resolve each conflict ({bold}maw ws resolve {} --list{reset}), then continue working.",
            result.workspace
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advance_result_success_serialize() {
        let r = AdvanceResult {
            workspace: "my-ws".to_owned(),
            old_epoch: "a".repeat(40),
            new_epoch: "b".repeat(40),
            success: true,
            conflicts: vec![],
            recovery_ref: None,
            message: "Advanced successfully.".to_owned(),
            invariant: None,
        };
        let json = serde_json::to_string(&r).expect("operation should succeed");
        assert!(json.contains("\"success\":true"));
        assert!(json.contains("\"conflicts\":[]"));
    }

    #[test]
    fn advance_result_conflict_serialize() {
        let r = AdvanceResult {
            workspace: "my-ws".to_owned(),
            old_epoch: "a".repeat(40),
            new_epoch: "b".repeat(40),
            success: false,
            conflicts: vec![AdvanceConflict {
                path: "src/main.rs".to_owned(),
                conflict_type: "content".to_owned(),
                type_conflict: None,
            }],
            recovery_ref: None,
            message: "Conflicts detected.".to_owned(),
            invariant: None,
        };
        let json = serde_json::to_string(&r).expect("operation should succeed");
        assert!(json.contains("\"success\":false"));
        assert!(json.contains("\"conflict_type\":\"content\""));
        assert!(json.contains("\"path\":\"src/main.rs\""));
    }
}
