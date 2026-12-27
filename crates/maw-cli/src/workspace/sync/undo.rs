//! `maw ws sync <name> --undo`: back to before the last sync (bn-ohrj3).
//!
//! A sync that replays commits first puts the old ones on a recovery ref, and
//! writes down where the workspace was. That record is in the git directory of
//! the worktree: it goes when the workspace goes, and a new workspace of the
//! same name does not find it.
//!
//! The record counts as long as the workspace is based on what that sync put it
//! on: until its next sync. A merge of the workspace does not move it, and main
//! keeps what was merged.

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use maw_core::model::layout::LayoutFlavor;
use maw_core::model::types::GitOid as CoreOid;
use maw_core::refs as manifold_refs;
use maw_git::{GitOid, GitRepo as _, GixRepo};
use serde::{Deserialize, Serialize};

use super::checks::refuse_hidden_changes;
use super::preview::record_path;
use super::rebase::{Replay, lock_workspace, record_rebase_op, refuse_uncommitted};
use super::{SyncJsonOutput, git_operation_in_progress};
use crate::workspace::materialize_verify::{MaterializeOp, verify_clean_materialization};
use crate::workspace::merge::{report_kept_paths, shell_quote_path};
use crate::workspace::resolve_structured::{legacy_sidecar_path, structured_sidecar_path};
use crate::workspace::working_copy::write_json_atomic;

const RECORD_FILE: &str = "maw-last-sync.json";

/// What says which conflicts a workspace has open, and since when.
fn conflict_files(root: &Path, ws_name: &str) -> [PathBuf; 3] {
    [
        structured_sidecar_path(root, ws_name),
        legacy_sidecar_path(root, ws_name),
        record_path(root, ws_name),
    ]
}

/// The contents of the [`conflict_files`]: `None` for one that is not there.
type Conflicts = [Option<String>; 3];

fn read_conflicts(root: &Path, ws_name: &str) -> Result<Conflicts> {
    let mut contents = Conflicts::default();
    for (content, file) in contents.iter_mut().zip(conflict_files(root, ws_name)) {
        *content = match std::fs::read_to_string(file) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            read => Some(read?),
        };
    }
    Ok(contents)
}

fn write_conflicts(root: &Path, ws_name: &str, contents: &Conflicts) -> Result<()> {
    for (content, file) in contents.iter().zip(conflict_files(root, ws_name)) {
        if let Some(content) = content {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(file, content)?;
        } else if let Err(e) = std::fs::remove_file(file)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(e.into());
        }
    }
    Ok(())
}

/// The last sync of a workspace that replayed commits.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LastSync {
    /// HEAD and base epoch of the workspace before it,
    head: String,
    base: String,
    /// and after it.
    tip: String,
    epoch: String,
    /// The conflicts that were open before it.
    #[serde(default)]
    conflicts: Conflicts,
    /// It was undone: HEAD and base epoch are the former ones again.
    #[serde(default)]
    undone: bool,
}

impl LastSync {
    /// Whether the workspace is where this sync, or its undo, left it.
    ///
    /// HEAD and base epoch move one after the other. If that was interrupted,
    /// HEAD is on the replayed commits and the base is still, or again, the old
    /// one: as far as an undo goes, the workspace is synced.
    fn is_here(&self, repo: &GixRepo, base: &str) -> bool {
        let has_tip = || {
            let (Ok(tip), Ok(head)) = (self.tip.parse(), repo.rev_parse("HEAD")) else {
                return false;
            };
            repo.is_ancestor(tip, head).unwrap_or(false)
        };
        if self.undone {
            base == self.base && !has_tip()
        } else {
            base == self.epoch || base == self.base && has_tip()
        }
    }
}

/// Written before anything moves, with what will be and what is. Which of them
/// counts is up to where the workspace is, so a sync or an undo that fails
/// changes nothing here, and one that works needs no second write.
fn write(repo: &GixRepo, will_be: LastSync, is: Option<LastSync>) -> Result<()> {
    let records: Vec<LastSync> = std::iter::once(will_be).chain(is).collect();
    write_json_atomic(&repo.git_dir().join(RECORD_FILE), &records)
}

fn base_of(root: &Path, ws_name: &str) -> Option<CoreOid> {
    manifold_refs::read_ref(root, &manifold_refs::workspace_epoch_ref(ws_name))
        .ok()
        .flatten()
}

/// The last sync, if the workspace is where that, or its undo, left it.
fn last_sync(root: &Path, ws_name: &str, repo: &GixRepo) -> Option<LastSync> {
    let raw = std::fs::read(repo.git_dir().join(RECORD_FILE)).ok()?;
    let records: Vec<LastSync> = serde_json::from_slice(&raw).ok()?;
    let base = base_of(root, ws_name)?;
    records
        .into_iter()
        .find(|last| last.is_here(repo, base.as_str()))
}

/// The command that undoes the last sync of a workspace.
pub fn command(ws_name: &str) -> String {
    format!("maw ws sync {ws_name} --undo")
}

/// [`command`], if there is a sync that it would undo.
pub fn possible(root: &Path, ws_name: &str, ws_path: &Path) -> Option<String> {
    let last = last_sync(root, ws_name, &GixRepo::open(ws_path).ok()?)?;
    (!last.undone).then(|| command(ws_name))
}

/// Whether the workspace is behind because somebody undid its sync. Then maw
/// does not sync it again by itself.
pub fn was_undone(root: &Path, ws_name: &str, ws_path: &Path) -> bool {
    GixRepo::open(ws_path)
        .ok()
        .and_then(|repo| last_sync(root, ws_name, &repo))
        .is_some_and(|last| last.undone)
}

/// Make sure that a sync can be undone, before it moves anything.
pub fn prepare(root: &Path, repo: &GixRepo, ws_name: &str, replay: &Replay) -> Result<()> {
    let keep = || -> Result<()> {
        repo.keep_commit(ws_name, replay.head)?;
        let synced = LastSync {
            head: replay.head.to_string(),
            base: replay.old_epoch().to_owned(),
            tip: replay.tip.to_string(),
            epoch: replay.new_epoch().to_owned(),
            conflicts: read_conflicts(root, ws_name)?,
            undone: false,
        };
        write(repo, synced, last_sync(root, ws_name, repo))
    };
    keep().map_err(|e| {
        anyhow::anyhow!(
            "Workspace '{ws_name}' was not synced: its commits as they are now could not be kept for an undo ({e:#}).\n  \
             Nothing changed. Check: maw doctor\n  \
             Then retry: maw ws sync {ws_name}"
        )
    })
}

/// Take a workspace back to where it was before its last sync.
///
/// Refuses, with the workspace as it is, if it has uncommitted changes. Commits
/// made after the sync leave the workspace, and stay on a recovery ref.
pub fn undo(root: &Path, ws_name: &str) -> Result<SyncJsonOutput> {
    let ws_path = &LayoutFlavor::detect_with_env(root).workspace_path(root, ws_name);
    let _lock = lock_workspace(root, ws_name)?;
    let repo = GixRepo::open(ws_path)?;
    let Some(last) = last_sync(root, ws_name, &repo).filter(|last| !last.undone) else {
        bail!(
            "Workspace '{ws_name}' has no sync to undo. Only its last sync can be undone, and only if that replayed commits.\n  \
             Earlier states of its commits: maw ws recover {ws_name}"
        );
    };
    if git_operation_in_progress(ws_path) {
        bail!(
            "The sync of workspace '{ws_name}' was not undone: git is in the middle of a merge, rebase, cherry-pick, revert or bisect there.\n  \
             Check: git -C {} status",
            shell_quote_path(ws_path)
        );
    }
    refuse_uncommitted(ws_name, ws_path, "undoing its last sync")?;
    refuse_hidden_changes(
        root,
        ws_name,
        ws_path,
        MaterializeOp::Rebase,
        &command(ws_name),
    )?;

    let old: GitOid = last.head.parse()?;
    let now = repo.rev_parse("HEAD")?;
    let tip: GitOid = last.tip.parse()?;
    // Reads them all, so nothing moves if git has deleted one.
    let restored = repo.walk_commits(last.base.parse()?, old, true)?.len();
    let later = if repo.is_ancestor(tip, now).unwrap_or(false) {
        repo.walk_commits(tip, now, true)?
    } else {
        Vec::new()
    };
    let kept = repo.keep_commit(ws_name, now)?;
    let undone = LastSync {
        undone: true,
        ..last.clone()
    };
    write(&repo, undone, Some(last.clone())).map_err(|e| {
        anyhow::anyhow!(
            "The sync of workspace '{ws_name}' was not undone, nothing changed: could not record it ({e:#}).\n  \
             Check: {}",
            shell_quote_path(repo.git_dir())
        )
    })?;

    move_back(root, ws_name, ws_path, &repo, now, old, &last)?;

    if let Ok(ws_id) = maw_core::model::types::WorkspaceId::new(ws_name) {
        record_rebase_op(
            root,
            ws_name,
            &ws_id,
            &last.epoch,
            &last.base,
            &now.to_string(),
            &last.head,
            0,
            0,
            "sync-undo",
        );
    }

    let short = |oid: &str| oid[..12].to_owned();
    let mut message = format!(
        "Workspace '{ws_name}' is back to before its last sync: {restored} commit(s) on {}.",
        short(&last.base)
    );
    let recovery_ref = kept.map(|kept| kept.ref_name);
    if let Some(recovery_ref) = &recovery_ref {
        let _ = write!(message, "\n  The state until now is kept: {recovery_ref}");
        if !later.is_empty() {
            let _ = write!(
                message,
                "\n  {} commit(s) made after the sync are only there. To take them over: git -C {} cherry-pick {}..{}",
                later.len(),
                shell_quote_path(ws_path),
                short(&last.tip),
                short(&now.to_string()),
            );
        }
    }
    let _ = write!(
        message,
        "\n  It is behind main again, and `maw exec` does not sync it. When you want to: maw ws sync {ws_name}"
    );
    Ok(SyncJsonOutput {
        workspace: ws_name.to_owned(),
        action: "undone".to_owned(),
        stale: true,
        recovery_ref,
        message,
        ..Default::default()
    })
}

/// The epoch ref, then HEAD, then the files. The old files with the synced HEAD
/// would look as if the workspace had reverted main's changes, and a merge would
/// take that. In this order the workspace is behind from the moment HEAD moves:
/// if maw is killed then, main's changes are uncommitted changes of a workspace
/// that is behind, as after a killed sync, and nothing merges it.
fn move_back(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    repo: &GixRepo,
    now: GitOid,
    old: GitOid,
    last: &LastSync,
) -> Result<()> {
    let epoch_ref = manifold_refs::workspace_epoch_ref(ws_name);
    let before = manifold_refs::read_ref(root, &epoch_ref)?;
    manifold_refs::write_ref(root, &epoch_ref, &CoreOid::new(&last.base)?)?;
    if let Err(e) = repo.set_head_detached_cas(now, old) {
        if let Some(before) = before {
            manifold_refs::write_ref(root, &epoch_ref, &before)?;
        }
        bail!(
            "The sync of workspace '{ws_name}' was not undone, nothing changed: its HEAD could not be moved ({e}).\n  \
             Retry: {}",
            command(ws_name),
        );
    }
    if let Err(e) = maw::fp!("FP_SYNC_UNDO_AFTER_HEAD") {
        bail!("failpoint FP_SYNC_UNDO_AFTER_HEAD: {e}");
    }
    let report = repo.checkout_tree_report(old, ws_path).map_err(|e| {
        anyhow::anyhow!(
            "The commits of workspace '{ws_name}' are back to before its last sync, but not all of its files ({e}).\n  \
             To finish: git -C {} restore --source=HEAD --staged --worktree :/",
            shell_quote_path(ws_path)
        )
    })?;
    report_kept_paths(
        ws_path,
        ws_name,
        "epoch",
        &report.kept(),
        None,
        &old.to_string(),
    );
    write_conflicts(root, ws_name, &last.conflicts).map_err(|e| {
        anyhow::anyhow!(
            "Workspace '{ws_name}' is back to before its last sync, but not the record of its open conflicts ({e:#}).\n  \
             If it had some: maw ws sync {ws_name}"
        )
    })?;
    verify_clean_materialization(root, ws_name, ws_path, MaterializeOp::Rebase);
    Ok(())
}
