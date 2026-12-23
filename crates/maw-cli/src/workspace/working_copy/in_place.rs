//! Update a worktree with uncommitted changes in place (bn-1v7b5).
//!
//! The older way (snapshot, reset, checkout, replay) rewrites every
//! uncommitted file twice, so a write by another program in between is lost:
//! a `bn comment add` during `maw ws merge` reported success and its line was
//! gone. Here a file that the update does not change is never touched, and a
//! file changed on both sides (a *contested* one) is merged from what is on
//! disk at that moment and swapped in atomically.
//!
//! [`plan_in_place`] says no when a contested path is not a plain file on all
//! sides (a symlink, a file/directory swap) or goes through a content filter
//! (LFS, line endings). The caller then uses the older way.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use maw_git::{ChangeType, EntryMode, GitOid, GitRepo as _, GixRepo};
use sha2::{Digest as _, Sha256};

use super::{
    DiskSide, PathShape, ReplayMerge, SnapshotRef, SnapshotReplayResult, WorkingCopyConflict,
    collision_region_changed, create_parent_dirs, has_non_dir_parent, load_stash_replay_attrs,
    merge_replayed_file, replay_sanity_config, set_file_mode, set_worktree_exec_bit,
    stash_changed_paths, tree_path_shape, write_diff3_markers,
};

/// How often a contested file is merged again because it changed meanwhile.
const MAX_ATTEMPTS: usize = 50;

fn open(ws_path: &Path) -> Result<GixRepo> {
    GixRepo::open(ws_path)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", ws_path.display()))
}

fn resolve(repo: &GixRepo, rev: &str) -> Result<GitOid> {
    repo.rev_parse(rev)
        .map_err(|e| anyhow::anyhow!("resolve '{rev}': {e}"))
}

/// A regular file in a tree.
struct Blob {
    exec: bool,
    bytes: Vec<u8>,
}

/// The regular file at `rel` in `commit`; the outer `None` means something
/// else is there (a symlink, directory or submodule, or a file above it).
#[expect(
    clippy::option_option,
    reason = "not a plain file, nothing there, a file"
)]
fn blob_at(repo: &GixRepo, commit: GitOid, rel: &str) -> Result<Option<Option<Blob>>> {
    match tree_path_shape(repo, commit, rel)? {
        PathShape::Absent => return Ok(Some(None)),
        PathShape::Entry => {}
        PathShape::Tree | PathShape::Blocked { .. } => return Ok(None),
    }
    let entry = repo
        .read_blob_at_path(commit, rel)
        .map_err(|e| anyhow::anyhow!("read '{rel}' at {commit}: {e}"))?;
    Ok(match entry {
        Some((mode @ (EntryMode::Blob | EntryMode::BlobExecutable), _, bytes)) => {
            Some(Some(Blob {
                exec: mode == EntryMode::BlobExecutable,
                bytes,
            }))
        }
        _ => None,
    })
}

/// Whether git stores `bytes` at `rel` in another form (line endings, or a
/// filter such as LFS). The tree's bytes are then not what belongs on disk.
fn is_filtered(ws_path: &Path, rel: &str, bytes: &[u8]) -> Result<bool> {
    Ok(hash_object(ws_path, bytes, &["--path", rel])?
        != hash_object(ws_path, bytes, &["--no-filters"])?)
}

/// `git hash-object --stdin <args>` of `bytes`.
fn hash_object(ws_path: &Path, bytes: &[u8], args: &[&str]) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .current_dir(ws_path)
        .args(["hash-object", "--stdin"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("run git hash-object")?;
    // A closed pipe shows up as a failed exit below.
    let _ = child.stdin.take().map(|mut i| i.write_all(bytes));
    let out = child.wait_with_output().context("wait git hash-object")?;
    if !out.status.success() {
        bail!("git hash-object {args:?} failed");
    }
    Ok(out.stdout)
}

/// The paths whose entry differs between two commits.
fn changed_paths(repo: &GixRepo, from: GitOid, to: GitOid) -> Result<BTreeSet<PathBuf>> {
    let tree = |oid| {
        repo.read_commit(oid)
            .map(|c| c.tree_oid)
            .map_err(|e| anyhow::anyhow!("read commit {oid}: {e}"))
    };
    let mut paths = BTreeSet::new();
    for entry in repo
        .diff_trees(Some(tree(from)?), tree(to)?)
        .map_err(|e| anyhow::anyhow!("diff {from} against {to}: {e}"))?
    {
        if let ChangeType::Renamed { from } = entry.change_type {
            paths.insert(PathBuf::from(from));
        }
        paths.insert(PathBuf::from(entry.path));
    }
    Ok(paths)
}

/// What [`plan_in_place`] found.
pub struct Plan {
    /// Changed on both sides: to be merged, not written by the checkout.
    contested: Vec<PathBuf>,
    /// Every path the update changes, as it was on disk before the status
    /// that found the uncommitted changes.
    seen: BTreeMap<PathBuf, Seen>,
}

/// The state of a path on disk, without its content.
#[derive(PartialEq, Eq)]
enum Seen {
    Absent,
    Symlink(PathBuf),
    File { sha256: [u8; 32], mode: u32 },
}

impl Seen {
    fn at(ws_path: &Path, path: &Path) -> Result<Self> {
        Ok(match DiskSide::capture_at(ws_path, path)? {
            DiskSide::Absent => Self::Absent,
            DiskSide::Symlink(link) => Self::Symlink(link),
            DiskSide::File { bytes, mode } => Self::File {
                sha256: Sha256::digest(&bytes).into(),
                mode,
            },
        })
    }
}

/// Decide whether the worktree, at `anchor` plus uncommitted changes (HEAD is
/// `anchor`), can be moved to `target` in place. Changes no file; resets the
/// index to HEAD.
///
/// # Errors
///
/// Returns an error if the trees, the status or a contested file cannot be
/// read.
pub fn plan_in_place(
    ws_path: &Path,
    snapshot: Option<&SnapshotRef>,
    anchor: &str,
    target: &str,
) -> Result<Option<Plan>> {
    let repo = open(ws_path)?;
    repo.unstage_all()
        .map_err(|e| anyhow::anyhow!("failed to reset the index: {e}"))?;
    let (anchor_oid, target_oid) = (resolve(&repo, anchor)?, resolve(&repo, target)?);
    let changed = changed_paths(&repo, anchor_oid, target_oid)?;

    // Before the status: a change from here on is in the status, or shows as a
    // difference from this in `checkout_in_place`.
    let mut seen = BTreeMap::new();
    for path in &changed {
        seen.insert(path.clone(), Seen::at(ws_path, path)?);
    }

    // Uncommitted now, which can be more than the snapshot holds.
    let mut dirty: BTreeSet<PathBuf> = repo
        .status_head_to_worktree()
        .map_err(|e| anyhow::anyhow!("failed to query workspace status: {e}"))?
        .into_iter()
        .map(|e| PathBuf::from(e.path))
        .collect();
    let snapshot_oid = match snapshot {
        Some(s) => {
            dirty.extend(stash_changed_paths(ws_path, &s.oid)?);
            Some(resolve(&repo, &s.oid)?)
        }
        None => None,
    };

    let attrs = [
        load_stash_replay_attrs(ws_path, anchor),
        load_stash_replay_attrs(ws_path, target),
    ];
    let mut contested = Vec::new();
    for path in dirty {
        let Some(rel) = path.to_str().map(|p| p.replace('\\', "/")) else {
            return Ok(None);
        };
        // A file where the update changes a directory, or the reverse.
        if collision_region_changed(&repo, anchor_oid, target_oid, &rel)? {
            return Ok(None);
        }
        if !changed.contains(&path) {
            continue;
        }
        for oid in [Some(anchor_oid), Some(target_oid), snapshot_oid]
            .into_iter()
            .flatten()
        {
            if blob_at(&repo, oid, &rel)?.is_none() {
                return Ok(None);
            }
        }
        if attrs.iter().flatten().any(|a| a.is_lfs(&rel)) || has_symlink_or_dir(ws_path, &path) {
            return Ok(None);
        }
        if let DiskSide::File { bytes, .. } = DiskSide::capture_at(ws_path, &path)?
            && is_filtered(ws_path, &rel, &bytes)?
        {
            return Ok(None);
        }
        contested.push(path);
    }
    Ok(Some(Plan { contested, seen }))
}

/// Whether the entry at `rel` is something other than a file or nothing.
fn has_symlink_or_dir(ws_path: &Path, rel: &Path) -> bool {
    ws_path
        .join(rel)
        .symlink_metadata()
        .is_ok_and(|m| !m.is_file())
}

/// Check `target` out over `anchor` without touching any file that is the
/// same in both or is contested. HEAD moves to `branch`, or is detached.
///
/// This takes the last look before files are written: a path that is not as
/// the plan saw it, in any way (edited, deleted, created, even if ignored, or
/// its mode), is contested too. Returns all contested paths.
///
/// # Errors
///
/// Returns an error if the checkout fails. HEAD has not moved then.
pub fn checkout_in_place(
    ws_path: &Path,
    anchor: &str,
    target: &str,
    branch: Option<&str>,
    plan: Plan,
) -> Result<(Vec<PathBuf>, maw_git::CheckoutReport)> {
    maw::fp!("FP_SNAPSHOT_AFTER_CLEAN")?;
    let repo = open(ws_path)?;
    let (anchor_oid, target_oid) = (resolve(&repo, anchor)?, resolve(&repo, target)?);
    let Plan {
        mut contested,
        seen,
    } = plan;
    for (path, before) in seen {
        if !contested.contains(&path) && Seen::at(ws_path, &path)? != before {
            contested.push(path);
        }
    }
    let report = repo
        .update_worktree(anchor_oid, target_oid, ws_path, &contested, branch)
        .map_err(|e| anyhow::anyhow!("in-place checkout of '{target}' failed: {e}"))?;
    // The entries it did not write have no stat yet. Fill them in, so later
    // status calls need not read every file. Best effort: `git` reports
    // changed files with a non-zero exit.
    let _ = Command::new("git")
        .current_dir(ws_path)
        .args(["update-index", "-q", "--refresh"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok((contested, report))
}

/// Merge each contested file on disk with its version in `target`, after
/// [`checkout_in_place`].
///
/// # Errors
///
/// If a file cannot be merged or written, it is set to its `target` version,
/// as after a failed replay: the user's version stays in the snapshot, and
/// the caller reports it. A file that holds anything newer than the snapshot
/// is left alone, with a warning.
pub fn merge_in_place(
    ws_path: &Path,
    snapshot: Option<&SnapshotRef>,
    anchor: &str,
    target: &str,
    contested: &[PathBuf],
    merge_label: &str,
    target_workspace_name: &str,
) -> Result<SnapshotReplayResult> {
    let repo = open(ws_path)?;
    let (anchor_oid, target_oid) = (resolve(&repo, anchor)?, resolve(&repo, target)?);
    let local_label = format!("{target_workspace_name} (local edits)");
    let anchor_attrs = load_stash_replay_attrs(ws_path, anchor);
    let target_attrs = load_stash_replay_attrs(ws_path, target);
    let sanity_cfg = replay_sanity_config(ws_path);
    let merge = ReplayMerge {
        merge_label,
        local_label: &local_label,
        anchor_attrs: anchor_attrs.as_ref(),
        target_attrs: target_attrs.as_ref(),
        sanity_cfg: &sanity_cfg,
    };

    let mut conflicts = Vec::new();
    let mut failed = None;
    let fault = || maw::fp!("FP_CLEANUP_REPLAY_BEFORE_APPLY");
    let fault = fault();
    for path in contested {
        let merged = match &fault {
            Ok(()) => merge_one(
                ws_path, &repo, snapshot, anchor_oid, target_oid, path, &merge,
            ),
            Err(e) => Err(anyhow::anyhow!("{e:#}")),
        };
        match merged {
            Ok(None) => {}
            Ok(Some(conflict_type)) => conflicts.push(WorkingCopyConflict {
                path: path.display().to_string(),
                conflict_type: conflict_type.to_owned(),
                type_conflict: None,
            }),
            Err(e) => {
                settle_on_target(ws_path, &repo, snapshot, target_oid, path);
                failed.get_or_insert_with(|| {
                    e.context(format!("merge uncommitted '{}'", path.display()))
                });
            }
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    fault?;
    Ok(if conflicts.is_empty() {
        SnapshotReplayResult::Clean
    } else {
        SnapshotReplayResult::Conflicts(conflicts)
    })
}

/// Merge one contested file; the conflict type if it ends up in conflict.
fn merge_one(
    ws_path: &Path,
    repo: &GixRepo,
    snapshot: Option<&SnapshotRef>,
    anchor: GitOid,
    target: GitOid,
    path: &Path,
    merge: &ReplayMerge<'_>,
) -> Result<Option<&'static str>> {
    let rel = path.to_string_lossy().replace('\\', "/");
    let plain = |commit| -> Result<Option<Blob>> {
        blob_at(repo, commit, &rel)?
            .with_context(|| format!("'{rel}' is not a regular file in {commit}"))
    };
    // The target deleted it: the user's version stays, as an uncommitted
    // file. `ws advance` reports it.
    let Some(ours) = plain(target)? else {
        return Ok(None);
    };
    let base = plain(anchor)?;
    let base_bytes = base.as_ref().map_or(&[][..], |b| b.bytes.as_slice());

    for _ in 0..MAX_ATTEMPTS {
        if has_symlink_or_dir(ws_path, path) {
            bail!("it was replaced by a symlink or directory during the update");
        }
        let disk = DiskSide::capture_at(ws_path, path)?;
        // The plan excludes these; a file edited after it can be one.
        if let DiskSide::File { bytes, .. } = &disk
            && ([merge.anchor_attrs, merge.target_attrs]
                .into_iter()
                .flatten()
                .any(|a| a.is_lfs(&rel))
                || is_filtered(ws_path, &rel, bytes)?)
        {
            bail!("it was edited during the update and goes through a content filter");
        }
        let (out, conflict) = match &disk {
            DiskSide::File { bytes, .. } => {
                if *bytes == ours.bytes || (base.is_some() && ours.bytes == base_bytes) {
                    (bytes.clone(), None)
                } else if base.is_some() && bytes == base_bytes {
                    (ours.bytes.clone(), None)
                } else {
                    merge_replayed_file(path, base_bytes, &ours.bytes, bytes, merge)
                }
            }
            // Never committed, and gone again.
            _ if base.is_none() => (ours.bytes.clone(), None),
            // Deleted by the user; the update only changed its mode.
            _ if base.is_some() && ours.bytes == base_bytes => return Ok(None),
            _ => (
                write_diff3_markers(
                    base_bytes,
                    &ours.bytes,
                    b"",
                    merge.merge_label,
                    merge.local_label,
                ),
                Some("delete_mod_conflict"),
            ),
        };
        // A merge driver (binary, ours) drops the user's version. That is
        // fine if the snapshot has it, not if it is newer.
        if let DiskSide::File { bytes, .. } = &disk
            && out == ours.bytes
            && *bytes != out
            && (base.is_none() || bytes != base_bytes)
            && !is_in_snapshot(repo, snapshot, &rel, &disk)?
        {
            bail!("it was edited during the update, and its merge driver would discard that");
        }
        // The user's executable bit wins if they changed it.
        let exec = match (&disk, &base) {
            (DiskSide::File { mode, .. }, Some(b)) if (mode & 0o111 != 0) == b.exec => ours.exec,
            (DiskSide::File { mode, .. }, _) => mode & 0o111 != 0,
            _ => ours.exec,
        };
        let conflict = match swap(ws_path, path, &disk, &out)? {
            Swap::Done => conflict,
            Swap::Changed => continue,
            Swap::Late(late) => {
                merge_late_write(ws_path, path, &disk, &out, &late, merge)?.or(conflict)
            }
        };
        set_worktree_exec_bit(ws_path, path, exec)?;
        return Ok(conflict);
    }
    bail!("it kept changing during the update ({MAX_ATTEMPTS} attempts)")
}

/// A program that had the old file open wrote to it after it was replaced
/// with `out`: `late` is that file now, `before` what the merge had read.
/// Bring the difference over.
fn merge_late_write(
    ws_path: &Path,
    path: &Path,
    before: &DiskSide,
    out: &[u8],
    late: &[u8],
    merge: &ReplayMerge<'_>,
) -> Result<Option<&'static str>> {
    let DiskSide::File { bytes: before, .. } = before else {
        return Ok(None);
    };
    let (mut before, mut late) = (before.clone(), late.to_vec());
    let mut found = None;
    for _ in 0..MAX_ATTEMPTS {
        let disk = DiskSide::capture_at(ws_path, path)?;
        let current = match &disk {
            DiskSide::File { bytes, .. } => bytes.clone(),
            _ => out.to_vec(),
        };
        let (next, conflict) = merge_replayed_file(path, &before, &current, &late, merge);
        if next == current && late != current && late != before {
            // A merge driver dropped it: put it back, for the user to merge.
            if !matches!(swap(ws_path, path, &disk, &late)?, Swap::Changed) {
                bail!("it was edited during the update, and its merge driver would discard that");
            }
            continue;
        }
        match swap(ws_path, path, &disk, &next)? {
            Swap::Done => return Ok(conflict.or(found)),
            Swap::Changed => {}
            Swap::Late(newer) => {
                found = conflict.or(found);
                before = current;
                late = newer;
            }
        }
    }
    bail!("it kept changing during the update ({MAX_ATTEMPTS} attempts)")
}

/// The outcome of [`swap`].
enum Swap {
    Done,
    /// The file was not as expected; nothing was written.
    Changed,
    /// Written, but the replaced file changed after the last check: its bytes.
    Late(Vec<u8>),
}

/// Replace the file at `rel` with `bytes`, only if it is still `expected`.
///
/// The new file is written elsewhere and renamed over the old one, so a
/// reader never sees half of it, and the old one is never written to. The old
/// one is kept open: it shows whether a program that had it open too wrote to
/// it between the check and the rename.
///
/// # Errors
///
/// Returns an error if there is nowhere to rename from. Nothing was written.
fn swap(ws_path: &Path, rel: &Path, expected: &DiskSide, bytes: &[u8]) -> Result<Swap> {
    // In the git directory no status sees the new file, not even after a
    // crash. If that is another file system, next to the file itself.
    let git_dir = open(ws_path)?.git_dir().join("maw-swap");
    let _ = std::fs::create_dir_all(&git_dir);
    let beside = ws_path.join(rel).parent().map(Path::to_path_buf);
    let dirs: Vec<PathBuf> = std::iter::once(git_dir.clone()).chain(beside).collect();
    let result = swap_from(&dirs, ws_path, rel, expected, bytes, || {});
    let _ = std::fs::remove_dir(&git_dir);
    result
}

/// [`swap`], trying `dirs` in order for the new file. `before_rename` runs
/// after the last check (for tests).
fn swap_from(
    dirs: &[PathBuf],
    ws_path: &Path,
    rel: &Path,
    expected: &DiskSide,
    bytes: &[u8],
    before_rename: impl Fn(),
) -> Result<Swap> {
    let full = ws_path.join(rel);
    let (before, mode) = match expected {
        DiskSide::File { bytes, mode } => (bytes, *mode),
        DiskSide::Absent => return create(ws_path, rel, bytes),
        DiskSide::Symlink(_) => return Ok(Swap::Changed),
    };
    if before == bytes {
        return Ok(if DiskSide::capture_at(ws_path, rel)? == *expected {
            Swap::Done
        } else {
            Swap::Changed
        });
    }
    if has_non_dir_parent(ws_path, rel) {
        return Ok(Swap::Changed);
    }

    let mut why = anyhow::anyhow!("no directory for the new file");
    for dir in dirs {
        let attempt = (|| {
            // A new file under an unused name: it never replaces anything, and
            // only it is removed again if it is not renamed.
            let mut new = tempfile::Builder::new()
                .prefix(".maw-swap-")
                .tempfile_in(dir)
                .with_context(|| format!("create a file in {}", dir.display()))?;
            new.write_all(bytes)
                .with_context(|| format!("write {}", new.path().display()))?;
            set_file_mode(new.as_file(), mode)
                .with_context(|| format!("chmod {}", new.path().display()))?;
            let Ok(mut old) = std::fs::File::open(&full) else {
                return Ok(Swap::Changed);
            };
            if DiskSide::capture_at(ws_path, rel)? != *expected {
                return Ok(Swap::Changed);
            }
            before_rename();
            new.persist(&full)
                .with_context(|| format!("replace {}", full.display()))?;
            let mut now = Vec::new();
            // The new content is in place: failing here would not undo it.
            Ok(match old.read_to_end(&mut now) {
                Ok(_) if now != *before => Swap::Late(now),
                _ => Swap::Done,
            })
        })();
        match attempt {
            Ok(done) => return Ok(done),
            Err(e) => why = e,
        }
    }
    Err(why.context("cannot replace the file atomically"))
}

/// Create the file at `rel`, unless something is there.
fn create(ws_path: &Path, rel: &Path, bytes: &[u8]) -> Result<Swap> {
    let full = ws_path.join(rel);
    create_parent_dirs(ws_path, rel)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&full)
    {
        Ok(mut file) => {
            file.write_all(bytes)
                .with_context(|| format!("write {}", full.display()))?;
            Ok(Swap::Done)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Swap::Changed),
        Err(e) => Err(e).with_context(|| format!("create {}", full.display())),
    }
}

/// Whether `snapshot` holds `disk`, the state of `rel` in the worktree.
fn is_in_snapshot(
    repo: &GixRepo,
    snapshot: Option<&SnapshotRef>,
    rel: &str,
    disk: &DiskSide,
) -> Result<bool> {
    let Some(snapshot) = snapshot else {
        return Ok(false);
    };
    Ok(
        match (disk, blob_at(repo, resolve(repo, &snapshot.oid)?, rel)?) {
            (DiskSide::Absent, Some(None)) => true,
            (DiskSide::File { bytes, .. }, Some(Some(blob))) => *bytes == blob.bytes,
            _ => false,
        },
    )
}

/// After a failed merge of `path`: put its `target` version on disk if the
/// user's version there is exactly the one in `snapshot`; otherwise, or if that
/// fails, leave the file alone and say so.
fn settle_on_target(
    ws_path: &Path,
    repo: &GixRepo,
    snapshot: Option<&SnapshotRef>,
    target: GitOid,
    path: &Path,
) {
    let rel = path.to_string_lossy().replace('\\', "/");
    let settle = || -> Result<bool> {
        let Some(ours) = blob_at(repo, target, &rel)?.flatten() else {
            return Ok(false);
        };
        let disk = DiskSide::capture_at(ws_path, path)?;
        let settled = is_in_snapshot(repo, snapshot, &rel, &disk)?
            && matches!(swap(ws_path, path, &disk, &ours.bytes)?, Swap::Done);
        if settled {
            set_worktree_exec_bit(ws_path, path, ours.exec)?;
        }
        Ok(settled)
    };
    let why = match settle() {
        Ok(true) => return,
        Ok(false) => String::new(),
        Err(e) => format!(" ({e:#})"),
    };
    eprintln!(
        "  WARNING: '{}' was left as it is on disk{why}. It does NOT contain the merged version: \
         print that with git -C {} show {target}:{}",
        path.display(),
        super::super::merge::shell_quote_path(ws_path),
        super::super::merge::shell_quote_path(path),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    /// The first directory cannot be renamed from (another file system
    /// behaves the same): the one beside the file is used, and a write after
    /// the last check is still seen.
    #[test]
    fn swap_without_the_git_directory_sees_a_late_write() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join("f");
        std::fs::write(&file, "old\n").unwrap();
        // Someone else's file, with a name maw used to pick, must survive.
        let other = ws.join(format!(".maw-swap-{}", std::process::id()));
        std::fs::write(&other, "mine\n").unwrap();
        let expected = DiskSide::capture(&file).unwrap();
        let dirs = [ws.join("missing"), ws.to_path_buf()];
        let late = || append(&file, "late\n");
        let swapped = swap_from(&dirs, ws, Path::new("f"), &expected, b"new\n", late).unwrap();
        assert!(matches!(swapped, Swap::Late(b) if b == b"old\nlate\n"));
        assert_eq!(std::fs::read(&file).unwrap(), b"new\n");
        assert_eq!(std::fs::read_dir(ws).unwrap().count(), 2, "litter");
        assert_eq!(std::fs::read(&other).unwrap(), b"mine\n");
    }

    /// Nowhere to rename from: refuse, never write over the file.
    #[test]
    fn swap_never_writes_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join("f");
        std::fs::write(&file, "old\n").unwrap();
        let expected = DiskSide::capture(&file).unwrap();
        let dirs = [ws.join("missing")];
        assert!(swap_from(&dirs, ws, Path::new("f"), &expected, b"new\n", || {}).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"old\n");
        // Expected to be absent, but there.
        let swapped = swap_from(&[], ws, Path::new("f"), &DiskSide::Absent, b"new\n", || {});
        assert!(matches!(swapped, Ok(Swap::Changed)));
        assert_eq!(std::fs::read(&file).unwrap(), b"old\n");
    }
}
