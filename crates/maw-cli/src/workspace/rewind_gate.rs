//! Refuse a merge that would undo changes of the target without any commit of
//! the workspace having asked for it (bn-1f3ga).
//!
//! maw up to 1.0.0-pre.21 replayed a merge commit as its delta to the first
//! parent. That delta holds everything the merge brought in from main, so a
//! rebase put the old version of those files over newer changes, reported the
//! workspace as clean, and merging it removed the changes from main. The
//! replay is fixed, but workspaces it damaged still exist, and a merge
//! resolved the wrong way by hand looks the same.
//!
//! The evidence: a path that differs from the epoch, was changed only by merge
//! commits, and there
//!
//! - holds content the epoch's own history already replaced or deleted, or
//! - is deleted (unless the merge moved it along with a directory the
//!   workspace renamed, as git does), or
//! - has another mode.
//!
//! New content that only a merge commit has is accepted: somebody wrote it
//! while resolving. A plain commit that restores old content (a revert) is a
//! decision somebody made; the merge only warns about it (bn-39zu).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use maw_git::{GitOid, GitRepo, GixRepo};

use super::merge::shell_quote_path;
use super::sync::rebase::Replay;

/// The paths a workspace would undo, and the epoch it is on.
struct Undone {
    epoch: String,
    /// The epoch has a version of these to go back to.
    restore: Vec<PathBuf>,
    /// The epoch has nothing at these.
    remove: Vec<PathBuf>,
}

/// Refuse, or with `force` only warn, if merging `ws_name` would undo changes
/// of the target that none of its commits made. If the workspace is behind,
/// what gets merged is not its HEAD but `replay`.
pub(super) fn refuse_undone_target_changes(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    replay: Option<&Replay>,
    force: bool,
    into_target: &str,
) -> Result<()> {
    let undone = match undone_target_changes(root, ws_name, ws_path, replay) {
        Ok(Some(undone)) => undone,
        Ok(None) => return Ok(()),
        Err(e) if force => {
            eprintln!(
                "WARNING: --force: could not check whether workspace '{ws_name}' undoes changes \
                 of the target: {e:#}"
            );
            return Ok(());
        }
        // The cause goes into the message: `--check` prints no error chain.
        Err(e) => bail!(
            "Could not check whether workspace '{ws_name}' undoes changes of the target: {e:#}\n  \
             Check: maw doctor\n  \
             To merge without this check: maw ws merge {ws_name} --into {into_target} --force --message \"<msg>\""
        ),
    };
    let count = undone.restore.len() + undone.remove.len();
    let mut list = String::new();
    for path in undone.restore.iter().chain(&undone.remove) {
        let _ = writeln!(list, "  - {}", path.display());
    }
    if force {
        eprintln!(
            "WARNING: --force: merging '{ws_name}' undoes changes of the target at {count} \
             path(s) that no commit of the workspace changed:\n{}",
            list.trim_end()
        );
        return Ok(());
    }

    let short = &undone.epoch[..12.min(undone.epoch.len())];
    let mut commands = String::new();
    if !undone.restore.is_empty() {
        let _ = writeln!(
            commands,
            "    maw exec {ws_name} -- git checkout {short} -- {}",
            quoted(&undone.restore)
        );
    }
    if !undone.remove.is_empty() {
        let _ = writeln!(
            commands,
            "    maw exec {ws_name} -- git rm -- {}",
            quoted(&undone.remove)
        );
    }
    bail!(
        "Workspace '{ws_name}' would undo newer changes of the target: {count} path(s) have an old \
         version, are deleted or have another mode only because of a merge commit; no other \
         commit of the workspace changed them:\n\
         {list}  \
         Likely cause: maw 1.0.0-pre.21 or older rebased a workspace that had merged main.\n  \
         To take the target's version of these paths:\n\
         {commands}    \
         maw exec {ws_name} -- git commit -m \"fix: keep the target's changes\"\n  \
         If this is intended: maw ws merge {ws_name} --into {into_target} --force --message \"<msg>\""
    );
}

fn quoted(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| match p.to_str() {
            Some(_) => shell_quote_path(p),
            None => format!("$'{}'", p.as_os_str().as_encoded_bytes().escape_ascii()),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn undone_target_changes(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    replay: Option<&Replay>,
) -> Result<Option<Undone>> {
    let repo = GixRepo::open(ws_path)?;
    let (epoch, head) = if let Some(replay) = replay {
        (Some(replay.new_epoch().parse()?), replay.tip)
    } else {
        let head = repo.rev_parse("HEAD")?;
        (epoch_under(&repo, root, ws_name, head)?, head)
    };
    let Some(epoch) = epoch else {
        return Ok(None);
    };
    let Some(own) = plain_changes(&repo, epoch, head)? else {
        return Ok(None);
    };

    let epoch_tree = repo.read_commit(epoch)?.tree_oid;
    let head_tree = repo.read_commit(head)?.tree_oid;
    let changes = repo.diff_trees_exact(Some(epoch_tree), head_tree)?;
    let added_by_merges: HashMap<PathBuf, GitOid> = changes
        .iter()
        .filter(|(path, e)| e.old_oid.is_zero() && !own.paths.contains(path))
        .map(|(path, e)| (path.clone(), e.new_oid))
        .collect();

    let mut restore: Vec<PathBuf> = Vec::new();
    let mut remove: Vec<PathBuf> = Vec::new();
    // Content to look for in the history: path -> (blob, the epoch has the path).
    let mut suspects: HashMap<PathBuf, (GitOid, bool)> = HashMap::new();
    for (path, entry) in changes {
        if own.paths.contains(&path) {
            continue;
        }
        if entry.new_oid.is_zero() {
            let moved = own.moved_dirs.iter().any(|(from, to)| {
                path.strip_prefix(from)
                    .is_ok_and(|rest| added_by_merges.get(&to.join(rest)) == Some(&entry.old_oid))
            });
            if !moved {
                restore.push(path);
            }
        } else if !entry.old_oid.is_zero() && entry.old_mode != entry.new_mode {
            restore.push(path);
        } else {
            suspects.insert(path, (entry.new_oid, !entry.old_oid.is_zero()));
        }
    }

    if !suspects.is_empty() {
        for commit in repo.commits_reachable_from(epoch)? {
            let mut found = Vec::new();
            for (path, (blob, _)) in &suspects {
                if repo.blob_oid_at_commit(commit, path)? == Some(*blob) {
                    found.push(path.clone());
                }
            }
            for path in found {
                if let Some((_, in_epoch)) = suspects.remove(&path) {
                    let side = if in_epoch { &mut restore } else { &mut remove };
                    side.push(path);
                }
            }
            if suspects.is_empty() {
                break;
            }
        }
    }
    if restore.is_empty() && remove.is_empty() {
        return Ok(None);
    }
    restore.sort();
    remove.sort();
    Ok(Some(Undone {
        epoch: epoch.to_string(),
        restore,
        remove,
    }))
}

/// What the commits with one parent did.
struct PlainChanges {
    /// Every path they changed.
    paths: HashSet<PathBuf>,
    /// The directories they moved a file between, without the part both have
    /// at the end: `a/x/1 -> b/x/1` is `a -> b`.
    moved_dirs: HashSet<(PathBuf, PathBuf)>,
}

/// The plain changes in `epoch..head`. `None` if there is no merge commit in
/// it: then every change is the workspace's own.
fn plain_changes(repo: &GixRepo, epoch: GitOid, head: GitOid) -> Result<Option<PlainChanges>> {
    let mut has_merge = false;
    let mut plain = PlainChanges {
        paths: HashSet::new(),
        moved_dirs: HashSet::new(),
    };
    for commit in repo.walk_commits(epoch, head, false)? {
        let info = repo.read_commit(commit)?;
        if info.parents.len() > 1 {
            has_merge = true;
            continue;
        }
        let parent = match info.parents.first() {
            Some(p) => Some(repo.read_commit(*p)?.tree_oid),
            None => None,
        };
        let changes = repo.diff_trees_exact(parent, info.tree_oid)?;
        let mut deleted: HashMap<GitOid, Vec<&Path>> = HashMap::new();
        for (path, entry) in changes.iter().filter(|(_, e)| e.new_oid.is_zero()) {
            deleted.entry(entry.old_oid).or_default().push(path);
        }
        for (to, entry) in changes.iter().filter(|(_, e)| e.old_oid.is_zero()) {
            for from in deleted.get(&entry.new_oid).into_iter().flatten() {
                plain.moved_dirs.extend(moved_dir(from, to));
            }
        }
        plain
            .paths
            .extend(changes.into_iter().map(|(path, _)| path));
    }
    Ok(has_merge.then_some(plain))
}

/// The directories a file moved between if it kept its name.
fn moved_dir(from: &Path, to: &Path) -> Option<(PathBuf, PathBuf)> {
    if from.file_name() != to.file_name() {
        return None;
    }
    let (mut from, mut to) = (from.parent()?, to.parent()?);
    while from.file_name().is_some() && from.file_name() == to.file_name() {
        (from, to) = (from.parent()?, to.parent()?);
    }
    // Out of the root is no directory rename.
    (from != Path::new("")).then(|| (from.to_owned(), to.to_owned()))
}

/// The newest epoch commit `head` contains: the current epoch if it is on it,
/// else the epoch recorded for the workspace (a merge into another target).
fn epoch_under(repo: &GixRepo, root: &Path, ws_name: &str, head: GitOid) -> Result<Option<GitOid>> {
    let workspace_ref = maw_core::refs::workspace_epoch_ref(ws_name);
    for name in [maw_core::refs::EPOCH_CURRENT, workspace_ref.as_str()] {
        let Some(oid) = maw_core::refs::read_ref(root, name)? else {
            continue;
        };
        let oid: GitOid = oid
            .as_str()
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid OID in {name}: {e}"))?;
        if repo.is_ancestor(oid, head)? {
            return Ok(Some(oid));
        }
    }
    Ok(None)
}
