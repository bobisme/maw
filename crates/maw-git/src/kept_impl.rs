//! Kept dir<->file conflicts, recorded durably per worktree (bn-k8848).
//!
//! A checkout keeps the user's real directory where the merged tree has a
//! file (or the user's file where the merged tree has a directory) when that
//! entry holds content that exists nowhere else (bn-13aze). The merged
//! entries stay in the index. Left alone, git (and every maw capture built on
//! a status) reads the user's entry as a DELETION of the merged one, and the
//! next capture of the workspace commits that phantom deletion: committed
//! work silently disappears from trunk.
//!
//! The fix is git's own mechanism for "the index is authoritative here, do
//! not look at the worktree": the skip-worktree bit. Each merged index entry
//! a checkout holds back from a kept path gets the bit, so `git status`,
//! `git add -A`, `git commit -a`, gix status and every maw snapshot see the
//! path as unchanged. A record file in the worktree's own git dir names the
//! kept paths, so:
//!
//! - the bit is re-applied after anything rewrites the index from a tree
//!   (an unstage, a reset) while the user's entry is still there;
//! - once the user's entry is gone (they moved or removed it), the bit is
//!   cleared and the record entry dropped, so git sees the real state again:
//!   a merged file put back reads as clean, nothing there reads as a real
//!   deletion that a capture will carry;
//! - `maw ws status`, `ws list` and `ws resolve --list` can show them and a
//!   merge of the workspace can refuse to carry a change at a kept path.
//!
//! Record format: zero or more `<kind>\0<oid-hex>\0<path-bytes>\0` triples.

use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};

use crate::error::GitError;
use crate::gix_repo::GixRepo;
use crate::types::{GitOid, KeptConflict, KeptKind};

/// File name of the record, inside the worktree's own git dir (`.git` for
/// the main worktree, `.git/worktrees/<name>` for a linked one).
pub const RECORD_FILE: &str = "maw-kept-conflicts";

fn record_path(repo: &GixRepo) -> PathBuf {
    repo.repo.git_dir().join(RECORD_FILE)
}

fn path_bytes(path: &Path) -> BString {
    gix::path::to_unix_separators_on_windows(gix::path::into_bstr(path)).into_owned()
}

/// The recorded kept conflicts, unreconciled. A missing record is empty; a
/// malformed one is an error (fail closed: the caller must not treat the
/// workspace as having none).
pub fn read_record(repo: &GixRepo) -> Result<Vec<KeptConflict>, GitError> {
    let bytes = match std::fs::read(record_path(repo)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(GitError::BackendError {
                message: format!("cannot read kept-conflict record: {e}"),
            });
        }
    };
    parse_record(&bytes).ok_or_else(|| GitError::BackendError {
        message: format!(
            "malformed kept-conflict record at {0} (compare `git status` with the files on \
             disk, then delete it to continue)",
            record_path(repo).display()
        ),
    })
}

fn parse_record(bytes: &[u8]) -> Option<Vec<KeptConflict>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let body = bytes.strip_suffix(b"\0")?;
    let fields: Vec<&[u8]> = body.split(|b| *b == 0).collect();
    if !fields.len().is_multiple_of(3) {
        return None;
    }
    let mut out = Vec::new();
    for triple in fields.chunks(3) {
        let kind = match triple[0] {
            b"directory" => KeptKind::Directory,
            b"file" => KeptKind::File,
            _ => return None,
        };
        let merged_in: GitOid = std::str::from_utf8(triple[1]).ok()?.parse().ok()?;
        if triple[2].is_empty() {
            return None;
        }
        let path = gix::path::try_from_byte_slice(triple[2])
            .ok()?
            .to_path_buf();
        out.push(KeptConflict {
            path,
            kind,
            merged_in,
        });
    }
    Some(out)
}

fn write_record(repo: &GixRepo, conflicts: &[KeptConflict]) -> Result<(), GitError> {
    let path = record_path(repo);
    if conflicts.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(GitError::BackendError {
                message: format!("cannot remove kept-conflict record: {e}"),
            }),
        };
    }
    let mut bytes = Vec::new();
    for c in conflicts {
        bytes.extend_from_slice(c.kind.as_str().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(c.merged_in.to_string().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&path_bytes(&c.path));
        bytes.push(0);
    }
    let tmp = path.with_extension("tmp");
    std::fs::File::create(&tmp)
        .and_then(|mut f| {
            // Synced: an empty record after a power loss would read as "none".
            std::io::Write::write_all(&mut f, &bytes)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| GitError::BackendError {
            message: format!("cannot write kept-conflict record: {e}"),
        })
}

/// Whether the user's entry the checkout kept is still on disk: a real
/// directory (kind `Directory`) or a file or symlink (kind `File`) at the
/// path. Unsure (an unreadable path, a symlinked parent) counts as present:
/// the safe direction keeps the merged entry hidden from captures.
pub fn obstruction_present(workdir: &Path, conflict: &KeptConflict) -> bool {
    let mut current = workdir.to_path_buf();
    let components: Vec<_> = conflict.path.components().collect();
    for (i, component) in components.iter().enumerate() {
        current.push(component);
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        let last = i + 1 == components.len();
        if !last {
            if meta.file_type().is_symlink() {
                return true;
            }
            if !meta.is_dir() {
                return false;
            }
            continue;
        }
        return match conflict.kind {
            KeptKind::Directory => meta.is_dir() && !meta.file_type().is_symlink(),
            KeptKind::File => !meta.is_dir() || meta.file_type().is_symlink(),
        };
    }
    false
}

/// Whether index entry `entry` is one of the merged entries `conflict`
/// holds back: the entry AT the path for a kept directory, the entries
/// strictly UNDER it for a kept file. Never anything else (an entry the
/// user added under their kept directory stays visible).
fn holds(conflict_path: &BStr, kind: KeptKind, entry: &BStr) -> bool {
    match kind {
        KeptKind::Directory => entry == conflict_path,
        KeptKind::File => {
            entry.len() > conflict_path.len()
                && entry.starts_with(conflict_path.as_bytes())
                && entry[conflict_path.len()] == b'/'
        }
    }
}

const SW: gix::index::entry::Flags = gix::index::entry::Flags::SKIP_WORKTREE;

fn set_skip_worktree(entry: &mut gix::index::Entry, on: bool) -> bool {
    use gix::index::entry::Flags;
    let has = entry.flags.contains(SW);
    if has == on {
        return false;
    }
    if on {
        entry.flags.insert(SW | Flags::EXTENDED);
    } else {
        entry.flags.remove(SW);
        if !entry.flags.contains(Flags::INTENT_TO_ADD) {
            entry.flags.remove(Flags::EXTENDED);
        }
        // Make git compare the content again, not trust a stale stat.
        entry.stat = gix::index::entry::Stat::default();
    }
    true
}

/// Apply the record to the index: the skip-worktree bit ON for the merged
/// entries of `present`, OFF for those of `gone`. Writes the index only
/// when a bit changed.
fn apply_bits(
    repo: &GixRepo,
    present: &[KeptConflict],
    gone: &[KeptConflict],
) -> Result<(), GitError> {
    if present.is_empty() && gone.is_empty() {
        return Ok(());
    }
    let mut index = match repo.repo.open_index() {
        Ok(i) => i,
        Err(e) => {
            // No index (a fresh worktree): nothing to mark.
            if !repo.repo.index_path().exists() {
                return Ok(());
            }
            return Err(GitError::BackendError {
                message: format!("cannot open index to apply kept conflicts: {e}"),
            });
        }
    };
    let present: Vec<(BString, KeptKind)> = present
        .iter()
        .map(|c| (path_bytes(&c.path), c.kind))
        .collect();
    let gone: Vec<(BString, KeptKind)> =
        gone.iter().map(|c| (path_bytes(&c.path), c.kind)).collect();
    let mut changed = false;
    for (entry, path) in index.entries_mut_with_paths() {
        if entry.flags.stage_raw() != 0 {
            continue;
        }
        if present
            .iter()
            .any(|(p, kind)| holds(p.as_bstr(), *kind, path))
        {
            changed |= set_skip_worktree(entry, true);
        } else if gone.iter().any(|(p, kind)| holds(p.as_bstr(), *kind, path)) {
            changed |= set_skip_worktree(entry, false);
        }
    }
    if changed {
        index
            .write(gix::index::write::Options::default())
            .map_err(|e| GitError::BackendError {
                message: format!("cannot write index while applying kept conflicts: {e}"),
            })?;
    }
    Ok(())
}

/// Bring the record and the index in line with the disk and return the kept
/// conflicts still in force. A conflict whose user entry is gone is dropped
/// and its merged entries become visible again; every other one has its
/// merged entries marked skip-worktree (again, if something rewrote the
/// index). No record: returns at once.
pub fn reconcile(repo: &GixRepo) -> Result<Vec<KeptConflict>, GitError> {
    let record = read_record(repo)?;
    if record.is_empty() {
        return Ok(record);
    }
    let Some(workdir) = repo.workdir.clone() else {
        return Ok(record);
    };
    let (present, gone): (Vec<_>, Vec<_>) = record
        .into_iter()
        .partition(|c| obstruction_present(&workdir, c));
    // Index first: while a bit may still be set, the record that lets a later
    // reconcile clear it must stay. If the index write fails (a lock, a full
    // disk), the next reconcile finds the same state and tries again.
    apply_bits(repo, &present, &gone)?;
    if !gone.is_empty() {
        write_record(repo, &present)?;
    }
    Ok(present)
}

/// Whether the tree of commit `at` has the merged side of `c`: a file (or
/// symlink) where the user has a directory, a directory where they have a
/// file. Looked up by raw bytes, so any path name works.
pub fn has_merged_side(repo: &GixRepo, at: GitOid, c: &KeptConflict) -> Result<bool, GitError> {
    let err = |e: String| GitError::BackendError {
        message: format!("cannot read '{}' in {at}: {e}", c.path.display()),
    };
    let tree = repo
        .repo
        .find_object(gix::ObjectId::from_bytes_or_panic(at.as_bytes()))
        .map_err(|e| err(e.to_string()))?
        .peel_to_tree()
        .map_err(|e| err(e.to_string()))?;
    let entry = tree
        .lookup_entry_by_path(&c.path)
        .map_err(|e| err(e.to_string()))?;
    Ok(entry.is_some_and(|e| {
        e.mode().is_tree()
            == match c.kind {
                KeptKind::Directory => false,
                KeptKind::File => true,
            }
    }))
}

/// Best-effort [`reconcile`] for read paths (status, snapshots): an error is
/// logged, never fatal, and leaves the index as it was (the merged entries
/// stay hidden from captures, the safe direction).
pub fn reconcile_quietly(repo: &GixRepo) {
    if let Err(e) = reconcile(repo) {
        tracing::warn!("kept-conflict reconcile failed: {e}");
    }
}

/// Add `new` to the record (replacing entries at the same paths).
pub fn note(repo: &GixRepo, new: Vec<KeptConflict>) -> Result<(), GitError> {
    if new.is_empty() {
        return Ok(());
    }
    let mut all = read_record(repo)?;
    all.retain(|c| !new.iter().any(|n| n.path == c.path));
    all.extend(new);
    write_record(repo, &all)
}

/// After a full checkout to `target_index` (the target tree as an index):
/// the record becomes `new` plus every earlier entry whose user side is
/// still on disk AND whose conflict shape is still in the target (a
/// non-directory at the path for a kept directory, entries under it for a
/// kept file). `old` is the record as read before the checkout; the caller
/// has already set the bits for `new`.
pub fn replace_after_checkout(
    repo: &GixRepo,
    workdir: &Path,
    old: Vec<KeptConflict>,
    new: Vec<KeptConflict>,
    target_index: &gix::index::File,
) -> Result<(), GitError> {
    if old.is_empty() && new.is_empty() {
        return Ok(());
    }
    let mut all = new;
    for c in old {
        if all.iter().any(|n| n.path == c.path) || !obstruction_present(workdir, &c) {
            continue;
        }
        let p = path_bytes(&c.path);
        let shape = target_index
            .entries()
            .iter()
            .any(|e| holds(p.as_bstr(), c.kind, e.path(target_index)));
        if shape {
            all.push(c);
        }
    }
    write_record(repo, &all)
}

/// Drop `paths` from the record and clear the skip-worktree bit of their
/// merged entries, so the worktree's real state there shows (and is
/// captured) again: the user accepts their own entry. Returns the paths
/// that were recorded.
pub fn forget(repo: &GixRepo, paths: &[PathBuf]) -> Result<Vec<PathBuf>, GitError> {
    let record = read_record(repo)?;
    let (gone, keep): (Vec<_>, Vec<_>) = record.into_iter().partition(|c| paths.contains(&c.path));
    if gone.is_empty() {
        return Ok(Vec::new());
    }
    // Index first, as in [`reconcile`]: a failure in between leaves the path
    // recorded (not accepted), never hidden without a record.
    apply_bits(repo, &[], &gone)?;
    write_record(repo, &keep)?;
    Ok(gone.into_iter().map(|c| c.path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trips_and_rejects_garbage() {
        let oid: GitOid = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let conflicts = vec![
            KeptConflict {
                path: PathBuf::from("d"),
                kind: KeptKind::Directory,
                merged_in: oid,
            },
            KeptConflict {
                path: PathBuf::from("a b/c"),
                kind: KeptKind::File,
                merged_in: oid,
            },
        ];
        let mut bytes = Vec::new();
        for c in &conflicts {
            bytes.extend_from_slice(c.kind.as_str().as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(c.merged_in.to_string().as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(&path_bytes(&c.path));
            bytes.push(0);
        }
        assert_eq!(parse_record(&bytes), Some(conflicts));
        assert_eq!(parse_record(b""), Some(Vec::new()));
        assert_eq!(parse_record(b"directory\0zz\0d\0"), None);
        assert_eq!(parse_record(b"bogus\0"), None);
        assert_eq!(
            parse_record(b"dir\x000123456789abcdef0123456789abcdef01234567\0d\0"),
            None
        );
    }

    #[test]
    fn holds_matches_only_the_merged_side() {
        let d = BString::from("d");
        assert!(holds(d.as_bstr(), KeptKind::Directory, b"d".as_bstr()));
        assert!(!holds(d.as_bstr(), KeptKind::Directory, b"d/x".as_bstr()));
        assert!(!holds(d.as_bstr(), KeptKind::File, b"d".as_bstr()));
        assert!(holds(d.as_bstr(), KeptKind::File, b"d/x".as_bstr()));
        assert!(!holds(d.as_bstr(), KeptKind::File, b"dx/y".as_bstr()));
        assert!(!holds(d.as_bstr(), KeptKind::Directory, b"dd".as_bstr()));
    }
}
