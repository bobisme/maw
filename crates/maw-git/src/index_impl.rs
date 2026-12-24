//! Index (staging area) operations for [`GixRepo`].

use crate::GixRepo;
use crate::error::GitError;

/// Set the stat of every LFS file whose content is the committed one. Without
/// git-lfs, a content comparison reads it as modified: its blob is a pointer.
///
/// Only for files last written at least two seconds ago. An edit after this
/// check then has another second in its stat, and cannot be missed.
#[cfg(feature = "lfs")]
fn stat_unmodified_lfs_files(repo: &GixRepo, state: &mut gix::index::State) {
    let Some(workdir) = repo.repo.workdir() else {
        return;
    };
    let Ok(attrs) = maw_lfs::AttrsMatcher::from_workdir(workdir) else {
        return;
    };
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    for (entry, path) in state.entries_mut_with_paths() {
        let Some(path) = std::str::from_utf8(path).ok().filter(|p| attrs.is_lfs(p)) else {
            continue;
        };
        if let Some(stat) =
            crate::checkout_impl::stat_of_unmodified_lfs_file(repo, workdir, entry.id, path)
            && u64::from(stat.mtime.secs) + 2 <= now.as_secs()
        {
            entry.stat = stat;
        }
    }
}

/// Reset the index to match HEAD, unstaging all staged changes.
///
/// This reads HEAD's tree into the index without touching the working tree,
/// equivalent to `git reset HEAD`.
pub fn unstage_all(repo: &GixRepo) -> Result<(), GitError> {
    let head_commit = repo
        .repo
        .head_commit()
        .map_err(|e| GitError::BackendError {
            message: format!("failed to resolve HEAD commit: {e}"),
        })?;

    let head_tree_id = head_commit.tree_id().map_err(|e| GitError::BackendError {
        message: format!("failed to read HEAD tree id: {e}"),
    })?;

    // Build a new index state from the HEAD tree.
    let state = gix::index::State::from_tree(
        &head_tree_id,
        &repo.repo.objects,
        gix::validate::path::component::Options::default(),
    )
    .map_err(|e| GitError::BackendError {
        message: format!("failed to create index from tree: {e}"),
    })?;

    // Entries have an empty stat, so the next status compares content. Do not
    // carry the old stats over (bn-37nqw): they are compared in whole seconds,
    // so a same-size edit in the recorded second looks unchanged, and a merge
    // would then overwrite it.
    #[cfg(feature = "lfs")]
    let mut state = state;
    #[cfg(feature = "lfs")]
    stat_unmodified_lfs_files(repo, &mut state);

    // Write the new index to disk.
    let mut new_index = gix::index::File::from_state(state, repo.repo.index_path());
    new_index
        .write(gix::index::write::Options::default())
        .map_err(|e| GitError::BackendError {
            message: format!("failed to write index: {e}"),
        })?;

    // bn-k8848: the index came from HEAD's tree, without the skip-worktree
    // bits of the kept paths' merged entries; put them back.
    crate::kept_impl::reconcile_quietly(repo);
    Ok(())
}
