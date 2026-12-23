//! Index (staging area) operations for [`GixRepo`].

use crate::GixRepo;
use crate::error::GitError;

/// Reset the index to match HEAD, unstaging all staged changes.
///
/// This reads HEAD's tree into the index without touching the working tree,
/// equivalent to `git reset HEAD`.
/// The stat of `entry` in `index`, if it proves the file unchanged for as long
/// as it matches: `None` if the file may have been written after the index
/// recorded it, within the resolution of the clock ("racy").
pub fn settled_stat(
    index: &gix::index::State,
    entry: &gix::index::Entry,
) -> Option<gix::index::entry::Stat> {
    let options = gix::index::entry::stat::Options {
        check_stat: true,
        use_nsec: true,
        ..Default::default()
    };
    (entry.stat.mtime.secs != 0 && !entry.stat.is_racy(index.timestamp(), options))
        .then_some(entry.stat)
}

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

    // Keep the stat of every entry that stays the same, like `git reset`, so
    // that the next status need not read each file, and an LFS file is not
    // compared as raw bytes with its pointer.
    let mut state = state;
    if let Ok(old) = repo.repo.open_index() {
        let known: std::collections::HashMap<_, _> = old
            .entries()
            .iter()
            .filter(|e| e.stage() == gix::index::entry::Stage::Unconflicted)
            .filter_map(|e| Some((e.path(&old), (e.id, e.mode, settled_stat(&old, e)?))))
            .collect();
        for (entry, path) in state.entries_mut_with_paths() {
            if let Some((id, mode, stat)) = known.get(path)
                && (*id, *mode) == (entry.id, entry.mode)
            {
                entry.stat = *stat;
            }
        }
    }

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
