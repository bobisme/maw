//! What main's changes would do to a workspace that is behind (bn-1gy5s).
//!
//! A merge, or anything else that moves the epoch, never writes to a workspace
//! that is not part of it. Instead maw replays the workspace's commits onto the
//! new epoch without moving anything ([`super::rebase::replay`]) and records
//! whether that is clean or which paths conflict. The workspace gets the
//! changes with its own next operation: `maw ws sync`, its own merge, or
//! `maw exec <ws> -- git ...`.
//!
//! The record (`artifacts/ws/<name>/replay.json`) is a cache. It counts only
//! for the HEAD, base and epoch it names, otherwise the replay is done again;
//! a missing or unreadable record is not an error. A replay always starts from
//! the workspace's own commits, so conflicts do not nest, and one that main
//! took back is gone.
//!
//! That holds for a workspace that was synced and has conflict markers in its
//! commits too (bn-1c0yx, see [`super::links`]). Only if somebody committed on
//! top without resolving them, or has uncommitted changes, they stay as they
//! are and are only reported.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use maw_core::backend::WorkspaceBackend;
use maw_core::merge_state::MergeStateFile;
use maw_core::model::layout::LayoutFlavor;
use maw_core::model::types::WorkspaceInfo;
use maw_core::refs as manifold_refs;
use maw_git::{GitOid, GitRepo as _, GixRepo};
use serde::{Deserialize, Serialize};

use super::checks::is_default_workspace;
use super::rebase::Replay;
use crate::workspace::conflict_state::recorded_conflicts_in_files;
use crate::workspace::lifecycle::LifecycleState;

/// File name of the record inside `artifacts/ws/<name>/`.
const RECORD_FILE: &str = "replay.json";

/// How many paths a one-line message names.
const PATHS_SHOWN: usize = 5;

/// How far back [`merges_since`] looks.
const MAX_MERGES: usize = 10_000;

/// The result of replaying a workspace's commits onto an epoch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The workspace's HEAD and base epoch the replay started from.
    head: String,
    base: String,
    /// The epoch the commits were replayed onto. Equal to `base` if the
    /// workspace was synced: the conflicts are then the markers in its files.
    epoch: String,
    /// Number of commits replayed.
    replayed: usize,
    /// The epoch already has every change of the workspace.
    landed: bool,
    /// The paths that conflict. Empty: it was clean.
    conflicts: Vec<String>,
    /// The epoch the conflict began at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflict_since: Option<String>,
}

/// A workspace whose changes conflict with main.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub paths: Vec<String>,
    /// Number of merges since the conflict began, the one that caused it
    /// included. `None` if unknown.
    pub merges: Option<usize>,
    /// The workspace was synced: the conflict markers are in its files.
    pub markers: bool,
}

impl Conflict {
    /// One line: how many files, since when, and which.
    pub fn summary(&self) -> String {
        let since = self
            .merges
            .map(|n| format!(" since {} ago", merges(n)))
            .unwrap_or_default();
        format!(
            "{} file(s) conflict with main{since}: {}",
            self.paths.len(),
            name_some(&self.paths)
        )
    }

    /// The command that gets the workspace out of it.
    pub fn resolve_command(&self, ws_name: &str) -> String {
        if self.markers {
            format!("maw ws resolve {ws_name} --list")
        } else {
            format!("maw ws sync {ws_name}")
        }
    }
}

/// "1 merge", "2 merges".
pub fn merges(n: usize) -> String {
    format!("{n} merge{}", if n == 1 { "" } else { "s" })
}

/// The first paths of a list, in one line whatever the names contain.
pub fn name_some(paths: &[String]) -> String {
    let mut named = paths
        .iter()
        .take(PATHS_SHOWN)
        .map(|p| {
            p.chars()
                .map(|c| {
                    if c.is_control() {
                        c.escape_default().to_string()
                    } else {
                        c.to_string()
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > PATHS_SHOWN {
        let _ = write!(named, " and {} more", paths.len() - PATHS_SHOWN);
    }
    named
}

/// Where a workspace stands relative to an epoch.
#[derive(Default)]
pub struct Standing {
    /// The epoch has something the workspace does not have.
    pub behind: bool,
    /// Number of its commits that were replayed.
    pub replayed: usize,
    /// The epoch already has every change these commits made.
    pub landed: bool,
    /// Set if they conflict, or if it has open conflict markers.
    pub conflict: Option<Conflict>,
    /// Files with the markers of a conflict that main has taken back. A sync
    /// takes them out.
    pub gone: Vec<PathBuf>,
}

impl Standing {
    /// Number of paths that conflict.
    pub fn conflict_count(&self) -> u32 {
        let count = self.conflict.as_ref().map_or(0, |c| c.paths.len());
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// Number of commits the workspace still has for main. `ws` is what the
    /// backend says, which does not count for one that is behind.
    pub fn to_merge(&self, ws: &WorkspaceInfo) -> u32 {
        if !ws.state.is_stale() {
            ws.commits_ahead
        } else if self.landed {
            0
        } else {
            u32::try_from(self.replayed).unwrap_or(u32::MAX)
        }
    }

    /// The next command for the workspace, given its lifecycle state.
    pub fn fix_command(
        &self,
        state: LifecycleState,
        ws_name: &str,
        persistent: bool,
    ) -> Option<String> {
        match &self.conflict {
            Some(conflict) if state == LifecycleState::Conflicted => {
                Some(conflict.resolve_command(ws_name))
            }
            _ => state.fix_command(ws_name, persistent),
        }
    }
}

/// Where the workspace stands relative to `epoch`, from the record if that is
/// still valid. Moves nothing; writes only the record.
///
/// # Errors
///
/// Returns an error if the workspace cannot be read or its commits cannot be
/// replayed.
pub fn standing(root: &Path, ws_name: &str, ws_path: &Path, epoch: &str) -> Result<Standing> {
    let open = crate::workspace::conflict_state::recorded_conflict_paths(root, ws_name, ws_path);
    let recorded_base =
        manifold_refs::read_ref(root, &manifold_refs::workspace_epoch_ref(ws_name))?
            .map(|oid| oid.as_str().to_owned());
    let as_it_is = || -> Result<Standing> {
        if open.is_empty() {
            return Ok(Standing::default());
        }
        let since = read_record(root, ws_name)
            .filter(|r| Some(&r.base) == recorded_base.as_ref())
            .and_then(|r| r.conflict_since);
        let repo = GixRepo::open(ws_path)?;
        Ok(Standing {
            behind: recorded_base.as_ref().is_some_and(|base| base != epoch),
            conflict: Some(Conflict {
                paths: open.iter().map(|p| p.display().to_string()).collect(),
                merges: since.and_then(|since| merges_since(&repo, &since, epoch)),
                markers: true,
            }),
            ..Standing::default()
        })
    };

    // Without a recorded base (a workspace of an old maw) HEAD is the base.
    let Some(base) = recorded_base.clone().filter(|base| base != epoch) else {
        return as_it_is();
    };
    if !open.is_empty() && !super::links::can_replace(root, ws_name, ws_path, &open) {
        return as_it_is();
    }
    let repo = GixRepo::open(ws_path)?;
    let head = repo.rev_parse("HEAD")?;
    let record = match read_record(root, ws_name) {
        Some(r) if r.head == head.to_string() && r.base == base && r.epoch == epoch => r,
        _ => {
            if !is_behind(&repo, &base, head, epoch)? {
                return as_it_is();
            }
            let replay = super::rebase::replay(root, ws_name, &base, epoch, ws_path, false)?;
            record_replay(root, ws_name, &replay)
        }
    };
    let (replayed, landed) = (record.replayed, record.landed);
    let conflict = conflict_of(&repo, record);
    Ok(Standing {
        behind: true,
        replayed,
        landed,
        gone: if conflict.is_none() { open } else { Vec::new() },
        conflict,
    })
}

/// Whether the epoch has something that a workspace with this base epoch and
/// HEAD does not have.
pub fn is_behind(repo: &GixRepo, base: &str, head: GitOid, epoch: &str) -> Result<bool> {
    let base: GitOid = base.parse()?;
    let epoch: GitOid = epoch.parse()?;
    Ok(!repo.is_ancestor(epoch, base)? && !repo.is_ancestor(epoch, head)?)
}

/// [`standing`] relative to the current epoch. Cheap if the workspace is up to
/// date or the record is valid.
///
/// # Errors
///
/// See [`standing`].
pub fn current_standing(root: &Path, ws_name: &str, ws_path: &Path) -> Result<Standing> {
    if is_default_workspace(ws_name) || super::is_quarantine(ws_name) || !ws_path.exists() {
        return Ok(Standing::default());
    }
    let Some(epoch) = manifold_refs::read_epoch_current(root)? else {
        return Ok(Standing::default());
    };
    standing(root, ws_name, ws_path, epoch.as_str())
}

/// [`current_standing`] for lists of workspaces: a replay that fails is only
/// logged.
pub fn standing_for_display(root: &Path, ws_name: &str, ws_path: &Path) -> Standing {
    current_standing(root, ws_name, ws_path).unwrap_or_else(|e| {
        tracing::warn!(workspace = %ws_name, error = %e, "could not replay onto the epoch");
        Standing::default()
    })
}

/// That the workspace conflicts with main, or no longer does and still has the
/// markers, in one line. `None` if there is nothing to say. Files whose conflict
/// somebody has resolved on disk do not count any more.
///
/// # Errors
///
/// See [`standing`].
pub fn conflict_line(root: &Path, ws_name: &str, ws_path: &Path) -> Result<Option<String>> {
    let Standing { conflict, gone, .. } = current_standing(root, ws_name, ws_path)?;
    if !gone.is_empty() {
        let paths: Vec<String> = gone.iter().map(|p| p.display().to_string()).collect();
        return Ok(Some(format!(
            "NOTE: main no longer conflicts with this workspace. To take the conflict markers out of {}: maw ws sync {ws_name}",
            name_some(&paths)
        )));
    }
    let conflict = conflict.map(|mut conflict| {
        if conflict.markers {
            let left = recorded_conflicts_in_files(root, ws_name, ws_path);
            conflict.paths = left.iter().map(|p| p.display().to_string()).collect();
        }
        conflict
    });
    Ok(conflict.map(|conflict| {
        if conflict.paths.is_empty() {
            return format!(
                "NOTE: the conflicts with main are resolved in the files, but not committed: {}",
                crate::workspace::resolve_structured::commit_command(ws_name)
            );
        }
        format!(
            "CONFLICT: {}. See: maw ws conflicts {ws_name}. Resolve: {}",
            conflict.summary(),
            conflict.resolve_command(ws_name)
        )
    }))
}

/// Before every `maw exec <ws>`: print the [`conflict_line`] on stderr, until
/// somebody resolves it. Returns it.
pub fn warn_of_conflict(root: &Path, ws_name: &str, ws_path: &Path) -> Option<String> {
    conflict_line(root, ws_name, ws_path)
        .inspect(|line| line.iter().for_each(|line| eprintln!("{line}")))
        .unwrap_or_else(|e| {
            eprintln!(
                "WARNING: could not check whether workspace '{ws_name}' conflicts with main: {e:#}\n  \
                 To take main's changes: maw ws sync {ws_name}"
            );
            None
        })
}

// ---------------------------------------------------------------------------
// The record
// ---------------------------------------------------------------------------

pub fn record_path(root: &Path, ws_name: &str) -> PathBuf {
    LayoutFlavor::detect_with_env(root)
        .manifold_dir(root)
        .join("artifacts")
        .join("ws")
        .join(ws_name)
        .join(RECORD_FILE)
}

fn read_record(root: &Path, ws_name: &str) -> Option<Record> {
    let raw = std::fs::read_to_string(record_path(root, ws_name)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write the record atomically. It is a cache: a failure is only logged. Two
/// commands can write it at once, so each has its own temporary file.
fn write_record(root: &Path, ws_name: &str, record: &Record) {
    let path = record_path(root, ws_name);
    let write = || -> Result<()> {
        let dir = path.parent().unwrap_or(root);
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut tmp, record)?;
        tmp.persist(&path)?;
        Ok(())
    };
    if let Err(e) = write() {
        tracing::warn!(workspace = %ws_name, error = %e, "failed to record the replay");
    }
}

/// Record a replay of the workspace that did not move it.
pub fn record_replay(root: &Path, ws_name: &str, replay: &Replay) -> Record {
    let record = record_of(root, ws_name, replay);
    write_record(root, ws_name, &record);
    record
}

/// The workspace moved to `replay`. If that left conflict markers, remember
/// since when it conflicts; else the record is done with.
pub fn record_synced(root: &Path, ws_name: &str, replay: &Replay) {
    let record = record_of(root, ws_name, replay);
    if record.conflicts.is_empty() {
        let _ = std::fs::remove_file(record_path(root, ws_name));
        return;
    }
    let record = Record {
        head: replay.tip.to_string(),
        base: record.epoch.clone(),
        ..record
    };
    write_record(root, ws_name, &record);
}

fn record_of(root: &Path, ws_name: &str, replay: &Replay) -> Record {
    let conflicts: Vec<String> = replay
        .conflicts()
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    // The conflict is the one of the previous record if the workspace has not
    // been synced since, or was synced and has it open, with or without commits on
    // top.
    let conflict_since = (!conflicts.is_empty()).then(|| {
        read_record(root, ws_name)
            .filter(|r| r.base == replay.old_epoch())
            .filter(|r| {
                let is_known = r.epoch != r.base || r.head == replay.head.to_string();
                r.conflicts.iter().any(|path| {
                    conflicts.contains(path)
                        && (is_known || replay.open_before.contains(Path::new(path)))
                })
            })
            .and_then(|r| r.conflict_since)
            .unwrap_or_else(|| replay.new_epoch().to_owned())
    });
    Record {
        head: replay.head.to_string(),
        base: replay.old_epoch().to_owned(),
        epoch: replay.new_epoch().to_owned(),
        replayed: replay.replayed,
        landed: replay.landed,
        conflicts,
        conflict_since,
    }
}

/// The conflict a record of a replay that did not move the workspace has.
pub fn conflict_of(repo: &GixRepo, record: Record) -> Option<Conflict> {
    (!record.conflicts.is_empty()).then(|| Conflict {
        merges: record
            .conflict_since
            .and_then(|since| merges_since(repo, &since, &record.epoch)),
        paths: record.conflicts,
        markers: false,
    })
}

/// How many merges the epoch has seen from `since` on, `since` included:
/// its first-parent commits. `None` if `since` is not one of them.
fn merges_since(repo: &GixRepo, since: &str, epoch: &str) -> Option<usize> {
    merges_after(repo, since, epoch).map(|n| n + 1)
}

/// How many merges the epoch is ahead of `base`.
pub fn merges_after(repo: &GixRepo, base: &str, epoch: &str) -> Option<usize> {
    let base: GitOid = base.parse().ok()?;
    let mut at: GitOid = epoch.parse().ok()?;
    for n in 0..MAX_MERGES {
        if at == base {
            return Some(n);
        }
        at = *repo.read_commit(at).ok()?.parents.first()?;
    }
    None
}

// ---------------------------------------------------------------------------
// After a merge
// ---------------------------------------------------------------------------

/// How many overlapping-path samples ride in the merge output. Capped so it
/// does not blow up; the count is always exact.
const OVERLAP_SAMPLE_CAP: usize = 5;

/// Semantic-risk hint (bn-2cvx): main changed at least one path that the
/// workspace itself also changed. Textually clean (no merge conflict) does not
/// imply semantically safe — this is the machine-readable flag for "re-run
/// tests before merging".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlapHint {
    /// Total number of overlapping paths (exact, not capped).
    pub count: usize,
    /// Sorted sample of overlapping paths, capped at
    /// [`OVERLAP_SAMPLE_CAP`].
    pub sample_paths: Vec<String>,
}

impl OverlapHint {
    /// What to tell whoever works in the workspace.
    pub fn advice(&self) -> String {
        format!(
            "main changed {} file(s) this workspace also touches \u{2014} re-run its tests before merging",
            self.count
        )
    }
}

/// The paths changed in `base..head` that also changed in `base..epoch`.
///
/// Best-effort: any failure (bad OIDs, git errors) yields `None` — this is an
/// advisory hint, not a safety gate.
pub fn compute_overlap_hint(
    root: &Path,
    base: &str,
    head: GitOid,
    epoch: &str,
) -> Option<OverlapHint> {
    let repo = GixRepo::open(root).ok()?;
    let base: GitOid = base.parse().ok()?;
    let changed = |to: GitOid| -> Option<BTreeSet<PathBuf>> {
        crate::workspace::ff_absorb::compute_ff_changed_paths(&repo, &base, &to).ok()
    };
    let mut overlap: Vec<String> = changed(epoch.parse().ok()?)?
        .intersection(&changed(head)?)
        .map(|p| p.display().to_string())
        .collect();
    if overlap.is_empty() {
        return None;
    }
    let count = overlap.len();
    overlap.truncate(OVERLAP_SAMPLE_CAP);
    Some(OverlapHint {
        count,
        sample_paths: overlap,
    })
}

/// How a workspace that was not part of a merge stands after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SiblingResult {
    /// It has everything main has.
    UpToDate,
    /// The workspace is named as a source in the in-progress merge state.
    SkippedInProgress,
    /// The workspace is a merge quarantine (`merge-quarantine-<id>`, bn-ila3).
    /// Its HEAD is a fix-forward candidate built on the quarantine's recorded
    /// `epoch_before`; it never takes newer changes of main.
    SkippedQuarantine,
    /// It is behind, and its commits replay cleanly. `landed`: main already
    /// has every change they made.
    Behind {
        replayed: usize,
        landed: bool,
        overlap: Option<OverlapHint>,
    },
    /// It conflicts with main.
    Conflicted {
        replayed: usize,
        conflict: Conflict,
        overlap: Option<OverlapHint>,
    },
    /// Its commits could not be replayed. The merge was NOT aborted.
    Failed { reason: String },
}

/// bn-2cvx: render the trailing overlap-risk hint of a merge-output line.
/// Empty string when there is no overlap to report.
fn overlap_hint_suffix(overlap: Option<&OverlapHint>) -> String {
    overlap.map_or_else(String::new, |hint| format!("; {}", hint.advice()))
}

impl SiblingResult {
    /// One-line summary for the merge output. `name` is the workspace's.
    #[must_use]
    pub fn describe(&self, name: &str) -> String {
        match self {
            Self::UpToDate => "up to date".to_string(),
            Self::SkippedInProgress => "skipped: in progress".to_string(),
            Self::SkippedQuarantine => "skipped: merge quarantine".to_string(),
            Self::Behind { landed: true, .. } => "behind, nothing to merge".to_string(),
            Self::Behind {
                replayed, overlap, ..
            } => format!(
                "behind, takes main's changes cleanly ({replayed} commit(s)){}",
                overlap_hint_suffix(overlap.as_ref())
            ),
            Self::Conflicted {
                conflict, overlap, ..
            } => format!(
                "CONFLICT: {} \u{2014} resolve: {}{}",
                conflict.summary(),
                conflict.resolve_command(name),
                overlap_hint_suffix(overlap.as_ref())
            ),
            Self::Failed { reason } => format!("failed: {reason}"),
        }
    }
}

/// Per-workspace row reported to the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiblingReport {
    pub name: String,
    pub result: SiblingResult,
}

/// After the epoch moved to `new_epoch`: how every workspace that was not part
/// of it stands. Nothing of theirs is written (see the module docs), so this
/// takes no lock and does not care about uncommitted work.
///
/// `merge_sources` and `target_workspace` are the merge's own business. A
/// failure is reported in the workspace's row and never fails the merge.
pub fn preview_siblings<B: WorkspaceBackend>(
    root: &Path,
    backend: &B,
    target_workspace: &str,
    merge_sources: &[String],
    new_epoch: &str,
) -> Vec<SiblingReport> {
    // The explicit list and the journal should name the same sources; the
    // journal too, as a defense against a renamed one.
    let mut in_progress: HashSet<String> = merge_sources.iter().cloned().collect();
    let journal =
        MergeStateFile::default_path(&LayoutFlavor::detect_with_env(root).manifold_dir(root));
    if let Ok(state) = MergeStateFile::read(&journal) {
        in_progress.extend(state.sources.iter().map(|ws| ws.as_str().to_owned()));
    }

    let workspaces = match backend.list() {
        Ok(ws) => ws,
        Err(e) => {
            tracing::warn!(error = %e, "preview_siblings: backend.list() failed");
            return Vec::new();
        }
    };

    let mut reports = Vec::new();
    for ws in &workspaces {
        let name = ws.id.as_str();
        if name == target_workspace || is_default_workspace(name) {
            continue;
        }
        let result = if super::is_quarantine(name) {
            SiblingResult::SkippedQuarantine
        } else if in_progress.contains(name) {
            SiblingResult::SkippedInProgress
        } else {
            preview_one(root, name, &ws.path, new_epoch).unwrap_or_else(|e| SiblingResult::Failed {
                reason: format!("{e:#}"),
            })
        };
        reports.push(SiblingReport {
            name: name.to_string(),
            result,
        });
    }
    reports
}

fn preview_one(root: &Path, name: &str, ws_path: &Path, epoch: &str) -> Result<SiblingResult> {
    // A crash here leaves the workspace as it was: there is nothing to recover.
    maw::fp!("FP_PREVIEW_BEFORE_REPLAY")?;
    let Standing {
        behind,
        replayed,
        landed,
        conflict,
        ..
    } = standing(root, name, ws_path, epoch)?;
    if !behind && conflict.is_none() {
        return Ok(SiblingResult::UpToDate);
    }
    let overlap = manifold_refs::read_ref(root, &manifold_refs::workspace_epoch_ref(name))?
        .and_then(|base| {
            let head = GixRepo::open(ws_path).ok()?.rev_parse("HEAD").ok()?;
            compute_overlap_hint(root, base.as_str(), head, epoch)
        });
    Ok(match conflict {
        None => SiblingResult::Behind {
            replayed,
            landed,
            overlap,
        },
        Some(conflict) => SiblingResult::Conflicted {
            replayed,
            conflict,
            overlap,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflict(paths: &[&str], merges: Option<usize>, markers: bool) -> Conflict {
        Conflict {
            paths: paths.iter().map(ToString::to_string).collect(),
            merges,
            markers,
        }
    }

    #[test]
    fn a_conflict_is_one_line_with_paths_age_and_command() {
        let c = conflict(&["a.txt"], Some(1), false);
        assert_eq!(
            c.summary(),
            "1 file(s) conflict with main since 1 merge ago: a.txt"
        );
        assert_eq!(c.resolve_command("side"), "maw ws sync side");
        let c = conflict(&["a", "b", "c", "d", "e", "f", "g"], Some(2), true);
        assert_eq!(
            c.summary(),
            "7 file(s) conflict with main since 2 merges ago: a, b, c, d, e and 2 more"
        );
        assert_eq!(c.resolve_command("side"), "maw ws resolve side --list");
        let c = conflict(&["a\n\u{1b}[31mb"], None, true);
        assert_eq!(c.summary().lines().count(), 1);
        assert!(!c.summary().contains('\u{1b}'));
    }

    #[test]
    fn describe_names_the_next_step() {
        let hint = OverlapHint {
            count: 3,
            sample_paths: vec!["a.rs".to_string()],
        };
        let behind = SiblingResult::Behind {
            replayed: 2,
            landed: false,
            overlap: None,
        };
        assert_eq!(
            behind.describe("alice"),
            "behind, takes main's changes cleanly (2 commit(s))"
        );
        let behind = SiblingResult::Behind {
            replayed: 2,
            landed: false,
            overlap: Some(hint.clone()),
        };
        assert!(
            behind
                .describe("alice")
                .contains("main changed 3 file(s) this workspace also touches")
        );
        let conflicted = SiblingResult::Conflicted {
            replayed: 1,
            conflict: conflict(&["a.txt"], Some(1), false),
            overlap: Some(hint),
        };
        let said = conflicted.describe("bob");
        assert!(said.starts_with("CONFLICT: 1 file(s) conflict with main"));
        assert!(said.contains("resolve: maw ws sync bob"));
        assert!(said.contains("re-run its tests before merging"));
        assert_eq!(
            SiblingResult::Failed {
                reason: "boom".to_string()
            }
            .describe("alice"),
            "failed: boom"
        );
    }

    #[test]
    fn a_missing_or_broken_record_is_no_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Make the root look like a v2 manifold repo so LayoutFlavor
        // resolves manifold_dir to <root>/.manifold.
        std::fs::create_dir_all(tmp.path().join(".manifold")).expect("mkdir");
        assert_eq!(read_record(tmp.path(), "side"), None);
        let record = Record {
            head: "a".repeat(40),
            base: "b".repeat(40),
            epoch: "c".repeat(40),
            replayed: 1,
            landed: false,
            conflicts: vec!["a.txt".to_string()],
            conflict_since: Some("c".repeat(40)),
        };
        write_record(tmp.path(), "side", &record);
        assert_eq!(read_record(tmp.path(), "side"), Some(record));
        std::fs::write(record_path(tmp.path(), "side"), "{").expect("break it");
        assert_eq!(read_record(tmp.path(), "side"), None);
    }
}
