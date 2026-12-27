//! What a replayed commit was made from (bn-1c0yx).
//!
//! A sync that conflicts commits files with conflict markers. These are for
//! people to read and never the input of a merge: the next sync replays the
//! commit that the user made, not the one with the markers. So any number of
//! syncs gives the one conflict between the workspace's own change and main as
//! it is now, and none if main stops disagreeing.
//!
//! If a sync leaves a conflict in any commit, all commits it made are linked to
//! the ones they were made from: in a table in a commit at
//! `refs/manifold/conflicts/<the last commit it made>`, whose parents are the
//! original commits, so that `git gc` keeps them. A table is written once and is
//! never wrong, whatever somebody does with the workspace, its name or the
//! commits. An amended commit has another id and is a commit of the user. `maw
//! gc` removes a table when git has deleted the commits it made ([`prune`]).
//!
//! See `notes/conflicts-from-the-original-commits.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use maw_core::merge::materialize::is_tool_placeholder_blob;
use maw_core::refs::CONFLICTS_PREFIX;
use maw_git::{EntryMode, GitOid, GitRepo as _, GixRepo, RefName, TreeEntry};
use serde::{Deserialize, Serialize};

use super::checks::dirty_status_entries;
use crate::workspace::conflict_state::has_conflict;

const TABLE_FILE: &str = "commits.json";

/// What one replayed commit was made from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    source: String,
    /// The files that have a conflict in the replayed commit.
    open: BTreeSet<PathBuf>,
}

impl Link {
    pub fn new(source: GitOid, open: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            source: source.to_string(),
            open: open.into_iter().collect(),
        }
    }
}

/// Replayed commit -> what it was made from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links(BTreeMap<String, Link>);

/// A commit of the user that still has a conflict in it. It cannot be replayed:
/// the markers would be taken for content.
#[derive(Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub ws_name: String,
    pub commit: GitOid,
    pub paths: Vec<PathBuf>,
}

impl std::fmt::Display for Unresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            ws_name,
            commit,
            paths,
        } = self;
        writeln!(
            f,
            "Workspace '{ws_name}' was not synced: commit {} still has conflict markers of an earlier sync in:",
            &commit.to_string()[..12]
        )?;
        for path in paths {
            writeln!(f, "  - {}", path.display())?;
        }
        write!(
            f,
            "  Finish the resolution and commit it: maw ws resolve {ws_name} --list\n  \
             Then: maw ws sync {ws_name}"
        )
    }
}

impl std::error::Error for Unresolved {}

impl Links {
    /// All links of this repository. A workspace can have commits of another,
    /// such as a destroyed one it was restored from. A table that cannot be
    /// read is as good as none: its workspace has to resolve its conflicts
    /// before the next sync.
    ///
    /// # Errors
    ///
    /// Returns an error if the refs cannot be listed.
    pub fn read(repo: &GixRepo) -> Result<Self> {
        let mut all = Self::default();
        for (name, commit) in repo.list_refs(CONFLICTS_PREFIX)? {
            match Self::read_table(repo, commit) {
                Ok(table) => all.extend(table),
                Err(e) => tracing::warn!(name = %name.as_str(), error = %e, "unreadable links"),
            }
        }
        Ok(all)
    }

    fn read_table(repo: &GixRepo, commit: GitOid) -> Result<Self> {
        let (_, _, table) = repo
            .read_blob_at_path(commit, TABLE_FILE)?
            .with_context(|| format!("no {TABLE_FILE}"))?;
        Ok(serde_json::from_slice(&table)?)
    }

    pub fn insert(&mut self, commit: GitOid, link: Link) {
        self.0.insert(commit.to_string(), link);
    }

    fn has_open(&self) -> bool {
        self.0.values().any(|link| !link.open.is_empty())
    }

    fn get(&self, commit: GitOid) -> Option<&Link> {
        self.0.get(&commit.to_string())
    }

    /// The commit that `commit` was made from. `None` if the user made it.
    ///
    /// # Errors
    ///
    /// Returns an error if the entry has no valid commit id.
    pub fn source(&self, commit: GitOid) -> Result<Option<GitOid>> {
        self.get(commit)
            .map(|link| {
                let source = link.source.parse();
                source.map_err(|e| anyhow::anyhow!("invalid link of {commit}: {e}"))
            })
            .transpose()
    }

    /// The conflict that the last of `commits` (oldest first) still has, if the
    /// user made it on top of an open one. `base` is what they are based on.
    ///
    /// Commits before it do not matter: what the workspace has is what the last
    /// one has.
    ///
    /// # Errors
    ///
    /// Returns an error if a commit or file cannot be read.
    pub fn unresolved(
        &self,
        repo: &GixRepo,
        ws_name: &str,
        commits: &[GitOid],
        base: GitOid,
    ) -> Result<Option<Unresolved>> {
        let mut open: HashMap<GitOid, BTreeSet<PathBuf>> = HashMap::new();
        let mut last = None;
        for &commit in commits {
            if let Some(link) = self.get(commit) {
                open.insert(commit, link.open.clone());
                last = None;
                continue;
            }
            let mut paths = BTreeSet::new();
            for parent in repo.read_commit(commit)?.parents {
                if let Some(of_parent) = open.get(&parent) {
                    paths.extend(still_open(repo, ws_name, of_parent, parent, commit, base)?);
                }
            }
            last = (!paths.is_empty()).then(|| Unresolved {
                ws_name: ws_name.to_owned(),
                commit,
                paths: paths.iter().cloned().collect(),
            });
            open.insert(commit, paths);
        }
        Ok(last)
    }

    fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Keep these links of the commits that a replay made. `tip` is the last of
    /// them.
    ///
    /// # Errors
    ///
    /// Returns an error if they could not be written. The commits must not
    /// become those of a workspace then.
    pub fn keep(&self, repo: &GixRepo, tip: GitOid) -> Result<()> {
        if !self.has_open() {
            return Ok(());
        }
        let name = RefName::new(&format!("{CONFLICTS_PREFIX}{tip}"))
            .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?;
        let table = repo.write_blob(&serde_json::to_vec_pretty(self)?)?;
        let tree = repo.write_tree(&[TreeEntry {
            name: TABLE_FILE.to_owned(),
            mode: EntryMode::Blob,
            oid: table,
        }])?;
        let message = format!("maw: what {tip} and the commits below it were made from");
        let commit = repo.create_commit(tree, &self.newest_sources(repo)?, &message, None)?;
        repo.write_ref(&name, commit, &message)?;
        Ok(())
    }

    /// The sources that are not the parent of another one: enough to keep all.
    fn newest_sources(&self, repo: &GixRepo) -> Result<Vec<GitOid>> {
        let mut sources: Vec<GitOid> = Vec::new();
        let mut parents: HashSet<GitOid> = HashSet::new();
        for link in self.0.values() {
            let source = link.source.parse();
            let source = source.map_err(|e| anyhow::anyhow!("invalid link: {e}"))?;
            if !sources.contains(&source) {
                sources.push(source);
                parents.extend(repo.read_commit(source)?.parents);
            }
        }
        sources.retain(|source| !parents.contains(source));
        Ok(sources)
    }
}

/// Remove the tables of which git has deleted all replayed commits. Returns how
/// many.
///
/// maw does not decide by itself whether somebody can still get at a commit: git
/// does, with all refs, reflogs and worktrees, when it deletes objects. As long
/// as one of the commits is there, its table is, and so are the original commits.
///
/// # Errors
///
/// Returns an error if the refs or an object cannot be read. That table, and
/// those after it, stay.
pub fn prune(repo: &GixRepo, dry_run: bool) -> Result<usize> {
    let mut removed = 0;
    for (name, commit) in repo.list_refs(CONFLICTS_PREFIX)? {
        let Ok(table) = Links::read_table(repo, commit) else {
            continue;
        };
        let mut is_needed = false;
        for replayed in table.0.keys() {
            is_needed |= match replayed.parse() {
                Ok(replayed) => repo.has_object(replayed)?,
                Err(_) => true,
            };
        }
        if is_needed {
            continue;
        }
        if !dry_run {
            repo.delete_ref_cas(&name, commit)?;
        }
        removed += 1;
    }
    Ok(removed)
}

/// Which of the files with a conflict in `parent` still have it in `commit`,
/// made on top of it: where they were, or under another name.
fn still_open(
    repo: &GixRepo,
    ws_name: &str,
    open_in_parent: &BTreeSet<PathBuf>,
    parent: GitOid,
    commit: GitOid,
    base: GitOid,
) -> Result<Vec<PathBuf>> {
    let mut open = Vec::new();
    let mut gone = false;
    for path in open_in_parent {
        match file_at(repo, commit, path)? {
            Some(file) => {
                let base = file_at(repo, base, path)?.unwrap_or_default();
                if has_conflict(&file, &base, ws_name) {
                    open.push(path.clone());
                }
            }
            None => gone = true,
        }
    }
    if gone {
        let tree = |commit| Ok::<_, anyhow::Error>(repo.read_commit(commit)?.tree_oid);
        for entry in repo.diff_trees(Some(tree(parent)?), tree(commit)?)? {
            let path = PathBuf::from(&entry.path);
            let is_new = entry.old_oid.is_zero() && !entry.new_oid.is_zero();
            if is_new
                && file_at(repo, commit, &path)?.is_some_and(|file| is_tool_placeholder_blob(&file))
            {
                open.push(path);
            }
        }
    }
    Ok(open)
}

/// The content of a file. `None` if the commit has no file there.
pub fn file_at(repo: &GixRepo, commit: GitOid, path: &Path) -> Result<Option<Vec<u8>>> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("not UTF-8: {}", path.display()))?;
    let file = repo.read_blob_at_path(commit, path)?;
    Ok(file.map(|(_mode, _oid, bytes)| bytes))
}

/// The commit that HEAD of a workspace was made from, and what of `main` that
/// was based on. `None` if the user made HEAD.
///
/// # Errors
///
/// Returns an error if a commit cannot be read.
pub fn original_of_head(ws_path: &Path, main: GitOid) -> Result<Option<(GitOid, GitOid)>> {
    let repo = GixRepo::open(ws_path)?;
    let Some(source) = Links::read(&repo)?.source(repo.rev_parse("HEAD")?)? else {
        return Ok(None);
    };
    let base = repo.merge_base(source, main)?;
    Ok(base.map(|base| (base, source)))
}

/// Whether a sync can replace the open conflicts of a workspace: they are all of
/// the commit at HEAD, that commit is one that maw made, and nothing is
/// uncommitted. If that cannot be told: no.
pub fn can_replace(ws_path: &Path, open: &[PathBuf]) -> bool {
    let is_linked = || -> Result<bool> {
        let repo = GixRepo::open(ws_path)?;
        let links = Links::read(&repo)?;
        let link = links.get(repo.rev_parse("HEAD")?);
        Ok(link.is_some_and(|link| open.iter().all(|path| link.open.contains(path))))
    };
    is_linked().unwrap_or(false) && dirty_status_entries(ws_path).is_ok_and(|d| d.is_empty())
}
