//! gix-backed checkout and index operations.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BString, ByteSlice};

use crate::error::GitError;
use crate::gix_repo::GixRepo;
use crate::types::{CheckoutReport, EntryMode, GitOid, IndexEntry};

pub fn checkout_tree(repo: &GixRepo, oid: GitOid, workdir: &Path) -> Result<(), GitError> {
    checkout_tree_report(repo, oid, workdir).map(|_| ())
}

/// [`checkout_tree`], returning what it left undone on purpose (bn-13aze).
pub fn checkout_tree_report(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
) -> Result<CheckoutReport, GitError> {
    checkout_tree_report_captured(repo, oid, workdir, &[])
}

/// [`checkout_tree_report`], where the untracked files at `captured`
/// (worktree-relative) are already held elsewhere by the caller (a pinned
/// recovery commit), so they do not by themselves make a directory in the
/// way worth keeping. Ignored files, untracked files not listed and empty
/// directories still do. (bn-13aze)
pub fn checkout_tree_report_captured(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
    captured: &[std::path::PathBuf],
) -> Result<CheckoutReport, GitError> {
    checkout_tree_inner(repo, oid, workdir, captured, None)
}

/// What an in-place update ([`update_worktree`]) leaves alone.
struct InPlace<'a> {
    /// The commit the worktree is at (plus uncommitted changes).
    base: GitOid,
    /// Paths that differ between the two commits but must not be written.
    hold: &'a [std::path::PathBuf],
}

/// Move a worktree from commit `base` to `oid` by writing ONLY the paths that
/// differ between the two and are not in `hold` (bn-1v7b5). Every other file
/// is neither read nor written, so uncommitted changes there, including ones
/// another program makes during the update, survive. HEAD then points at
/// `branch`, or is detached at `oid`.
///
/// The index holds `oid`'s tree; an entry that was not written has an empty
/// stat, so git compares it with the worktree on its next refresh.
pub fn update_worktree(
    repo: &GixRepo,
    base: GitOid,
    oid: GitOid,
    workdir: &Path,
    hold: &[std::path::PathBuf],
    branch: Option<&str>,
) -> Result<CheckoutReport, GitError> {
    let in_place = InPlace { base, hold };
    let report = checkout_tree_inner(repo, oid, workdir, &[], Some(&in_place))?;
    match branch {
        Some(branch) => set_head_to_branch(repo, branch)?,
        None => set_head(repo, oid)?,
    }
    Ok(report)
}

#[expect(
    clippy::too_many_lines,
    reason = "checkout is a sequential git plumbing operation"
)]
fn checkout_tree_inner(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
    captured: &[std::path::PathBuf],
    in_place: Option<&InPlace<'_>>,
) -> Result<CheckoutReport, GitError> {
    // This rewrites the working tree, which may add/remove/edit
    // `.gitattributes` files that the memoized LFS matcher read off disk
    // (bn-2fps). HEAD need not move, so drop the cache explicitly.
    #[cfg(feature = "lfs")]
    repo.invalidate_attrs_cache();

    let tree_oid = tree_of(repo, oid)?;
    // bn-k8848: before anything changes, so that an unreadable record stops
    // the checkout instead of being replaced.
    let old_conflicts = crate::kept_impl::read_record(repo)?;

    // Build index from tree using the high-level API (handles protect_options internally).
    let mut index_file =
        repo.repo
            .index_from_tree(&tree_oid)
            .map_err(|e| GitError::BackendError {
                message: format!("failed to create index from tree {tree_oid}: {e}"),
            })?;

    // Collect all paths in the target tree so we can remove stale files after checkout.
    let tree_paths: HashSet<BString> = index_file
        .entries()
        .iter()
        .map(|entry| entry.path(&index_file).to_owned())
        .collect();

    // Capture the paths tracked by the CURRENT (pre-checkout) on-disk index.
    // `git checkout --force` removes only TRACKED files absent from the target
    // tree; untracked files are preserved. We read the old index now, before
    // it is overwritten with the target index below. If no index is readable,
    // the tracked set is empty → we never delete a file we can't prove was
    // tracked, which is the safe (no-data-loss) default. (bn-29x0)
    // bn-k8848: with each entry's id, mode and skip-worktree bit, to tell a
    // kept path's MERGED entry (new or changed, or already kept) from one
    // the target did not change (then the entry in the way is the user's own
    // change, and stays visible as one).
    let old_entries: std::collections::HashMap<
        BString,
        (gix::ObjectId, gix::index::entry::Mode, bool),
    > = repo.repo.open_index().map_or_else(
        |_| std::collections::HashMap::new(),
        |idx| {
            idx.entries()
                .iter()
                .map(|entry| {
                    (
                        entry.path(&idx).to_owned(),
                        (
                            entry.id,
                            entry.mode,
                            entry
                                .flags
                                .contains(gix::index::entry::Flags::SKIP_WORKTREE),
                        ),
                    )
                })
                .collect()
        },
    );
    let old_tracked: HashSet<BString> = old_entries.keys().cloned().collect();

    // bn-13aze: a target file (or symlink) where the worktree has a real
    // directory holding uncommitted content (ignored or untracked files,
    // empty directories) would make gix `remove_dir_all` that directory.
    // The target's entry is committed and recoverable from the target commit;
    // the directory's ignored content exists nowhere else. Keep the
    // directory: hold its entry back from the checkout, put it back into
    // the index afterwards (with an empty stat, so the path shows as
    // changed), and report it.
    let kept = {
        let mut held: HashSet<BString> = old_tracked.clone();
        held.extend(captured.iter().map(|p| {
            gix::path::to_unix_separators_on_windows(gix::path::into_bstr(p.as_path())).into_owned()
        }));
        let dirs = directories_in_the_way(&index_file, workdir, &held);
        let files = files_in_the_way(&index_file, workdir, &held);
        (dirs, files)
    };
    let (kept, kept_files) = kept;
    let mut held_back: Vec<(
        gix::ObjectId,
        gix::index::entry::Flags,
        gix::index::entry::Mode,
        BString,
    )> = Vec::new();
    if !kept.is_empty() || !kept_files.is_empty() {
        let kept_set: HashSet<&BString> = kept.iter().collect();
        index_file.remove_entries(|_, path, entry| {
            // bn-13aze: a kept directory's own entry, and every entry under
            // a kept file (the target's directory there is not written).
            let hold = kept_set.contains(&path.to_owned())
                || kept_files.iter().any(|f| {
                    path.len() > f.len() && path.starts_with(f.as_slice()) && path[f.len()] == b'/'
                });
            if hold {
                held_back.push((entry.id, entry.flags, entry.mode, path.to_owned()));
            }
            hold
        });
    }

    // bn-1v7b5: in place, take every entry that must not be written out of the
    // checkout: unchanged since the base, or held by the caller.
    let mut untouched: Vec<(
        gix::ObjectId,
        gix::index::entry::Flags,
        gix::index::entry::Mode,
        BString,
    )> = Vec::new();
    let base_stale: Option<HashSet<BString>> = if let Some(u) = in_place {
        let base_tree = tree_of(repo, u.base)?;
        let base_index =
            repo.repo
                .index_from_tree(&base_tree)
                .map_err(|e| GitError::BackendError {
                    message: format!("failed to create index from tree {base_tree}: {e}"),
                })?;
        let base: std::collections::HashMap<BString, _> = base_index
            .entries()
            .iter()
            .map(|e| (e.path(&base_index).to_owned(), (e.id, e.mode)))
            .collect();
        let hold: HashSet<BString> = u
            .hold
            .iter()
            .map(|p| {
                gix::path::to_unix_separators_on_windows(gix::path::into_bstr(p.as_path()))
                    .into_owned()
            })
            .collect();
        index_file.remove_entries(|_, path, entry| {
            let path = path.to_owned();
            let skip = hold.contains(&path) || base.get(&path) == Some(&(entry.id, entry.mode));
            if skip {
                let mut flags = entry.flags;
                if old_entries.get(&path).is_some_and(|(_, _, sw)| *sw) {
                    flags.insert(
                        gix::index::entry::Flags::SKIP_WORKTREE
                            | gix::index::entry::Flags::EXTENDED,
                    );
                }
                untouched.push((entry.id, flags, entry.mode, path));
            }
            skip
        });
        // Only what the base had, and the caller does not hold, is stale:
        // never a file that is merely in the index.
        Some(base.into_keys().filter(|p| !hold.contains(p)).collect())
    } else {
        None
    };

    // Get checkout options from the repository configuration.
    let mut opts = repo
        .repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(|e| GitError::BackendError {
            message: format!("failed to get checkout options: {e}"),
        })?;
    opts.overwrite_existing = true;
    opts.destination_is_initially_empty = false;
    let fs_has_exec_bit = opts.fs.executable_bit;

    // When the `lfs` feature is on, maw-lfs handles LFS smudge/clean itself
    // in a post-pass. Clear external filter drivers here so gix does NOT
    // spawn git-lfs (or any other filter binary) as a subprocess during
    // checkout. Built-in filters (ident, text, eol) remain available.
    #[cfg(feature = "lfs")]
    {
        opts.filters.options_mut().drivers.clear();
    }

    let objects = repo
        .repo
        .objects
        .clone()
        .into_arc()
        .map_err(|e| GitError::BackendError {
            message: format!("failed to convert object store to Arc: {e}"),
        })?;

    // gix panics on an index whose every entry was held back.
    let outcome = if index_file.entries().is_empty() {
        gix::worktree::state::checkout::Outcome::default()
    } else {
        gix::worktree::state::checkout(
            &mut index_file,
            workdir,
            objects,
            &gix::progress::Discard,
            &gix::progress::Discard,
            &AtomicBool::new(false),
            opts,
        )
        .map_err(|e| GitError::BackendError {
            message: format!("checkout failed: {e}"),
        })?
    };

    if !outcome.errors.is_empty() {
        let first = &outcome.errors[0];
        return Err(GitError::BackendError {
            message: format!(
                "checkout had {} error(s), first: {}: {}",
                outcome.errors.len(),
                first.path,
                first.error,
            ),
        });
    }

    // bn-2nnuz: gix writes over an existing file in place and only ever ADDS
    // the executable bit (`finalize_entry`), so a target entry of mode 100644
    // that lands on an executable file keeps `+x` — the worktree then shows
    // a mode change and the next commit reverts the target's mode. Clear it,
    // like `git checkout` (which recreates the file with the entry's mode).
    if fs_has_exec_bit {
        clear_stale_exec_bits(&mut index_file, workdir)?;
    }

    // LFS smudge post-pass: replace any LFS pointer files with real content
    // from the local store. Best-effort — logs and continues on errors.
    // Objects missing from the local store stay as pointer text with a warn.
    //
    // Returns the repo-relative paths of files that were smudged so we can
    // update their index stat entries below.
    #[cfg(feature = "lfs")]
    let smudged_paths = match smudge_lfs_pointers(&index_file, workdir, repo) {
        Ok(paths) => paths,
        Err(e) => {
            tracing::warn!("lfs smudge post-pass failed: {e}");
            Vec::new()
        }
    };

    // Update index stat entries for smudged files. After smudge, the
    // on-disk file has different size/mtime than the pointer text that gix
    // checked out. If we don't update the stat cache, `git status` reports
    // every smudged LFS file as "modified" (phantom dirty state).
    #[cfg(feature = "lfs")]
    for rel_path in &smudged_paths {
        let full = workdir.join(rel_path);
        let Ok(meta) = gix::index::fs::Metadata::from_path_no_follow(&full) else {
            continue;
        };
        let Ok(new_stat) = gix::index::entry::Stat::from_fs(&meta) else {
            continue;
        };
        // Find the entry by path and update its stat.
        if let Some(idx) = index_file
            .entries()
            .iter()
            .position(|e| e.path(&index_file).to_str().ok() == Some(rel_path.as_str()))
        {
            index_file.entries_mut()[idx].stat = new_stat;
        }
    }

    if !untouched.is_empty() {
        // An empty stat makes git compare the content. For an LFS file that
        // only works with git-lfs configured, so compare that one here.
        #[cfg(feature = "lfs")]
        let attrs = maw_lfs::AttrsMatcher::from_workdir(workdir).ok();
        for (id, flags, mode, path) in untouched {
            #[cfg(feature = "lfs")]
            let stat = path
                .to_str()
                .ok()
                .filter(|p| attrs.as_ref().is_some_and(|a| a.is_lfs(p)))
                .and_then(|p| stat_of_unmodified_lfs_file(repo, workdir, id, p))
                .unwrap_or_default();
            #[cfg(not(feature = "lfs"))]
            let stat = gix::index::entry::Stat::default();
            index_file.dangerously_push_entry(stat, id, flags, mode, path.as_bstr());
        }
        index_file.sort_entries();
    }

    // bn-13aze: the kept directories' paths hold the target's entries in
    // the index; an empty stat makes git compare them against the worktree.
    //
    // bn-k8848: a MERGED entry held back (new or changed relative to the
    // pre-checkout index, or already kept there) gets the skip-worktree bit:
    // the user's directory (or file) in its place is not a deletion of it,
    // and no `git add -A`, `git commit -a` or maw capture may read it as
    // one. The kept path is recorded for this worktree (see `kept_impl`).
    // An entry the target did not change stays visible: the user's entry
    // there is their own change.
    let mut new_conflicts: Vec<crate::types::KeptConflict> = Vec::new();
    if !held_back.is_empty() {
        let mut marked: HashSet<BString> = HashSet::new();
        for (id, flags, mode, path) in &held_back {
            let merged = old_entries
                .get(path)
                .is_none_or(|(old_id, old_mode, old_sw)| {
                    *old_sw || old_id != id || old_mode != mode
                });
            let mut flags = *flags;
            if merged {
                flags.insert(
                    gix::index::entry::Flags::SKIP_WORKTREE | gix::index::entry::Flags::EXTENDED,
                );
                marked.insert(path.clone());
            }
            index_file.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                *id,
                flags,
                *mode,
                path.as_bstr(),
            );
        }
        index_file.sort_entries();
        for k in &kept {
            if marked.contains(k)
                && let Ok(p) = gix::path::try_from_bstr(k.as_bstr())
            {
                new_conflicts.push(crate::types::KeptConflict {
                    path: p.into_owned(),
                    kind: crate::types::KeptKind::Directory,
                    merged_in: oid,
                });
            }
        }
        for f in &kept_files {
            let any_marked = marked
                .iter()
                .any(|m| m.len() > f.len() && m.starts_with(f.as_slice()) && m[f.len()] == b'/');
            if any_marked && let Ok(p) = gix::path::try_from_bstr(f.as_bstr()) {
                new_conflicts.push(crate::types::KeptConflict {
                    path: p.into_owned(),
                    kind: crate::types::KeptKind::File,
                    merged_in: oid,
                });
            }
        }
    }
    // bn-k8848: the record goes down before the index that carries the
    // bits, so a crash between the two leaves a record the next reconcile
    // re-applies, never bits nobody can account for.
    crate::kept_impl::replace_after_checkout(
        repo,
        workdir,
        old_conflicts,
        new_conflicts,
        &index_file,
    )?;

    // Write the index to disk. gix::worktree::state::checkout updates
    // stat info in the in-memory index but does not persist it.
    {
        let index_path = repo.repo.index_path();
        let mut persisted = gix::index::File::from_state(index_file.into(), index_path);
        persisted
            .write(gix::index::write::Options::default())
            .map_err(|e| GitError::BackendError {
                message: format!("failed to write index after checkout: {e}"),
            })?;
    }

    // Remove tracked working-tree files no longer present in the target tree
    // (matches `git checkout --force`). Untracked files are preserved — see
    // `remove_stale_files` and bn-29x0.
    remove_stale_files(
        workdir,
        &tree_paths,
        base_stale.as_ref().unwrap_or(&old_tracked),
    )?;

    let to_paths = |v: &[BString]| -> Vec<std::path::PathBuf> {
        v.iter()
            .filter_map(|p| gix::path::try_from_bstr(p.as_bstr()).ok())
            .map(std::borrow::Cow::into_owned)
            .collect()
    };
    Ok(CheckoutReport {
        kept_directories: to_paths(&kept),
        kept_files: to_paths(&kept_files),
    })
}

/// The tree of `oid` (a commit or a tree).
fn tree_of(repo: &GixRepo, oid: GitOid) -> Result<gix::ObjectId, GitError> {
    let gix_oid = gix::ObjectId::from_bytes_or_panic(oid.as_bytes());
    // If oid is a commit, resolve to its tree.
    Ok({
        let obj = repo
            .repo
            .find_object(gix_oid)
            .map_err(|e| GitError::NotFound {
                message: format!("object {oid}: {e}"),
            })?;
        match obj.kind {
            gix::object::Kind::Commit => {
                let commit = obj.into_commit();
                commit
                    .tree_id()
                    .map_err(|e| GitError::BackendError {
                        message: format!("failed to get tree from commit {oid}: {e}"),
                    })?
                    .detach()
            }
            gix::object::Kind::Tree => gix_oid,
            other => {
                return Err(GitError::BackendError {
                    message: format!("expected commit or tree, got {other}"),
                });
            }
        }
    })
}

/// See [`GixRepo::directories_checkout_would_keep`]. (bn-13aze)
pub fn directories_checkout_would_keep(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
) -> Result<Vec<std::path::PathBuf>, GitError> {
    let tree_oid = tree_of(repo, oid)?;
    let index_file = repo
        .repo
        .index_from_tree(&tree_oid)
        .map_err(|e| GitError::BackendError {
            message: format!("failed to create index from tree {tree_oid}: {e}"),
        })?;
    let tracked: HashSet<BString> = repo.repo.open_index().map_or_else(
        |_| HashSet::new(),
        |idx| {
            idx.entries()
                .iter()
                .map(|entry| entry.path(&idx).to_owned())
                .collect()
        },
    );
    let mut kept = directories_in_the_way(&index_file, workdir, &tracked);
    kept.extend(files_in_the_way(&index_file, workdir, &tracked));
    Ok(kept
        .iter()
        .filter_map(|p| gix::path::try_from_bstr(p.as_bstr()).ok())
        .map(std::borrow::Cow::into_owned)
        .collect())
}

/// The target-tree entries (files, executables, symlinks; never gitlinks)
/// whose path is a real directory in `workdir` holding content not in
/// `tracked`: an untracked or ignored file or symlink, or an empty directory
/// (the directory itself may be empty). Checking such a path out would
/// delete that content for good. (bn-13aze)
///
/// Nothing is followed through a symlink: a path with a symlinked (or
/// missing) parent is skipped (the checkout never writes through it), a
/// symlink at the path is not a directory (replacing the link touches
/// nothing behind it), and a symlink inside the directory counts as content.
fn directories_in_the_way(
    index_file: &gix::index::File,
    workdir: &Path,
    tracked: &HashSet<BString>,
) -> Vec<BString> {
    let mut kept = Vec::new();
    for entry in index_file.entries() {
        if entry.mode == gix::index::entry::Mode::COMMIT {
            continue;
        }
        let path = entry.path(index_file);
        let Ok(rel) = gix::path::try_from_bstr(path) else {
            continue;
        };
        let rel: &Path = rel.as_ref();
        if rel.as_os_str().is_empty() || has_symlinked_parent(workdir, rel) {
            continue;
        }
        let full = workdir.join(rel);
        if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir())
            && holds_uncommitted_content(&full, path, tracked)
        {
            kept.push(path.to_owned());
        }
    }
    kept
}

/// The worktree files and symlinks not in `tracked` (ignored, or untracked
/// and not captured by the caller) that sit where a target-tree entry needs
/// a parent DIRECTORY (the target adds `d/x`, the worktree has file `d`).
/// gix would unlink each one for good; the checkout keeps it instead and
/// writes none of the target's entries under it. (bn-13aze)
///
/// Only a leading component reached through real directories counts; the
/// first non-directory component is the obstacle.
fn files_in_the_way(
    index_file: &gix::index::File,
    workdir: &Path,
    tracked: &HashSet<BString>,
) -> Vec<BString> {
    let mut kept: std::collections::BTreeSet<BString> = std::collections::BTreeSet::new();
    for entry in index_file.entries() {
        let path = entry.path(index_file);
        let components: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
        let mut current = workdir.to_path_buf();
        let mut prefix = BString::default();
        for component in components.iter().take(components.len().saturating_sub(1)) {
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(component);
            let Ok(name) = gix::path::try_from_byte_slice(component) else {
                break;
            };
            current.push(name);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    if !tracked.contains(&prefix) {
                        kept.insert(prefix.clone());
                    }
                    break;
                }
                Err(_) => break,
            }
        }
    }
    kept.into_iter().collect()
}

/// Whether directory `dir` (at repo path `rel`) is empty or holds, at any
/// depth, an empty directory or a file or symlink not in `tracked`. Fails
/// safe: anything unreadable counts as content. Symlinks are never followed.
fn holds_uncommitted_content(
    dir: &Path,
    rel: &gix::bstr::BStr,
    tracked: &HashSet<BString>,
) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut empty = true;
    for child in entries {
        let Ok(child) = child else {
            return true;
        };
        empty = false;
        let name = child.file_name();
        let Ok(name) = gix::path::os_str_into_bstr(&name) else {
            return true;
        };
        let mut child_rel = rel.to_owned();
        child_rel.push(b'/');
        child_rel.extend_from_slice(name);
        // `DirEntry::file_type` does not follow symlinks.
        let Ok(kind) = child.file_type() else {
            return true;
        };
        if kind.is_dir() {
            if holds_uncommitted_content(&child.path(), child_rel.as_bstr(), tracked) {
                return true;
            }
        } else if !tracked.contains(&child_rel) {
            return true;
        }
    }
    empty
}

/// Clear the executable bit of every checked-out regular file whose index
/// entry is a plain (non-executable) blob, refreshing the entry's stat so the
/// chmod's ctime change does not make the file look modified. (bn-2nnuz)
///
/// Only regular files are touched and nothing is followed through a symlink:
/// the leaf is `lstat`ed, and a path with a symlinked (or missing) parent
/// component inside `workdir` is skipped — gix never writes through one.
#[cfg(unix)]
fn clear_stale_exec_bits(
    index_file: &mut gix::index::File,
    workdir: &Path,
) -> Result<(), GitError> {
    use std::os::unix::fs::PermissionsExt;

    let mut fixes: Vec<(usize, gix::index::entry::Stat)> = Vec::new();
    for (idx, entry) in index_file.entries().iter().enumerate() {
        if entry.mode != gix::index::entry::Mode::FILE
            || entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        {
            continue;
        }
        let Ok(rel) = gix::path::try_from_bstr(entry.path(index_file)) else {
            continue;
        };
        let full = workdir.join(&rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        let mode = meta.permissions().mode();
        if !meta.is_file() || mode & 0o111 == 0 || has_symlinked_parent(workdir, &rel) {
            continue;
        }
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode & !0o111)).map_err(
            |e| GitError::BackendError {
                message: format!(
                    "failed to clear executable bit of '{}' after checkout: {e}",
                    rel.display()
                ),
            },
        )?;
        if let Ok(meta) = gix::index::fs::Metadata::from_path_no_follow(&full)
            && let Ok(stat) = gix::index::entry::Stat::from_fs(&meta)
        {
            fixes.push((idx, stat));
        }
    }
    let entries = index_file.entries_mut();
    for (idx, stat) in fixes {
        entries[idx].stat = stat;
    }
    Ok(())
}

#[cfg(not(unix))]
fn clear_stale_exec_bits(
    _index_file: &mut gix::index::File,
    _workdir: &Path,
) -> Result<(), GitError> {
    Ok(())
}

/// Whether any proper parent component of `rel` inside `root` is a symlink
/// (or cannot be `lstat`ed).
#[cfg(unix)]
fn has_symlinked_parent(root: &Path, rel: &Path) -> bool {
    let Some(parent) = rel.parent() else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in parent.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if !meta.file_type().is_symlink() => {}
            _ => return true,
        }
    }
    false
}

/// Self-contained LFS smudge for an existing worktree: open repo, smudge
/// pointer files, restore any LFS files that are in the HEAD tree but
/// missing from disk (happens when git-lfs smudge fails on `git checkout`),
/// update index stats, rewrite index.
///
/// Used by maw-cli after `git checkout` CLI calls where git-lfs may have
/// failed to smudge files with missing objects.
#[cfg(feature = "lfs")]
pub fn lfs_smudge_worktree_at(ws_path: &Path, target_commit: &str) -> Result<(), GitError> {
    let repo = GixRepo::open(ws_path)?;

    // Resolve the target commit to its tree. This is the tree we WANT on
    // disk, which may differ from HEAD if checkout failed.
    let target_oid =
        gix::ObjectId::from_hex(target_commit.as_bytes()).map_err(|e| GitError::BackendError {
            message: format!("bad target OID '{target_commit}': {e}"),
        })?;

    // First: restore LFS files that are in the target tree but missing from
    // disk. `git checkout` + git-lfs may skip files entirely when the LFS
    // object isn't in the local store.
    let mut restored: Vec<String> = Vec::new();
    if let Ok(obj) = repo.repo.find_object(target_oid) {
        let tree_id = match obj.kind {
            gix::object::Kind::Commit => obj.into_commit().tree_id().ok().map(gix::Id::detach),
            gix::object::Kind::Tree => Some(target_oid),
            _ => None,
        };
        if let Some(tid) = tree_id
            && let Ok(tree) = repo.repo.find_tree(tid)
        {
            let attrs = maw_lfs::AttrsMatcher::from_workdir(ws_path)
                .unwrap_or_else(|_| maw_lfs::AttrsMatcher::empty());
            restore_missing_lfs_from_tree(&repo, &tree, ws_path, &attrs, "", &mut restored);
        }
    }

    // Second: normal smudge pass on files that ARE on disk (replace pointers
    // with real content when the object is in the local store).
    let index = repo.repo.open_index().map_err(|e| GitError::BackendError {
        message: format!("failed to open index: {e}"),
    })?;
    let smudged = smudge_lfs_pointers(&index, ws_path, &repo)?;

    let all_changed: Vec<String> = smudged.into_iter().chain(restored).collect();
    if all_changed.is_empty() {
        return Ok(());
    }

    // Re-read index (may have changed after git add from restores),
    // update stat cache, rewrite.
    let index = repo.repo.open_index().map_err(|e| GitError::BackendError {
        message: format!("failed to re-open index: {e}"),
    })?;
    let mut index_state: gix::index::State = index.into();
    for rel_path in &all_changed {
        let full = ws_path.join(rel_path);
        let Ok(meta) = gix::index::fs::Metadata::from_path_no_follow(&full) else {
            continue;
        };
        let Ok(new_stat) = gix::index::entry::Stat::from_fs(&meta) else {
            continue;
        };
        if let Some(idx) = index_state
            .entries()
            .iter()
            .position(|e| e.path(&index_state).to_str().ok() == Some(rel_path.as_str()))
        {
            index_state.entries_mut()[idx].stat = new_stat;
        }
    }
    let index_path = repo.repo.index_path();
    let mut persisted = gix::index::File::from_state(index_state, index_path);
    persisted
        .write(gix::index::write::Options::default())
        .map_err(|e| GitError::BackendError {
            message: format!("failed to rewrite index after smudge: {e}"),
        })?;
    Ok(())
}

/// Walk the HEAD tree and restore any LFS-tracked files that are missing
/// from the working directory. Writes the pointer text from the committed
/// blob to disk and runs `git add <path>` to update the index.
#[cfg(feature = "lfs")]
fn restore_missing_lfs_from_tree(
    repo: &GixRepo,
    tree: &gix::Tree<'_>,
    workdir: &Path,
    attrs: &maw_lfs::AttrsMatcher,
    prefix: &str,
    restored: &mut Vec<String>,
) {
    use gix::bstr::ByteSlice;

    for entry_result in tree.iter() {
        let Ok(entry) = entry_result else { continue };
        let name = entry.inner.filename.to_str().unwrap_or("");

        if entry.inner.mode.is_tree() {
            let subtree_id = gix::ObjectId::from(entry.inner.oid);
            if let Ok(subtree) = repo.repo.find_tree(subtree_id) {
                let sub_prefix = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                restore_missing_lfs_from_tree(
                    repo,
                    &subtree,
                    workdir,
                    attrs,
                    &sub_prefix,
                    restored,
                );
            }
            continue;
        }

        if !entry.inner.mode.is_blob() {
            continue;
        }

        let rel_path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };

        if !attrs.is_lfs(&rel_path) {
            continue;
        }

        let full_path = workdir.join(&rel_path);
        if has_symlinked_parent(workdir, Path::new(&rel_path))
            || !matches!(full_path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            continue; // Already on disk — the normal smudge pass handles it.
        }

        // File missing from disk. Read the committed blob and write it.
        let blob_id = gix::ObjectId::from(entry.inner.oid);
        let Ok(obj) = repo.repo.find_object(blob_id) else {
            continue;
        };
        let data = obj.data.clone();
        if data.is_empty() {
            // Empty file — just touch it.
            if let Some(parent) = full_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&full_path, &data);
            restored.push(rel_path);
            continue;
        }

        // Write whatever the blob contains (pointer text, or raw content
        // if the file was un-LFS'd).
        if let Some(parent) = full_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(&full_path, &data).is_ok() {
            tracing::warn!(path = %rel_path, "lfs: restored missing file from tree");
            restored.push(rel_path);
        }
    }
}

/// Crate-internal entry point for the LFS smudge post-pass, callable from
/// `worktree_impl::worktree_add` and `checkout_tree`.
/// Returns the repo-relative paths of files that were smudged.
#[cfg(feature = "lfs")]
pub fn smudge_lfs_pointers_public(
    index: &gix::index::File,
    workdir: &Path,
    repo: &GixRepo,
) -> Result<Vec<String>, GitError> {
    smudge_lfs_pointers(index, workdir, repo)
}

/// The stat of the LFS file at `rel_path`, if it holds the content that the
/// pointer blob `id` names, and did not change while it was read.
#[cfg(feature = "lfs")]
pub fn stat_of_unmodified_lfs_file(
    repo: &GixRepo,
    workdir: &Path,
    id: gix::ObjectId,
    rel_path: &str,
) -> Option<gix::index::entry::Stat> {
    let rel = Path::new(rel_path);
    if has_symlinked_parent(workdir, rel) {
        return None;
    }
    let full = workdir.join(rel);
    let stat = || {
        let meta = gix::index::fs::Metadata::from_path_no_follow(&full).ok()?;
        (meta.is_file()).then(|| gix::index::entry::Stat::from_fs(&meta).ok())?
    };
    let before = stat()?;
    let pointer = maw_lfs::git_lfs_decode(&repo.repo.find_object(id).ok()?.data)?;
    // Not read into memory, and not read at all unless its size is right.
    let mut file = std::fs::File::open(&full).ok()?;
    let len = file.metadata().ok()?.len();
    let same = len == pointer.size && pointer.is_smudged_reader(&mut file).ok()?;
    (same && stat()? == before).then_some(before)
}

/// Returns the repo-relative paths of files that were successfully smudged.
#[cfg(feature = "lfs")]
fn smudge_lfs_pointers(
    index: &gix::index::File,
    workdir: &Path,
    repo: &GixRepo,
) -> Result<Vec<String>, GitError> {
    use std::io::Write;

    let mut smudged: Vec<String> = Vec::new();

    let attrs =
        maw_lfs::AttrsMatcher::from_workdir(workdir).map_err(|e| GitError::BackendError {
            message: format!("lfs attrs: {e}"),
        })?;

    // Open (or create) the LFS store under the COMMON git dir, not the
    // per-worktree git dir. Every maw workspace other than the default one is
    // a linked worktree, whose `git_dir()` is the private
    // `<common>/worktrees/<name>/` admin directory — but LFS objects are
    // fetched/pushed once and shared at `<common>/lfs/objects/`. Using
    // `git_dir()` here silently pointed the smudge pass at an
    // always-empty per-worktree `lfs/objects/` directory, so every object
    // looked "missing from the local store" even when it was present in the
    // real (common) store, and the pointer was left on disk with only a
    // `tracing::warn!` (bn-1ero symptom 1). See `GixRepo::common_dir` and the
    // matching fix in `lfs_clean.rs` (write side).
    let git_dir = repo.repo.common_dir();
    let store = maw_lfs::Store::open(git_dir).map_err(|e| GitError::BackendError {
        message: format!("lfs store: {e}"),
    })?;

    for entry in index.entries() {
        // Only regular files; skip submodules / symlinks / trees.
        let is_file = matches!(
            entry.mode,
            gix::index::entry::Mode::FILE | gix::index::entry::Mode::FILE_EXECUTABLE
        );
        if !is_file {
            continue;
        }
        let Ok(path_str) = entry.path(index).to_str() else {
            continue;
        };
        if !attrs.is_lfs(path_str) {
            continue;
        }

        let full_path = workdir.join(path_str);

        // A kept file/symlink can obstruct a target directory. The post-pass
        // sees the full index, including these deliberately unmaterialized
        // entries, and must not restore or smudge through that obstacle.
        if has_symlinked_parent(workdir, Path::new(path_str)) {
            continue;
        }

        // If the file doesn't exist on disk (e.g. git-lfs smudge failed
        // during `git checkout` because the object was missing), read the
        // blob from the ODB and write the pointer text to disk. This
        // ensures LFS-tracked files always have SOMETHING on disk.
        let meta = std::fs::symlink_metadata(&full_path);
        if meta.as_ref().is_ok_and(|m| !m.is_file()) {
            continue;
        }
        if meta.is_err() {
            // File missing — read the committed blob (should be pointer text).
            let blob_oid = entry.id;
            if let Ok(obj) = repo.repo.find_object(blob_oid) {
                let data = obj.data.clone();
                if maw_lfs::git_lfs_decode(&data).is_some() {
                    // Ensure parent directory exists.
                    if let Some(parent) = full_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if std::fs::write(&full_path, &data).is_ok() {
                        smudged.push(path_str.to_owned());
                        tracing::warn!(
                            path = path_str,
                            "lfs: restored missing file as pointer stub"
                        );
                    }
                }
            }
            continue;
        }

        // git-lfs decodes only blobs under 1024 bytes as pointers (bn-hcbc8:
        // maw never smudges a longer blob, see `maw_lfs::git_lfs_decode`).
        let Ok(meta) = meta else {
            continue;
        };
        if meta.len() >= maw_lfs::pointer::MAX_POINTER_BYTES as u64 {
            continue;
        }

        let Ok(bytes) = std::fs::read(&full_path) else {
            continue;
        };
        // bn-hcbc8: decode exactly what `git lfs smudge` decodes (lenient
        // for non-canonical pointers; size 0 → empty; extensions and size
        // mismatches leave the pointer, as git-lfs does).
        let mut reader = match store.open_for_smudge(&bytes) {
            Ok(maw_lfs::SmudgeSource::Content { reader, .. }) => reader,
            Ok(maw_lfs::SmudgeSource::NotAPointer) => continue,
            Ok(maw_lfs::SmudgeSource::Unavailable { reason, .. }) => {
                tracing::warn!(path = path_str, "{reason} — pointer left on disk");
                continue;
            }
            Err(e) => {
                tracing::warn!(path = path_str, "lfs store error: {e}");
                continue;
            }
        };

        // Atomic replace: write to sibling tmp file, rename over.
        let tmp_path = full_path.with_extension("maw-lfs-tmp");
        let result = (|| -> std::io::Result<()> {
            let mut out = std::fs::File::create(&tmp_path)?;
            std::io::copy(&mut reader, &mut out)?;
            out.flush()?;
            out.sync_all()?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode_bits = if entry.mode == gix::index::entry::Mode::FILE_EXECUTABLE {
                    0o755
                } else {
                    0o644
                };
                std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode_bits))?;
            }

            std::fs::rename(&tmp_path, &full_path)?;
            Ok(())
        })();

        match result {
            Ok(()) => smudged.push(path_str.to_owned()),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                tracing::warn!(path = path_str, "lfs smudge write failed: {e}");
            }
        }
    }

    Ok(smudged)
}

/// Remove the files that were **tracked** (`tracked_paths`) but are absent
/// from the target tree (`tree_paths`), relative to `workdir`, then the
/// directories that held them once they are empty. This mirrors `git checkout
/// --force`: untracked and ignored files and directories are never touched.
/// (bn-29x0: an earlier version deleted every path not in the target tree.)
///
/// bn-38xw0: this used to walk the WHOLE worktree and `rmdir` every directory
/// it reached, so every empty untracked or ignored directory vanished — and
/// on the consolidated repo root (the default workspace) the walk descended
/// into `.maw/`, deleting maw's own empty metadata directories and the empty
/// `target/` scratch directories of every sibling workspace mid-build. Now
/// only stale tracked paths are visited; a directory is removed only if it
/// was the parent of a stale tracked path (so a tracked directory), only
/// with `remove_dir` (empty only), and never above `workdir`.
///
/// bn-1dlkd: nothing is removed through a symlinked parent, and a tracked
/// path the user replaced with a directory is left alone.
fn remove_stale_files(
    workdir: &Path,
    tree_paths: &HashSet<BString>,
    tracked_paths: &HashSet<BString>,
) -> Result<(), GitError> {
    let mut stale: Vec<&BString> = tracked_paths.difference(tree_paths).collect();
    stale.sort();
    for rel in stale {
        let Ok(rel_path) = gix::path::try_from_bstr(rel.as_bstr()) else {
            continue;
        };
        let rel_path: &Path = rel_path.as_ref();
        let plain = rel_path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(n) if n != ".git" && n != ".maw"));
        if !plain || rel_path.as_os_str().is_empty() || has_symlinked_parent(workdir, rel_path) {
            continue;
        }
        let full = workdir.join(rel_path);
        match std::fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(_) => std::fs::remove_file(&full).map_err(|e| GitError::BackendError {
                message: format!("failed to remove stale file '{}': {e}", rel.to_str_lossy()),
            })?,
            // Nothing was removed, so no parent was emptied by this sweep.
            // Preserve a directory that was already empty before checkout.
            Err(_) => continue,
        }
        // Prune now-empty parent directories, innermost first, stopping at
        // the first one that is not empty (or not a directory).
        let mut parent = rel_path.parent();
        while let Some(dir) = parent.filter(|d| !d.as_os_str().is_empty()) {
            if std::fs::remove_dir(workdir.join(dir)).is_err() {
                break;
            }
            parent = dir.parent();
        }
    }
    Ok(())
}

/// Update HEAD to point directly at `oid` (detached HEAD).
///
/// For a linked worktree, this updates the per-worktree HEAD file under
/// `.git/worktrees/<name>/HEAD` — the common-dir HEAD is untouched. For a
/// non-worktree repo, it updates `.git/HEAD`.
///
/// Writes the canonical detached-HEAD format: 40 hex bytes followed by a
/// single `\n`. Uses an atomic write (create temp file + rename) so a
/// concurrent reader never sees a partial HEAD.
///
/// Also appends a reflog entry (bn-20sa): the live incident (bn-1qtj) was
/// forensically blind because `set_head` left no trail. The reflog entry is
/// best-effort — failure to write it does NOT fail the operation.
pub fn set_head(repo: &GixRepo, oid: GitOid) -> Result<(), GitError> {
    use std::io::Write as _;

    let git_dir = repo.repo.git_dir();
    let head_path = git_dir.join("HEAD");
    let tmp_path = git_dir.join("HEAD.maw-tmp");

    // Read old HEAD *before* we overwrite it — used for the reflog entry.
    let old_oid_str = std::fs::read_to_string(&head_path)
        .ok()
        .map(|s| s.trim().to_owned());

    let contents = format!("{oid}\n");

    // Atomic write: write temp then rename.
    {
        let mut f = std::fs::File::create(&tmp_path).map_err(|e| GitError::BackendError {
            message: format!("failed to create temp HEAD at {}: {e}", tmp_path.display()),
        })?;
        f.write_all(contents.as_bytes())
            .map_err(|e| GitError::BackendError {
                message: format!("failed to write temp HEAD: {e}"),
            })?;
        f.sync_all().map_err(|e| GitError::BackendError {
            message: format!("failed to fsync temp HEAD: {e}"),
        })?;
    }
    std::fs::rename(&tmp_path, &head_path).map_err(|e| {
        // Best-effort cleanup; swallow the unlink error to surface the rename failure.
        let _ = std::fs::remove_file(&tmp_path);
        GitError::BackendError {
            message: format!(
                "failed to rename temp HEAD into place at {}: {e}",
                head_path.display()
            ),
        }
    })?;

    // bn-20sa: append a reflog entry so future incidents are forensically
    // traceable. Both the sigil bn-3d4a and maw bn-1qtj incidents were
    // unfindable because set_head left no reflog entry. Best-effort: a write
    // failure here must not fail the operation — the HEAD update already
    // succeeded at this point.
    append_head_reflog(git_dir, old_oid_str.as_deref(), &oid.to_string());

    Ok(())
}

/// Compare-and-swap detached HEAD move (bn-302v).
///
/// Moves HEAD to `new` only if it currently resolves to `expected`, using
/// git's own lock protocol: `HEAD.lock` is created exclusively, HEAD is
/// re-read while the lock is held, the new value is written into the lock
/// file and the lock is renamed over HEAD. A concurrent `git commit` in the
/// same worktree also takes `HEAD.lock` to move a detached HEAD, so it either
/// lands before this call (the re-read sees it and the CAS fails) or fails
/// itself with "Unable to create HEAD.lock" (the agent sees an error). It can
/// never be silently moved off.
///
/// A symbolic HEAD (`ref: refs/heads/x`) is compared by its resolved OID; the
/// branch ref keeps its commits reachable, so detaching it cannot orphan work.
///
/// # Errors
/// * [`GitError::RefConflict`] when `HEAD.lock` already exists (another git
///   operation is in progress; the lock is NOT removed) or HEAD does not
///   resolve to `expected`. HEAD is unchanged.
/// * I/O errors writing the lock or renaming it. HEAD is unchanged.
pub fn set_head_detached_cas(
    repo: &GixRepo,
    expected: GitOid,
    new: GitOid,
) -> Result<(), GitError> {
    use crate::repo::GitRepo as _;
    use std::io::Write as _;

    let git_dir = repo.repo.git_dir();
    let head_path = git_dir.join("HEAD");
    let lock_path = git_dir.join("HEAD.lock");

    let mut lock = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(GitError::RefConflict {
                ref_name: "HEAD".to_owned(),
                message: format!(
                    "{} exists: another git operation is in progress",
                    lock_path.display()
                ),
            });
        }
        Err(e) => return Err(GitError::IoError(e)),
    };
    // From here on the lock is ours: remove it on every non-success path.
    let release = |err: GitError| -> GitError {
        let _ = std::fs::remove_file(&lock_path);
        err
    };

    let raw = match std::fs::read_to_string(&head_path) {
        Ok(r) => r,
        Err(e) => return Err(release(GitError::IoError(e))),
    };
    let raw = raw.trim();
    let current: Option<GitOid> = if raw.starts_with("ref:") {
        repo.rev_parse_opt("HEAD").ok().flatten()
    } else {
        raw.parse().ok()
    };
    if current != Some(expected) {
        return Err(release(GitError::RefConflict {
            ref_name: "HEAD".to_owned(),
            message: format!(
                "expected {expected}, found {}",
                current.map_or_else(|| format!("unreadable ({raw})"), |c| c.to_string())
            ),
        }));
    }

    if let Err(e) = lock
        .write_all(format!("{new}\n").as_bytes())
        .and_then(|()| lock.sync_all())
    {
        return Err(release(GitError::IoError(e)));
    }
    drop(lock);
    if let Err(e) = std::fs::rename(&lock_path, &head_path) {
        return Err(release(GitError::BackendError {
            message: format!(
                "failed to rename {} into place at {}: {e}",
                lock_path.display(),
                head_path.display()
            ),
        }));
    }
    append_head_reflog(git_dir, Some(&expected.to_string()), &new.to_string());
    Ok(())
}

/// Append a reflog entry for the worktree HEAD file.
///
/// Format (git files-backend): `<old> <new> <ident> <ts> <tz>\t<message>\n`
///
/// Called best-effort from [`set_head`] — any I/O failure is silently swallowed
/// so the caller (which has already succeeded in updating HEAD) is not
/// interrupted.
fn append_head_reflog(git_dir: &std::path::Path, old_oid: Option<&str>, new_oid: &str) {
    use std::io::Write as _;

    let zero = "0".repeat(40);
    let old = old_oid.unwrap_or(&zero);

    // Use seconds since epoch for the timestamp; best-effort (fall back to 0).
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    // git reflog entry: "old new ident ts tz\tmessage\n"
    // Ident: "maw <maw@localhost>" — the identity that wrote the HEAD.
    let entry = format!("{old} {new_oid} maw <maw@localhost> {ts} +0000\tmaw: set_head (rebase)\n");

    let logs_dir = git_dir.join("logs");
    let log_path = logs_dir.join("HEAD");

    // Create the logs/ directory if it does not exist yet (fresh worktrees
    // may not have one until git itself writes the first reflog entry).
    if !logs_dir.exists() && std::fs::create_dir_all(&logs_dir).is_err() {
        return; // best-effort: give up silently
    }

    // Append mode: create or append.
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = f.write_all(entry.as_bytes());
        // flush but don't fsync — best-effort
    }
}

/// Detach HEAD at `oid` and update the worktree to match.
///
/// Equivalent to `git checkout --detach <oid>` but fully native:
/// - `checkout_tree` materialises the commit's tree into `workdir`.
/// - `set_head` writes the detached HEAD (and a reflog entry, bn-20sa).
///
/// Both steps must succeed; if `checkout_tree` fails, `set_head` is NOT
/// called — the working tree and HEAD are left in their pre-call state.
///
/// Used by `sync_worktree_to_epoch_inner` (the fast-forward sync path) and
/// `advance` (zero-ahead fast-forward). Callers MUST pre-verify that no
/// committed work would be orphaned (the ancestor-refusal guard sits in
/// `sync_worktree_to_epoch_inner`; advance uses `committed_ahead_of_epoch`).
pub fn checkout_detach(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
) -> Result<CheckoutReport, GitError> {
    let report = checkout_tree_report(repo, oid, workdir)?;
    set_head(repo, oid)?;
    Ok(report)
}

/// Point HEAD symbolically at `refs/heads/<branch>` and update the worktree.
///
/// Equivalent to `git checkout <branch>` (branch attachment) but fully native:
/// - `checkout_tree` materialises `oid`'s tree into `workdir`.
/// - `set_head_to_branch` writes `ref: refs/heads/<branch>` to HEAD atomically
///   (temp file + rename) and appends a reflog entry.
///
/// Both steps must succeed; if `checkout_tree` fails, HEAD is left unchanged.
///
/// Used by the default-workspace reattach step in `merge.rs`. The branch ref
/// protects commits from orphaning, so no ahead-check is required here.
pub fn checkout_to_branch(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
    branch: &str,
) -> Result<CheckoutReport, GitError> {
    checkout_to_branch_captured(repo, oid, workdir, branch, &[])
}

/// [`checkout_to_branch`] with [`checkout_tree_report_captured`]'s
/// `captured` untracked paths. (bn-13aze)
pub fn checkout_to_branch_captured(
    repo: &GixRepo,
    oid: GitOid,
    workdir: &Path,
    branch: &str,
    captured: &[std::path::PathBuf],
) -> Result<CheckoutReport, GitError> {
    let report = checkout_tree_report_captured(repo, oid, workdir, captured)?;
    set_head_to_branch(repo, branch)?;
    Ok(report)
}

/// Point HEAD symbolically at `refs/heads/<branch>` (no worktree update).
///
/// Writes `ref: refs/heads/<branch>\n` to the worktree's HEAD file atomically
/// (temp file + rename). Appends a reflog entry so HEAD moves are traceable
/// (matches the bn-20sa convention used by [`set_head`]).
///
/// For a linked worktree, writes to `.git/worktrees/<name>/HEAD`; for a
/// non-worktree repo writes to `.git/HEAD`.
///
/// # Errors
/// Returns a `GitError` if the HEAD file cannot be written.
pub fn set_head_to_branch(repo: &GixRepo, branch: &str) -> Result<(), GitError> {
    use std::io::Write as _;

    let git_dir = repo.repo.git_dir();
    let head_path = git_dir.join("HEAD");
    let tmp_path = git_dir.join("HEAD.maw-tmp");

    // Read old HEAD *before* overwriting — used for the reflog entry.
    let old_oid_str = std::fs::read_to_string(&head_path)
        .ok()
        .map(|s| s.trim().to_owned());

    let full_ref = if branch.starts_with("refs/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    };

    let contents = format!("ref: {full_ref}\n");

    {
        let mut f = std::fs::File::create(&tmp_path).map_err(|e| GitError::BackendError {
            message: format!("failed to create temp HEAD at {}: {e}", tmp_path.display()),
        })?;
        f.write_all(contents.as_bytes())
            .map_err(|e| GitError::BackendError {
                message: format!("failed to write temp HEAD: {e}"),
            })?;
        f.sync_all().map_err(|e| GitError::BackendError {
            message: format!("failed to fsync temp HEAD: {e}"),
        })?;
    }
    std::fs::rename(&tmp_path, &head_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        GitError::BackendError {
            message: format!(
                "failed to rename temp HEAD into place at {}: {e}",
                head_path.display()
            ),
        }
    })?;

    // Best-effort reflog entry — same convention as set_head (bn-20sa).
    // For a symbolic-ref HEAD the "old OID" is whatever string was previously
    // in HEAD (may be a symbolic ref line itself if transitioning from another
    // branch, or a raw OID if transitioning from detached HEAD).
    append_head_reflog(git_dir, old_oid_str.as_deref(), &format!("ref: {full_ref}"));

    Ok(())
}

pub fn read_index(repo: &GixRepo) -> Result<Vec<IndexEntry>, GitError> {
    let index = repo.repo.open_index().map_err(|e| GitError::BackendError {
        message: format!("failed to open index: {e}"),
    })?;

    let entries = index
        .entries()
        .iter()
        .filter_map(|entry| {
            let path = entry.path(&index).to_str().ok()?.to_owned();
            let mode = gix_mode_to_entry_mode(entry.mode)?;
            let oid = GitOid::from_bytes(entry.id.as_bytes().try_into().ok()?);
            Some(IndexEntry { path, mode, oid })
        })
        .collect();

    Ok(entries)
}

pub fn write_index(repo: &GixRepo, entries: &[IndexEntry]) -> Result<(), GitError> {
    let mut state = gix::index::State::new(repo.repo.object_hash());

    for ie in entries {
        let mode = entry_mode_to_gix_mode(ie.mode);
        let id = gix::ObjectId::from_bytes_or_panic(ie.oid.as_bytes());
        let stat = gix::index::entry::Stat::default();
        let flags = gix::index::entry::Flags::empty();

        state.dangerously_push_entry(stat, id, flags, mode, ie.path.as_str().into());
    }

    state.sort_entries();

    let index_path = repo.repo.index_path();
    let mut index_file = gix::index::File::from_state(state, index_path);
    index_file
        .write(gix::index::write::Options::default())
        .map_err(|e| GitError::BackendError {
            message: format!("failed to write index: {e}"),
        })?;

    Ok(())
}

const fn gix_mode_to_entry_mode(mode: gix::index::entry::Mode) -> Option<EntryMode> {
    Some(match mode {
        gix::index::entry::Mode::FILE => EntryMode::Blob,
        gix::index::entry::Mode::FILE_EXECUTABLE => EntryMode::BlobExecutable,
        gix::index::entry::Mode::SYMLINK => EntryMode::Link,
        gix::index::entry::Mode::DIR => EntryMode::Tree,
        gix::index::entry::Mode::COMMIT => EntryMode::Commit,
        _ => return None,
    })
}

const fn entry_mode_to_gix_mode(mode: EntryMode) -> gix::index::entry::Mode {
    match mode {
        EntryMode::Blob => gix::index::entry::Mode::FILE,
        EntryMode::BlobExecutable => gix::index::entry::Mode::FILE_EXECUTABLE,
        EntryMode::Link => gix::index::entry::Mode::SYMLINK,
        EntryMode::Tree => gix::index::entry::Mode::DIR,
        EntryMode::Commit => gix::index::entry::Mode::COMMIT,
    }
}

// ---------------------------------------------------------------------------
// Tests for checkout_detach, checkout_to_branch, set_head_to_branch
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use crate::GixRepo;
    use crate::repo::GitRepo as _;
    use crate::types::{EntryMode, GitOid};

    /// Run a git command in `dir`, panic on failure, return stdout trimmed.
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap_or_else(|e| panic!("git {}: {e}", args.join(" ")));
        assert!(
            out.status.success(),
            "git {} failed:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Initialise a bare-style repo + a linked worktree for tests.
    ///
    /// Returns `(TempDir, root, worktree_path, commit1_oid, commit2_oid)`.
    ///
    /// Layout:
    ///   root/              ← main repo (non-bare, main branch)
    ///   root/wt/           ← linked worktree detached at commit1
    ///
    /// Both commits have one file each so `checkout_tree` has something to
    /// materialise / remove (exercises stale-file cleanup).
    fn setup_repo_with_linked_worktree() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
        String,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        git(&root, &["init", "-q", "--initial-branch=main"]);
        git(&root, &["config", "user.email", "t@t.com"]);
        git(&root, &["config", "user.name", "T"]);
        git(&root, &["config", "commit.gpgsign", "false"]);

        // Commit 1: file1.txt
        fs::write(root.join("file1.txt"), "content1\n").unwrap();
        git(&root, &["add", "file1.txt"]);
        git(&root, &["commit", "-qm", "commit1"]);
        let c1 = git(&root, &["rev-parse", "HEAD"]);

        // Commit 2: add file2.txt (file1.txt still present)
        fs::write(root.join("file2.txt"), "content2\n").unwrap();
        git(&root, &["add", "file2.txt"]);
        git(&root, &["commit", "-qm", "commit2"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);

        // Create a linked worktree detached at c1.
        let wt = root.join("wt");
        git(
            &root,
            &["worktree", "add", "--detach", wt.to_str().unwrap(), &c1],
        );

        (dir, root, wt, c1, c2)
    }

    /// Read the raw HEAD file content from a worktree.
    fn read_head(wt: &Path) -> String {
        // The worktree's HEAD lives at <wt>/.git (which is a gitfile pointing
        // to the per-worktree admin dir). Parse it to find the actual HEAD.
        let gitfile = wt.join(".git");
        let gitfile_content = fs::read_to_string(&gitfile).unwrap();
        // Content: "gitdir: /repo/.git/worktrees/wt\n"
        let admin_dir = gitfile_content
            .strip_prefix("gitdir: ")
            .unwrap()
            .trim()
            .to_owned();
        let head_path = std::path::PathBuf::from(admin_dir).join("HEAD");
        fs::read_to_string(head_path).unwrap().trim().to_owned()
    }

    /// Assert that a reflog entry was written for the worktree HEAD.
    fn reflog_has_entry(wt: &Path) -> bool {
        let gitfile = wt.join(".git");
        let gitfile_content = fs::read_to_string(&gitfile).unwrap();
        let admin_dir = gitfile_content
            .strip_prefix("gitdir: ")
            .unwrap()
            .trim()
            .to_owned();
        let log_path = std::path::PathBuf::from(admin_dir)
            .join("logs")
            .join("HEAD");
        if !log_path.exists() {
            return false;
        }
        let content = fs::read_to_string(log_path).unwrap();
        !content.trim().is_empty()
    }

    // -----------------------------------------------------------------------
    // set_head_detached_cas tests (bn-302v)
    // -----------------------------------------------------------------------

    fn admin_dir(wt: &Path) -> std::path::PathBuf {
        let content = fs::read_to_string(wt.join(".git")).unwrap();
        std::path::PathBuf::from(content.strip_prefix("gitdir: ").unwrap().trim())
    }

    #[test]
    fn set_head_detached_cas_moves_head_when_expected_matches() {
        let (_dir, _root, wt, c1, c2) = setup_repo_with_linked_worktree();
        let repo = GixRepo::open(&wt).unwrap();
        let (o1, o2): (GitOid, GitOid) = (c1.parse().unwrap(), c2.parse().unwrap());
        repo.set_head_detached_cas(o1, o2).unwrap();
        assert_eq!(read_head(&wt), c2);
        assert!(
            !admin_dir(&wt).join("HEAD.lock").exists(),
            "lock must be released"
        );
        assert!(reflog_has_entry(&wt));
    }

    #[test]
    fn set_head_detached_cas_refuses_when_head_moved() {
        let (_dir, _root, wt, c1, c2) = setup_repo_with_linked_worktree();
        let repo = GixRepo::open(&wt).unwrap();
        let (o1, o2): (GitOid, GitOid) = (c1.parse().unwrap(), c2.parse().unwrap());
        // HEAD is at c1; claim we expected c2.
        let err = repo.set_head_detached_cas(o2, o1).unwrap_err();
        assert!(
            matches!(err, crate::error::GitError::RefConflict { .. }),
            "{err}"
        );
        assert_eq!(read_head(&wt), c1, "HEAD must be unchanged");
        assert!(
            !admin_dir(&wt).join("HEAD.lock").exists(),
            "lock must be released"
        );
    }

    #[test]
    fn set_head_detached_cas_refuses_and_keeps_foreign_head_lock() {
        let (_dir, _root, wt, c1, c2) = setup_repo_with_linked_worktree();
        let repo = GixRepo::open(&wt).unwrap();
        let (o1, o2): (GitOid, GitOid) = (c1.parse().unwrap(), c2.parse().unwrap());
        let lock = admin_dir(&wt).join("HEAD.lock");
        fs::write(&lock, "held by a concurrent git process\n").unwrap();
        let err = repo.set_head_detached_cas(o1, o2).unwrap_err();
        assert!(
            matches!(err, crate::error::GitError::RefConflict { .. }),
            "{err}"
        );
        assert_eq!(read_head(&wt), c1, "HEAD must be unchanged");
        assert!(
            lock.exists(),
            "a lock we did not create must never be removed"
        );
    }

    /// While the CAS holds HEAD.lock, a real `git commit` in the worktree
    /// cannot move HEAD: git refuses on the same lock file.
    #[test]
    fn git_commit_refuses_while_head_lock_is_held() {
        let (_dir, _root, wt, c1, _c2) = setup_repo_with_linked_worktree();
        let lock = admin_dir(&wt).join("HEAD.lock");
        fs::write(&lock, "").unwrap();
        fs::write(wt.join("new.txt"), "x\n").unwrap();
        let add = Command::new("git")
            .args(["add", "new.txt"])
            .current_dir(&wt)
            .status()
            .unwrap();
        assert!(add.success());
        let out = Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=T",
                "commit",
                "-qm",
                "race",
            ])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "git commit must refuse while HEAD.lock is held"
        );
        assert_eq!(read_head(&wt), c1);
    }

    // -----------------------------------------------------------------------
    // checkout_detach tests
    // -----------------------------------------------------------------------

    /// `checkout_detach` moves HEAD to the target OID (detached) and materialises
    /// the commit's tree into the worktree. File from the old commit absent in
    /// the new one is removed (stale-file cleanup); untracked files are preserved.
    #[test]
    fn checkout_detach_moves_head_and_updates_worktree() {
        let (_dir, _root, wt, _c1, c2) = setup_repo_with_linked_worktree();
        // Worktree starts at c1 (file1.txt present, file2.txt absent).
        assert!(wt.join("file1.txt").exists());
        assert!(!wt.join("file2.txt").exists());

        // Place an untracked file — must survive checkout_detach (bn-29x0).
        fs::write(wt.join("untracked.txt"), "precious\n").unwrap();

        let repo = GixRepo::open(&wt).expect("open worktree repo");
        let oid: GitOid = c2.parse().expect("parse oid");
        super::checkout_detach(&repo, oid, &wt).expect("checkout_detach");

        // HEAD is now the raw OID (detached), not a symbolic ref.
        let head = read_head(&wt);
        assert_eq!(head, c2, "HEAD should be the raw OID after detach");

        // file2.txt from c2 is now present; file1.txt from c1 should still be
        // present (both commits have it, since we only added file2 in commit2).
        assert!(wt.join("file1.txt").exists(), "file1.txt should remain");
        assert!(wt.join("file2.txt").exists(), "file2.txt should appear");

        // Untracked file must survive.
        assert!(
            wt.join("untracked.txt").exists(),
            "untracked file must survive checkout"
        );
        let content = fs::read_to_string(wt.join("untracked.txt")).unwrap();
        assert_eq!(content, "precious\n");

        // Reflog entry must exist.
        assert!(reflog_has_entry(&wt), "reflog entry must be written");
    }

    /// bn-2nnuz: checking out a commit whose entry is `100644` over a worktree
    /// file that is executable (the previous commit had `100755`) clears the
    /// executable bit — both a mode-only change and a mode+content change —
    /// and leaves a clean status; the reverse direction still sets it; a
    /// symlink's target is never chmodded.
    #[cfg(unix)]
    #[test]
    fn checkout_tree_clears_exec_bit_when_target_mode_is_regular() {
        use std::os::unix::fs::PermissionsExt;
        let mode_of = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "--initial-branch=main"]);
        git(&root, &["config", "user.email", "t@t.com"]);
        git(&root, &["config", "user.name", "T"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        for f in ["mode_only.sh", "mode_content.sh"] {
            fs::write(root.join(f), "#!/bin/sh\n").unwrap();
            fs::set_permissions(root.join(f), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("plain.txt"), "p\n").unwrap();
        // An executable file OUTSIDE the tree, reached through a tracked symlink.
        let outside = tempfile::tempdir().expect("outside");
        let victim = outside.path().join("victim");
        fs::write(&victim, "x\n").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&victim, root.join("link")).unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "exec"]);
        let c1 = git(&root, &["rev-parse", "HEAD"]);

        git(&root, &["update-index", "--chmod=-x", "mode_only.sh"]);
        fs::write(root.join("mode_content.sh"), "#!/bin/sh\necho hi\n").unwrap();
        git(&root, &["add", "mode_content.sh"]);
        git(&root, &["update-index", "--chmod=-x", "mode_content.sh"]);
        git(&root, &["update-index", "--chmod=+x", "plain.txt"]);
        git(&root, &["commit", "-qm", "flip"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);

        let wt = root.join("wt");
        git(
            &root,
            &["worktree", "add", "--detach", wt.to_str().unwrap(), &c1],
        );
        assert_eq!(mode_of(&wt.join("mode_only.sh")) & 0o111, 0o111);

        let repo = GixRepo::open(&wt).expect("open worktree repo");
        super::checkout_detach(&repo, c2.parse().unwrap(), &wt).expect("checkout_detach");

        assert_eq!(
            mode_of(&wt.join("mode_only.sh")) & 0o111,
            0,
            "mode-only -x kept +x"
        );
        assert_eq!(
            mode_of(&wt.join("mode_content.sh")) & 0o111,
            0,
            "mode+content -x kept +x"
        );
        assert_ne!(mode_of(&wt.join("plain.txt")) & 0o111, 0, "+x not applied");
        assert_eq!(
            mode_of(&victim) & 0o111,
            0o111,
            "symlink target was chmodded"
        );
        let status = git(&wt, &["status", "--porcelain"]);
        assert!(
            status.is_empty(),
            "worktree must be clean after checkout: {status:?}"
        );
    }

    /// bn-1dlkd: a tracked symlink to a directory that the target tree
    /// deletes is removed, even when the target makes its link target a
    /// directory (the stale-file walk used to follow the link as a dir).
    #[cfg(unix)]
    #[test]
    fn checkout_removes_stale_symlink_to_directory() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::create_dir(root.join("shared")).unwrap();
        std::os::unix::fs::symlink("t", root.join("shared/s")).unwrap();
        let c1 = crate::test_support::commit_all(&root, "c1: s -> t");
        fs::remove_file(root.join("shared/s")).unwrap();
        fs::create_dir(root.join("shared/t")).unwrap();
        fs::write(root.join("shared/t/inner.txt"), "inner\n").unwrap();
        let c2 = crate::test_support::commit_all(&root, "c2: rm s, add t/");
        git(&root, &["checkout", "--quiet", "--force", "--detach", &c1]);
        let repo = GixRepo::open(&root).expect("open");
        super::checkout_detach(&repo, c2.parse().expect("oid"), &root).expect("checkout c2");
        assert!(
            root.join("shared/s").symlink_metadata().is_err(),
            "the stale symlink must be removed"
        );
        assert_eq!(
            fs::read_to_string(root.join("shared/t/inner.txt")).unwrap(),
            "inner\n"
        );
    }

    /// bn-1dlkd: the stale-file walk never descends through a symlink. A user
    /// replaced tracked dir `d` with a link to untracked `x`; a checkout to a
    /// tree without `d/inner.txt` must not delete `x/inner.txt` through it.
    #[cfg(unix)]
    #[test]
    fn checkout_never_deletes_through_a_symlinked_directory() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/inner.txt"), "inner\n").unwrap();
        let _c1 = crate::test_support::commit_all(&root, "c1: d/inner.txt");
        git(&root, &["rm", "-q", "-r", "d"]);
        git(&root, &["commit", "-q", "-m", "c2: rm d"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);
        git(
            &root,
            &["checkout", "--quiet", "--force", "--detach", "HEAD~1"],
        );
        fs::remove_file(root.join("d/inner.txt")).unwrap();
        fs::remove_dir(root.join("d")).unwrap();
        fs::create_dir(root.join("x")).unwrap();
        fs::write(root.join("x/inner.txt"), "user\n").unwrap();
        std::os::unix::fs::symlink("x", root.join("d")).unwrap();
        let repo = GixRepo::open(&root).expect("open");
        super::checkout_tree(&repo, c2.parse().expect("oid"), &root).expect("checkout c2");
        assert_eq!(
            fs::read_to_string(root.join("x/inner.txt")).unwrap(),
            "user\n",
            "a file behind the user's symlink must never be deleted"
        );
    }

    /// bn-38xw0: checkout removes stale tracked files and the tracked
    /// directories they leave empty — and NOTHING else. Untracked and ignored
    /// empty directories survive, including everything under `.maw/` (the
    /// sibling workspaces of a consolidated repo root).
    #[test]
    fn checkout_keeps_untracked_and_ignored_empty_dirs() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join(".gitignore"), "target/\n.maw/\n").unwrap();
        fs::create_dir_all(root.join("gone/deeper")).unwrap();
        fs::write(root.join("gone/deeper/f.txt"), "f\n").unwrap();
        fs::create_dir_all(root.join("kept")).unwrap();
        fs::write(root.join("kept/k.txt"), "k\n").unwrap();
        let _c1 = crate::test_support::commit_all(&root, "c1");
        git(&root, &["rm", "-q", "-r", "gone"]);
        git(&root, &["commit", "-q", "-m", "c2: rm gone"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);
        git(
            &root,
            &["checkout", "--quiet", "--force", "--detach", "HEAD~1"],
        );
        let survivors = [
            "empty_untracked",
            "kept/empty_untracked",
            "target/tmp/empty",
            ".maw/workspaces/sib/target/tmp/empty",
            ".maw/manifold/epochs",
        ];
        for d in survivors {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let repo = GixRepo::open(&root).expect("open");
        super::checkout_tree(&repo, c2.parse().expect("oid"), &root).expect("checkout c2");
        assert!(
            !root.join("gone").exists(),
            "emptied tracked dirs are pruned"
        );
        for d in survivors {
            assert!(root.join(d).is_dir(), "checkout deleted empty dir {d}");
        }
    }

    #[test]
    fn checkout_keeps_already_empty_parent_of_missing_stale_file() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/file"), "tracked\n").unwrap();
        let c1 = crate::test_support::commit_all(&root, "add file");
        git(&root, &["rm", "-q", "-r", "d"]);
        let c2 = crate::test_support::commit_all(&root, "remove file");
        git(&root, &["checkout", "-q", "--detach", &c1]);
        fs::remove_file(root.join("d/file")).unwrap();
        let repo = GixRepo::open(&root).unwrap();
        super::checkout_tree(&repo, c2.parse().unwrap(), &root).unwrap();
        assert!(
            root.join("d").is_dir(),
            "already-empty directory was deleted"
        );
    }

    #[cfg(all(unix, feature = "lfs"))]
    #[test]
    fn lfs_post_checkout_does_not_write_through_kept_symlink() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join(".gitignore"), "assets\n").unwrap();
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        // Keep the fixture independent of an installed git-lfs executable.
        git(&root, &["config", "filter.lfs.process", ""]);
        git(&root, &["config", "filter.lfs.required", "false"]);
        git(&root, &["config", "filter.lfs.clean", "cat"]);
        git(&root, &["config", "filter.lfs.smudge", "cat"]);
        let c1 = crate::test_support::commit_all(&root, "attributes");
        fs::create_dir(root.join("assets")).unwrap();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 0\n",
            "0".repeat(64)
        );
        for name in ["missing.bin", "existing.bin"] {
            fs::write(root.join("assets").join(name), &pointer).unwrap();
        }
        git(&root, &["add", "-f", "assets"]);
        let c2 = crate::test_support::commit_all(&root, "LFS assets");
        git(&root, &["checkout", "-q", "--detach", &c1]);
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("existing.bin"), &pointer).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("assets")).unwrap();
        let repo = GixRepo::open(&root).unwrap();
        let report = super::checkout_tree_report(&repo, c2.parse().unwrap(), &root).unwrap();
        assert_eq!(report.kept_files, vec![std::path::PathBuf::from("assets")]);
        super::lfs_smudge_worktree_at(&root, &c2).unwrap();
        assert_eq!(
            fs::read_to_string(outside.path().join("existing.bin")).unwrap(),
            pointer,
            "LFS pass overwrote content behind a kept symlink"
        );
        assert!(
            !outside.path().join("missing.bin").exists(),
            "LFS pass created a file behind a kept symlink"
        );
    }

    /// `checkout_detach` back from c2 to c1 removes the file added in c2.
    #[test]
    fn checkout_detach_removes_stale_tracked_files() {
        let (_dir, _root, wt, c1, c2) = setup_repo_with_linked_worktree();
        // Move worktree forward to c2 first (so file2.txt is tracked and present).
        //
        // NB: this must NOT be `git worktree add --force --detach wt c2` —
        // `wt` already exists (populated by `setup_repo_with_linked_worktree`
        // at c1), and `git worktree add`'s target-path check
        // (`check_candidate_path` in builtin/worktree.c: `if (file_exists(path)
        // && !is_empty_dir(path)) die(...)`) is unconditional on `--force` and
        // has been since `--force` was introduced (verified back to git
        // 2.17.0, still true in 2.55.0 per upstream source) — `--force` only
        // ever covered "branch already checked out elsewhere" /
        // "reuse a registered-but-missing worktree's admin dir", never "path
        // exists as a non-empty directory". So this always died with `fatal:
        // '<wt>' already exists`, on every git version. Advance the existing
        // linked worktree in place instead, which is the correct operation
        // for "move an already-checked-out worktree to another commit" and
        // has stable semantics across git versions.
        git(&wt, &["checkout", "--force", &c2]);
        let repo = GixRepo::open(&wt).expect("open");
        let oid_c1: GitOid = c1.parse().expect("parse");
        super::checkout_detach(&repo, oid_c1, &wt).expect("checkout_detach back to c1");
        // file2.txt was tracked in c2 but absent from c1 — must be removed.
        assert!(
            !wt.join("file2.txt").exists(),
            "stale tracked file must be removed"
        );
        assert!(
            wt.join("file1.txt").exists(),
            "file from c1 must be present"
        );
    }

    /// Git paths are byte strings on Unix. Stale-file cleanup must not retain
    /// a deleted tracked file merely because its name is not valid UTF-8.
    #[cfg(unix)]
    #[test]
    fn checkout_detach_removes_non_utf8_stale_tracked_file() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "--initial-branch=main"]);
        git(&root, &["config", "user.email", "t@t.com"]);
        git(&root, &["config", "user.name", "T"]);
        git(&root, &["config", "commit.gpgsign", "false"]);

        let invalid_name = OsStr::from_bytes(b"stale-\xff.txt");
        let invalid_path = root.join(invalid_name);
        fs::write(&invalid_path, "stale tracked bytes\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "commit with non-utf8 path"]);
        let with_path = git(&root, &["rev-parse", "HEAD"]);

        fs::remove_file(&invalid_path).unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "delete non-utf8 path"]);
        let without_path = git(&root, &["rev-parse", "HEAD"]);

        let wt = root.join("wt");
        git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                wt.to_str().unwrap(),
                &with_path,
            ],
        );
        assert!(wt.join(invalid_name).exists(), "fixture path must exist");

        let repo = GixRepo::open(&wt).expect("open");
        let target: GitOid = without_path.parse().expect("parse target");
        super::checkout_detach(&repo, target, &wt).expect("checkout_detach");

        assert!(
            !wt.join(invalid_name).exists(),
            "a tracked path deleted by the target commit must be removed"
        );
    }

    // -----------------------------------------------------------------------
    // checkout_to_branch tests
    // -----------------------------------------------------------------------

    /// `checkout_to_branch` sets HEAD to a symbolic ref and updates the worktree.
    #[test]
    fn checkout_to_branch_attaches_head_and_updates_worktree() {
        let (_dir, _root, wt, _c1, c2) = setup_repo_with_linked_worktree();
        // Worktree is at c1 detached.
        let repo = GixRepo::open(&wt).expect("open");
        let oid: GitOid = c2.parse().expect("parse");

        // Attach to the 'main' branch (which is at c2 in root).
        super::checkout_to_branch(&repo, oid, &wt, "main").expect("checkout_to_branch");

        // HEAD should be a symbolic ref, not a raw OID.
        let head = read_head(&wt);
        assert_eq!(
            head, "ref: refs/heads/main",
            "HEAD should be symbolic ref after checkout_to_branch"
        );

        // Worktree should be at c2's tree.
        assert!(
            wt.join("file2.txt").exists(),
            "file2.txt from c2 should be present"
        );

        // Reflog entry must exist.
        assert!(reflog_has_entry(&wt), "reflog entry must be written");
    }

    /// `checkout_to_branch` with a full ref path.
    #[test]
    fn checkout_to_branch_full_ref_path() {
        let (_dir, _root, wt, _c1, c2) = setup_repo_with_linked_worktree();
        let repo = GixRepo::open(&wt).expect("open");
        let oid: GitOid = c2.parse().expect("parse");

        super::checkout_to_branch(&repo, oid, &wt, "refs/heads/main")
            .expect("checkout_to_branch full ref");

        let head = read_head(&wt);
        assert_eq!(head, "ref: refs/heads/main");
    }

    // -----------------------------------------------------------------------
    // checkout_force tests (used by git_checkout_force replacement)
    // -----------------------------------------------------------------------

    /// `checkout_force` overwrites tracked modifications (clobbers) and leaves
    /// untracked files alone — equivalent to git checkout --force.
    #[test]
    fn checkout_force_clobbers_tracked_modifications() {
        let (_dir, _root, wt, c1, _c2) = setup_repo_with_linked_worktree();

        // Modify a tracked file.
        fs::write(wt.join("file1.txt"), "modified content\n").unwrap();
        assert_eq!(
            fs::read_to_string(wt.join("file1.txt")).unwrap(),
            "modified content\n"
        );

        // Place an untracked file.
        fs::write(wt.join("untracked2.txt"), "keep me\n").unwrap();

        let repo = GixRepo::open(&wt).expect("open");
        let oid: GitOid = c1.parse().expect("parse");

        // checkout_force should clobber file1.txt back to c1 content.
        super::checkout_tree(&repo, oid, &wt).expect("checkout_tree");
        super::set_head(&repo, oid).expect("set_head");

        let restored = fs::read_to_string(wt.join("file1.txt")).unwrap();
        assert_eq!(restored, "content1\n", "tracked file should be restored");

        // Untracked file preserved.
        assert!(
            wt.join("untracked2.txt").exists(),
            "untracked file must survive"
        );
    }

    // -----------------------------------------------------------------------
    // LFS smudge tests (bn-1ero)
    // -----------------------------------------------------------------------

    /// Build a root repo with `*.bin` tracked as LFS, commit a real-content
    /// blob through maw's own clean-filter writer (so the object lands in the
    /// COMMON `lfs/objects/` store exactly like a real commit/merge would),
    /// then create a linked worktree detached at that commit. Returns
    /// `(TempDir, commit_oid, worktree_path, real_content)`.
    #[cfg(feature = "lfs")]
    fn setup_repo_with_lfs_file_and_linked_worktree()
    -> (tempfile::TempDir, GitOid, std::path::PathBuf, Vec<u8>) {
        use crate::repo::GitRepo as _;
        use crate::types::TreeEdit;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        git(&root, &["init", "-q", "--initial-branch=main"]);
        git(&root, &["config", "user.email", "t@t.com"]);
        git(&root, &["config", "user.name", "T"]);
        git(&root, &["config", "commit.gpgsign", "false"]);

        fs::write(
            root.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        git(&root, &["add", ".gitattributes"]);
        git(&root, &["commit", "-qm", "attrs"]);
        let base_oid: GitOid = git(&root, &["rev-parse", "HEAD"])
            .parse()
            .expect("parse base oid");

        let repo = GixRepo::open(&root).expect("open root repo");
        let real_content =
            b"real content for the bn-1ero smudge-in-linked-worktree regression test\n".to_vec();
        let pointer_oid = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write_blob_with_path should store the LFS object + pointer blob");

        let base_commit = repo.read_commit(base_oid).expect("read base commit");
        let new_tree = repo
            .edit_tree(
                base_commit.tree_oid,
                &[TreeEdit::Upsert {
                    path: "data.bin".to_string(),
                    mode: EntryMode::Blob,
                    oid: pointer_oid,
                }],
            )
            .expect("edit_tree");
        let commit_oid = repo
            .create_commit(new_tree, &[base_oid], "add data.bin", None)
            .expect("create_commit");

        // Create the linked worktree with the real git-lfs smudge filter
        // disabled (`GIT_LFS_SKIP_SMUDGE=1` — a real, documented git-lfs
        // config knob), so `data.bin` lands on disk as the raw pointer text
        // regardless of whether the *test machine* happens to have git-lfs
        // installed. That decouples this test from the environment: without
        // this, a machine with git-lfs installed would have `git worktree
        // add` itself resolve the pointer (git-lfs and maw-lfs share the
        // exact same on-disk object layout under `<git-dir>/lfs/objects/`),
        // masking the very bug under test. This is the same starting state a
        // freshly-created maw workspace worktree is in before maw's own
        // native smudge pass (which never shells out to git-lfs) runs.
        let wt = root.join("wt");
        git_no_lfs_smudge(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                wt.to_str().expect("utf8 path"),
                &commit_oid.to_string(),
            ],
        );

        (dir, commit_oid, wt, real_content)
    }

    /// Like [`git`], but disables git-lfs's own smudge filter for the
    /// duration of the call (see [`setup_repo_with_lfs_file_and_linked_worktree`]).
    #[cfg(feature = "lfs")]
    fn git_no_lfs_smudge(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .output()
            .unwrap_or_else(|e| panic!("git {}: {e}", args.join(" ")));
        assert!(
            out.status.success(),
            "git {} failed:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Regression test (bn-1ero, symptom 1 / test a): `checkout_tree`'s LFS
    /// smudge post-pass must resolve pointer blobs to real content using the
    /// shared **common** git dir, not the per-worktree admin dir. Every maw
    /// workspace other than the default one is a linked worktree —
    /// `GixRepo::git_dir()` there returns `<common>/worktrees/<name>/`, which
    /// has no `lfs/objects/` of its own — so looking the object up there
    /// always missed, even though it was sitting right there in
    /// `<common>/lfs/objects/`. This is exactly the shape
    /// `populate_from_snapshot` (`maw ws recover --to`) uses.
    #[cfg(feature = "lfs")]
    #[test]
    fn checkout_tree_smudges_lfs_pointer_in_linked_worktree_via_common_store() {
        let (_dir, commit_oid, wt, real_content) = setup_repo_with_lfs_file_and_linked_worktree();

        // Confirm the starting state really is unsmudged pointer text (sanity
        // check that the test setup exercises the bug, not a no-op).
        let before = fs::read(wt.join("data.bin")).expect("read data.bin before checkout_tree");
        assert!(
            maw_lfs::looks_like_pointer(&before),
            "test setup sanity: worktree should start with pointer text"
        );

        let wt_repo = GixRepo::open(&wt).expect("open worktree repo");
        super::checkout_tree(&wt_repo, commit_oid, &wt).expect("checkout_tree");

        let on_disk = fs::read(wt.join("data.bin")).expect("read data.bin after checkout_tree");
        assert_eq!(
            on_disk, real_content,
            "checkout_tree must smudge the LFS pointer to real content by reading the \
             COMMON lfs store, not the per-worktree one"
        );
    }

    /// Regression test (bn-1ero, test b): when the LFS object is NOT present
    /// in the local store, `checkout_tree`'s smudge pass must leave the
    /// pointer text on disk untouched (never fabricate content, never crash)
    /// — the fallback behavior this bone explicitly must not weaken.
    #[cfg(feature = "lfs")]
    #[test]
    fn checkout_tree_leaves_pointer_when_lfs_object_missing_from_store() {
        let (dir, commit_oid, wt, _real_content) = setup_repo_with_lfs_file_and_linked_worktree();

        // Delete the object from the COMMON store to simulate "never
        // fetched" / "gc'd locally".
        let root = dir.path();
        let objects_dir = root.join(".git").join("lfs").join("objects");
        std::fs::remove_dir_all(&objects_dir).expect("remove lfs objects dir");

        let before = fs::read(wt.join("data.bin")).expect("read data.bin before checkout_tree");
        assert!(maw_lfs::looks_like_pointer(&before));

        let wt_repo = GixRepo::open(&wt).expect("open worktree repo");
        super::checkout_tree(&wt_repo, commit_oid, &wt).expect("checkout_tree");

        let after = fs::read(wt.join("data.bin")).expect("read data.bin after checkout_tree");
        assert_eq!(
            after, before,
            "with the object missing from the local store, checkout_tree must leave the \
             pointer text exactly as checked out — no fabricated content, no crash"
        );
        assert!(maw_lfs::looks_like_pointer(&after));
    }

    /// Two commits: c1 has tracked dir `d/` (`d/a.txt`), c2 turns `d` into a
    /// file. The worktree is left at c1. `.gitignore` ignores `.env` and
    /// `target/`. (bn-13aze)
    fn setup_dir_to_file() -> (tempfile::TempDir, std::path::PathBuf, String, String) {
        let (dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join(".gitignore"), ".env\ntarget/\n").unwrap();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/a.txt"), "a\n").unwrap();
        let c1 = crate::test_support::commit_all(&root, "c1: d/a.txt");
        git(&root, &["rm", "-q", "-r", "d"]);
        fs::write(root.join("d"), "merged file\n").unwrap();
        let c2 = crate::test_support::commit_all(&root, "c2: d is a file");
        git(&root, &["checkout", "--quiet", "--force", "--detach", &c1]);
        (dir, root, c1, c2)
    }

    /// bn-13aze: a target tree that puts a FILE where the worktree has a
    /// directory holding ignored content keeps that directory (gix used to
    /// `remove_dir_all` it, ignored files and all). The merged file is not
    /// written; the stale tracked file under it is still removed, and the
    /// index holds the target's entry.
    #[test]
    fn checkout_keeps_directory_with_ignored_content_where_target_has_file() {
        let (_dir, root, _c1, c2) = setup_dir_to_file();
        fs::write(root.join("d/.env"), "SECRET=1\n").unwrap();
        fs::create_dir_all(root.join("d/target/debug")).unwrap();
        fs::write(root.join("d/target/debug/x"), "build\n").unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert_eq!(
            fs::read_to_string(root.join("d/.env")).unwrap(),
            "SECRET=1\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("d/target/debug/x")).unwrap(),
            "build\n"
        );
        assert!(!root.join("d/a.txt").exists(), "stale tracked file removed");
        assert_eq!(report.kept_directories, vec![std::path::PathBuf::from("d")]);
        let ls = git(&root, &["ls-files", "--stage", "d"]);
        assert!(
            ls.starts_with("100644 "),
            "index holds the target's file: {ls}"
        );
        super::set_head(&repo, c2.parse().expect("oid")).expect("set head");
        // bn-k8848: the index's merged entry is skip-worktree, so the
        // user's directory is not an unstaged deletion of it.
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "S d");
    }

    // -----------------------------------------------------------------------
    // bn-k8848: a kept path's merged entry is never captured as a change
    // -----------------------------------------------------------------------

    /// Check `setup_dir_to_file`'s c2 out over a directory `d/` holding an
    /// ignored file, and move HEAD there: the state a sibling is left in by
    /// `maw ws sync` after a merge turned `d/` into a file.
    fn kept_dir_state() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let (dir, root, _c1, c2) = setup_dir_to_file();
        fs::write(root.join("d/.env"), "SECRET=1\n").unwrap();
        let repo = GixRepo::open(&root).expect("open");
        super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root).expect("checkout");
        super::set_head(&repo, c2.parse().expect("oid")).expect("set head");
        (dir, root, c2)
    }

    #[test]
    fn kept_directory_is_not_captured_as_a_deletion() {
        let (_dir, root, c2) = kept_dir_state();
        let repo = GixRepo::open(&root).expect("open");
        assert!(
            repo.status_head_to_worktree().expect("status").is_empty(),
            "the kept directory reads as a change"
        );
        assert!(!repo.is_dirty().expect("dirty"));
        assert_eq!(repo.count_dirty_tracked().expect("count"), 0);
        assert!(
            crate::stash_impl::worktree_state_commit(&repo, "snap")
                .expect("snapshot")
                .is_none(),
            "a snapshot captured the kept directory"
        );
        // `git add -A` + `git commit -a` (the agent workflow) carry nothing.
        fs::write(root.join("other"), "o\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-a", "-m", "agent commit"]);
        assert_eq!(git(&root, &["show", "HEAD:d"]), "merged file");
        let kept = repo.kept_conflicts().expect("kept");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, std::path::PathBuf::from("d"));
        assert_eq!(kept[0].kind, crate::types::KeptKind::Directory);
        assert_eq!(kept[0].merged_in.to_string(), c2);
    }

    #[test]
    fn removing_the_kept_directory_is_a_real_deletion() {
        let (_dir, root, _c2) = kept_dir_state();
        fs::remove_file(root.join("d/.env")).unwrap();
        fs::remove_dir(root.join("d")).unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let status = repo.status_head_to_worktree().expect("status");
        assert_eq!(status.len(), 1, "{status:?}");
        assert_eq!(status[0].path, "d");
        assert_eq!(status[0].status, crate::types::FileStatus::Deleted);
        assert!(repo.kept_conflicts().expect("kept").is_empty());
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "H d");
        assert_eq!(git(&root, &["status", "--porcelain"]), "D d");
    }

    #[test]
    fn putting_the_merged_file_back_resolves_the_kept_directory() {
        let (_dir, root, c2) = kept_dir_state();
        fs::rename(root.join("d"), root.join("d.mine")).unwrap();
        git(
            &root,
            &[
                "restore",
                "--ignore-skip-worktree-bits",
                &format!("--source={c2}"),
                "--worktree",
                "--",
                "d",
            ],
        );
        let repo = GixRepo::open(&root).expect("open");
        assert!(repo.status_head_to_worktree().expect("status").is_empty());
        assert!(repo.kept_conflicts().expect("kept").is_empty());
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "H d");
    }

    #[test]
    fn kept_bit_survives_an_index_reset_from_head() {
        let (_dir, root, _c2) = kept_dir_state();
        let repo = GixRepo::open(&root).expect("open");
        crate::index_impl::unstage_all(&repo).expect("unstage");
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "S d");
        // Even an index rewritten behind maw's back (`git reset`) gets the
        // bit back on the next status.
        git(&root, &["update-index", "--no-skip-worktree", "--", "d"]);
        assert!(repo.status_head_to_worktree().expect("status").is_empty());
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "S d");
    }

    /// The record outlives the skip-worktree bit: with the index locked, a
    /// removed directory (or an accepted one) stays recorded, and the next
    /// call finishes the job.
    #[test]
    fn a_locked_index_never_orphans_the_bit() {
        for accept in [false, true] {
            let (_dir, root, _c2) = kept_dir_state();
            let repo = GixRepo::open(&root).expect("open");
            let paths = [std::path::PathBuf::from("d")];
            if !accept {
                fs::remove_dir_all(root.join("d")).unwrap();
            }
            let lock = root.join(".git/index.lock");
            fs::write(&lock, "").unwrap();
            if accept {
                assert!(repo.forget_kept_paths(&paths).is_err());
            } else {
                assert!(repo.kept_conflicts().is_err());
            }
            assert!(
                root.join(".git")
                    .join(crate::kept_impl::RECORD_FILE)
                    .exists()
            );
            fs::remove_file(&lock).unwrap();
            if accept {
                assert_eq!(repo.forget_kept_paths(&paths).expect("forget"), paths);
            }
            assert!(repo.kept_conflicts().expect("kept").is_empty());
            assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "H d");
            assert_eq!(git(&root, &["status", "--porcelain"]), "D d");
        }
    }

    /// An in-place update writes only the difference between the commits
    /// (bn-1v7b5): edits, untracked files, deletions and staged files
    /// elsewhere stay, and so does a held path.
    #[test]
    fn update_worktree_touches_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "t@t"]);
        git(&root, &["config", "user.name", "t"]);
        for f in ["same", "edited", "deleted", "changed", "held", "gone"] {
            fs::write(root.join(f), "1\n").unwrap();
        }
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "1"]);
        let base = git(&root, &["rev-parse", "HEAD"]);
        fs::write(root.join("changed"), "2\n").unwrap();
        fs::write(root.join("held"), "2\n").unwrap();
        fs::write(root.join("added"), "2\n").unwrap();
        fs::remove_file(root.join("gone")).unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "2"]);
        let target = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["checkout", "-q", "--detach", &base]);

        fs::write(root.join("edited"), "mine\n").unwrap();
        fs::write(root.join("held"), "mine\n").unwrap();
        fs::write(root.join("untracked"), "mine\n").unwrap();
        fs::remove_file(root.join("deleted")).unwrap();
        git(&root, &["add", "-A"]);
        let before = fs::metadata(root.join("same")).unwrap().modified().unwrap();

        let repo = GixRepo::open(&root).expect("open");
        repo.update_worktree(
            base.parse().unwrap(),
            target.parse().unwrap(),
            &root,
            &["held".into()],
            Some("main"),
        )
        .expect("update");
        let read = |f: &str| fs::read_to_string(root.join(f)).ok();
        assert_eq!(read("changed").as_deref(), Some("2\n"));
        assert_eq!(read("added").as_deref(), Some("2\n"));
        assert_eq!(read("gone"), None);
        assert_eq!(read("edited").as_deref(), Some("mine\n"));
        assert_eq!(read("held").as_deref(), Some("mine\n"));
        assert_eq!(read("untracked").as_deref(), Some("mine\n"));
        assert_eq!(read("deleted"), None);
        let after = fs::metadata(root.join("same")).unwrap().modified().unwrap();
        assert_eq!(before, after, "an unchanged file was rewritten");
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), target);
        assert_eq!(
            git(&root, &["status", "--porcelain"]),
            "D deleted\n M edited\n M held\n?? untracked"
        );
    }

    /// Nothing to write: the target only deletes a file.
    #[test]
    fn update_worktree_with_nothing_to_write() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "t@t"]);
        git(&root, &["config", "user.name", "t"]);
        fs::write(root.join("same"), "1\n").unwrap();
        fs::write(root.join("gone"), "1\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "1"]);
        let base = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["rm", "-q", "gone"]);
        git(&root, &["commit", "-qm", "2"]);
        let target = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["checkout", "-q", "--detach", &base]);

        let repo = GixRepo::open(&root).expect("open");
        let (base, oid) = (base.parse().unwrap(), target.parse().unwrap());
        repo.update_worktree(base, oid, &root, &[], None)
            .expect("update");
        assert!(root.join("same").exists() && !root.join("gone").exists());
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), target);
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
    }

    /// An LFS file the update does not touch must not show as modified to a
    /// git without git-lfs.
    #[cfg(feature = "lfs")]
    #[test]
    fn update_worktree_keeps_untouched_lfs_files_clean() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "t@t"]);
        git(&root, &["config", "user.name", "t"]);
        // No LFS driver, whatever the global configuration says.
        for key in ["clean", "smudge", "process"] {
            git(&root, &["config", &format!("filter.lfs.{key}"), ""]);
        }
        git(&root, &["config", "filter.lfs.required", "false"]);
        let store = maw_lfs::Store::open(&root.join(".git")).unwrap();
        let (pointer, _) = store.insert_from_reader(&b"real content\n"[..]).unwrap();
        for f in ["same.bin", "edited.bin", "huge.bin"] {
            fs::write(root.join(f), pointer.write().unwrap()).unwrap();
        }
        fs::write(root.join("other"), "1\n").unwrap();
        git(&root, &["add", "-A"]);
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        git(&root, &["add", ".gitattributes"]);
        git(&root, &["commit", "-qm", "1"]);
        let base = git(&root, &["rev-parse", "HEAD"]);
        fs::write(root.join("other"), "2\n").unwrap();
        git(&root, &["commit", "-qam", "2"]);
        let target = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["checkout", "-q", "--detach", &base]);

        fs::write(root.join("same.bin"), "real content\n").unwrap();
        fs::write(root.join("edited.bin"), "my content!!\n").unwrap();
        // Well before the index is written, or git reads the file anyway.
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let set_time = |f: &str, time| {
            fs::File::options()
                .write(true)
                .open(root.join(f))
                .and_then(|f| f.set_modified(time))
                .unwrap();
        };
        set_time("same.bin", past);
        set_time("edited.bin", past);
        // Sparse, and larger than any memory: it must not be loaded.
        fs::File::create(root.join("huge.bin"))
            .and_then(|f| f.set_len(1 << 42))
            .unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let (base, oid) = (base.parse().unwrap(), target.parse().unwrap());
        // As the callers do. A git without git-lfs sees the clean file as
        // clean right after it, too.
        repo.unstage_all().expect("unstage");
        let is_modified = |f: &str| !git(&root, &["status", "--porcelain", "--", f]).is_empty();
        assert!(!is_modified("same.bin") && is_modified("edited.bin"));
        // The same size and time as recorded: only the content differs.
        fs::write(root.join("same.bin"), "REAL content\n").unwrap();
        set_time("same.bin", past);
        repo.unstage_all().expect("unstage");
        assert!(is_modified("same.bin"));
        // Just written: no stat that a later edit could share.
        fs::write(root.join("same.bin"), "real content\n").unwrap();
        repo.unstage_all().expect("unstage");
        assert_eq!(
            repo.repo
                .open_index()
                .unwrap()
                .entry_by_path("same.bin".into())
                .unwrap()
                .stat,
            gix::index::entry::Stat::default()
        );
        set_time("same.bin", past);
        repo.update_worktree(base, oid, &root, &[], None)
            .expect("update");
        let index = repo.repo.open_index().unwrap();
        let has_stat = |f: &str| {
            let e = index.entry_by_path(f.into()).unwrap();
            e.stat != gix::index::entry::Stat::default()
        };
        assert!(has_stat("same.bin") && !has_stat("edited.bin") && !has_stat("huge.bin"));
        // git itself would read all of it.
        fs::remove_file(root.join("huge.bin")).unwrap();
        assert_eq!(fs::read(root.join("same.bin")).unwrap(), b"real content\n");
        assert_eq!(
            git(&root, &["status", "--porcelain"]),
            "M edited.bin\n D huge.bin"
        );
    }

    /// A damaged record is never read as "no conflicts" or overwritten.
    #[test]
    fn a_malformed_record_stops_the_checkout_and_is_left_alone() {
        let (_dir, root, c2) = kept_dir_state();
        let record = root.join(".git").join(crate::kept_impl::RECORD_FILE);
        fs::write(&record, "garbage").unwrap();
        let repo = GixRepo::open(&root).expect("open");
        assert!(repo.kept_conflicts().is_err());
        let c2 = c2.parse().expect("oid");
        assert!(super::checkout_tree_report(&repo, c2, &root).is_err());
        assert!(
            repo.note_kept_paths(&[std::path::PathBuf::from("d")], c2)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&record).unwrap(), "garbage");
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "S d");
    }

    #[test]
    fn a_later_checkout_keeps_the_record_and_the_bit() {
        let (_dir, root, c2) = kept_dir_state();
        fs::write(root.join("other"), "o\n").unwrap();
        let c3 = crate::test_support::commit_all(&root, "c3: other");
        let repo = GixRepo::open(&root).expect("open");
        super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root).expect("back");
        super::checkout_tree_report(&repo, c3.parse().expect("oid"), &root).expect("fwd");
        super::set_head(&repo, c3.parse().expect("oid")).expect("set head");
        assert_eq!(git(&root, &["ls-files", "-v", "--", "d"]), "S d");
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        assert_eq!(repo.kept_conflicts().expect("kept").len(), 1);
    }

    /// The user's own change stays visible: a tracked file the target did
    /// NOT change, replaced by the user with a directory, is the user's
    /// deletion of it (bn-13aze keeps the directory; the entry is not
    /// hidden).
    #[test]
    fn users_own_directory_over_an_unchanged_file_stays_a_visible_change() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join("f"), "v1\n").unwrap();
        let c1 = crate::test_support::commit_all(&root, "c1: f");
        fs::remove_file(root.join("f")).unwrap();
        fs::create_dir(root.join("f")).unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let report =
            super::checkout_tree_report(&repo, c1.parse().expect("oid"), &root).expect("checkout");
        assert_eq!(report.kept_directories, vec![std::path::PathBuf::from("f")]);
        assert_eq!(git(&root, &["ls-files", "-v", "--", "f"]), "H f");
        assert_eq!(git(&root, &["status", "--porcelain"]), "D f");
        assert!(repo.kept_conflicts().expect("kept").is_empty());
    }

    /// The symmetric case: the merged entries under a kept FILE are hidden.
    #[test]
    fn kept_file_hides_the_merged_entries_under_it() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join(".gitignore"), "log\n").unwrap();
        let c1 = crate::test_support::commit_all(&root, "c1");
        fs::create_dir(root.join("log")).unwrap();
        fs::write(root.join("log/x"), "merged x\n").unwrap();
        git(&root, &["add", "-f", "log/x"]);
        git(&root, &["commit", "-q", "-m", "c2: log/x"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["checkout", "--quiet", "--force", "--detach", &c1]);
        fs::write(root.join("log"), "user log\n").unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert_eq!(report.kept_files, vec![std::path::PathBuf::from("log")]);
        super::set_head(&repo, c2.parse().expect("oid")).expect("set head");
        assert_eq!(git(&root, &["ls-files", "-v", "--", "log"]), "S log/x");
        assert!(repo.status_head_to_worktree().expect("status").is_empty());
        let kept = repo.kept_conflicts().expect("kept");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kind, crate::types::KeptKind::File);
        // The user removes their file: the merged entries read as deleted.
        fs::remove_file(root.join("log")).unwrap();
        let status = repo.status_head_to_worktree().expect("status");
        assert_eq!(status.len(), 1, "{status:?}");
        assert_eq!(status[0].path, "log/x");
        assert!(repo.kept_conflicts().expect("kept").is_empty());
    }

    /// bn-13aze item 2: a tracked file the user replaced with an EMPTY
    /// directory keeps the directory.
    #[test]
    fn checkout_keeps_empty_directory_where_target_has_file() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join("f"), "v1\n").unwrap();
        let _c1 = crate::test_support::commit_all(&root, "c1: f");
        fs::write(root.join("f"), "v2\n").unwrap();
        let c2 = crate::test_support::commit_all(&root, "c2: f v2");
        git(
            &root,
            &["checkout", "--quiet", "--force", "--detach", "HEAD~1"],
        );
        fs::remove_file(root.join("f")).unwrap();
        fs::create_dir(root.join("f")).unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert!(
            root.join("f").is_dir(),
            "the user's empty directory survives"
        );
        assert_eq!(report.kept_directories, vec![std::path::PathBuf::from("f")]);
    }

    /// bn-13aze: a directory holding only committed (tracked) content is
    /// still replaced by the target's file, as `git checkout` does.
    #[test]
    fn checkout_replaces_directory_of_tracked_files_with_target_file() {
        let (_dir, root, _c1, c2) = setup_dir_to_file();
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert_eq!(fs::read_to_string(root.join("d")).unwrap(), "merged file\n");
        assert!(report.kept_directories.is_empty());
        super::set_head(&repo, c2.parse().expect("oid")).expect("set head");
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
    }

    /// bn-13aze (symmetric case): the target adds `d/x` where the worktree
    /// has an ignored FILE `d` (gix used to remove it). The file is kept,
    /// nothing under `d/` is written, the index holds `d/x`.
    #[test]
    fn checkout_keeps_ignored_file_where_target_has_directory() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join(".gitignore"), ".env\n").unwrap();
        let c1 = crate::test_support::commit_all(&root, "c1");
        fs::create_dir(root.join(".env")).unwrap();
        fs::write(root.join(".env/x"), "merged x\n").unwrap();
        git(&root, &["add", "-f", ".env/x"]);
        git(&root, &["commit", "-q", "-m", "c2: .env/x"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["checkout", "--quiet", "--force", "--detach", &c1]);
        fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert_eq!(fs::read_to_string(root.join(".env")).unwrap(), "SECRET=1\n");
        assert_eq!(report.kept_files, vec![std::path::PathBuf::from(".env")]);
        assert!(report.kept_directories.is_empty());
        assert_eq!(git(&root, &["ls-files", "--", ".env/x"]), ".env/x");
        // An untracked symlink in the way is kept too (never followed).
        #[cfg(unix)]
        {
            // bn-k8848: git refuses (even with --force) to check out over a
            // skip-worktree entry whose path the user's file occupies; move
            // the file out of the way first.
            fs::remove_file(root.join(".env")).unwrap();
            git(&root, &["checkout", "--quiet", "--force", "--detach", &c1]);
            std::os::unix::fs::symlink("elsewhere", root.join(".env")).unwrap();
            let repo = GixRepo::open(&root).expect("open");
            let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
                .expect("checkout c2");
            assert_eq!(report.kept_files, vec![std::path::PathBuf::from(".env")]);
            assert_eq!(
                fs::read_link(root.join(".env")).unwrap(),
                Path::new("elsewhere")
            );
        }
    }

    /// bn-13aze: a TRACKED file the target turns into a directory is
    /// replaced, as `git checkout` does (its content is committed).
    #[test]
    fn checkout_replaces_tracked_file_with_target_directory() {
        let (_dir, root, _) = crate::test_support::init_test_repo_with_commit();
        fs::write(root.join("p"), "file\n").unwrap();
        let c1 = crate::test_support::commit_all(&root, "c1");
        fs::remove_file(root.join("p")).unwrap();
        fs::create_dir(root.join("p")).unwrap();
        fs::write(root.join("p/x"), "x\n").unwrap();
        let c2 = crate::test_support::commit_all(&root, "c2");
        git(&root, &["checkout", "--quiet", "--force", "--detach", &c1]);
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert!(report.kept_files.is_empty());
        assert_eq!(fs::read_to_string(root.join("p/x")).unwrap(), "x\n");
    }

    /// bn-13aze: a symlink to a directory where the target has a file is a
    /// link, not the user's directory: the link is replaced, nothing behind
    /// it is touched or walked.
    #[cfg(unix)]
    #[test]
    fn checkout_replaces_symlink_to_directory_without_following_it() {
        let (_dir, root, _c1, c2) = setup_dir_to_file();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join(".env"), "keep\n").unwrap();
        fs::remove_file(root.join("d/a.txt")).unwrap();
        fs::remove_dir(root.join("d")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("d")).unwrap();
        let repo = GixRepo::open(&root).expect("open");
        let report = super::checkout_tree_report(&repo, c2.parse().expect("oid"), &root)
            .expect("checkout c2");
        assert!(report.kept_directories.is_empty());
        assert_eq!(fs::read_to_string(root.join("d")).unwrap(), "merged file\n");
        assert_eq!(
            fs::read_to_string(outside.path().join(".env")).unwrap(),
            "keep\n"
        );
    }
}
