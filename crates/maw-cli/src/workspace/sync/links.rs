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
//! A commit on top of an open conflict has the markers in it as well. It is
//! replayed with what it changed, and the files that it left as the sync wrote them
//! come from the replay of the commit below ([`OpenConflicts`], bn-2n1lm).
//!
//! See `notes/conflicts-from-the-original-commits.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use maw_core::merge::materialize::is_tool_placeholder_blob;
use maw_core::refs::{CONFLICTS_PREFIX, read_ref, workspace_epoch_ref};
use maw_git::{EntryMode, GitOid, GitRepo as _, GixRepo, RefName, TreeEdit, TreeEntry};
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

/// A commit of the user with a file that has a conflict and was changed since. It
/// cannot be replayed: the markers would be taken for content.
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

/// The conflicts that a commit has from a replayed one: itself, or one below it.
#[derive(Clone, Debug, Default)]
pub struct Open {
    /// The replayed commit that they are from. `None` if neither the commit nor a
    /// parent of it has any.
    pub from: Option<GitOid>,
    /// Files that are as the sync wrote them.
    pub untouched: BTreeSet<PathBuf>,
    /// Files that somebody changed or renamed since, and that still have one.
    pub edited: BTreeSet<PathBuf>,
}

/// Finds the open conflicts of commits (bn-2n1lm).
pub struct OpenConflicts<'a> {
    repo: &'a GixRepo,
    links: &'a Links,
    ws_name: &'a str,
    /// No commit that this one has can have an open conflict.
    main: GitOid,
    /// What the workspace is based on. Text that looks like a conflict and is in
    /// this version of a file is its content.
    base: GitOid,
    known: HashMap<GitOid, Open>,
}

impl<'a> OpenConflicts<'a> {
    pub fn new(
        repo: &'a GixRepo,
        links: &'a Links,
        ws_name: &'a str,
        main: GitOid,
        base: GitOid,
    ) -> Self {
        Self {
            repo,
            links,
            ws_name,
            main,
            base,
            known: HashMap::new(),
        }
    }

    /// # Errors
    ///
    /// Returns an error if a commit or file cannot be read.
    pub fn of(&mut self, commit: GitOid) -> Result<Open> {
        if self.links.0.is_empty() {
            return Ok(Open::default());
        }
        if !self.known.contains_key(&commit) {
            for commit in self.repo.walk_commits(self.main, commit, true)? {
                if !self.known.contains_key(&commit) {
                    let open = self.find(commit)?;
                    self.known.insert(commit, open);
                }
            }
        }
        Ok(self.known.get(&commit).cloned().unwrap_or_default())
    }

    /// The parents of `commit` are known, or `main` has them.
    fn find(&self, commit: GitOid) -> Result<Open> {
        if let Some(link) = self.links.get(commit) {
            return Ok(Open {
                from: (!link.open.is_empty()).then_some(commit),
                untouched: link.open.clone(),
                edited: BTreeSet::new(),
            });
        }
        let parents = self.repo.read_commit(commit)?.parents;
        let below: Vec<&Open> = parents
            .iter()
            .filter_map(|parent| self.known.get(parent))
            .filter(|open| !open.untouched.is_empty() || !open.edited.is_empty())
            .collect();
        let mut found = Open::default();
        for from in below.iter().filter_map(|open| open.from) {
            if found.from.replace(from) == Some(from) {
                continue;
            }
            let Some(link) = self.links.get(from) else {
                continue;
            };
            let mut changed = BTreeSet::new();
            for path in &link.open {
                let now = entry_at(self.repo, commit, path)?;
                if now.is_some() && now == entry_at(self.repo, from, path)? {
                    found.untouched.insert(path.clone());
                } else {
                    changed.insert(path.clone());
                }
            }
            found
                .edited
                .extend(self.still_open(&changed, from, commit)?);
        }
        // Two conflicts that a merge brought together: there is no one commit
        // below that has both.
        if below.iter().any(|open| open.from != found.from) {
            found.edited.append(&mut found.untouched);
        }
        Ok(found)
    }

    /// Which of these files, with a conflict in the replayed commit `from`, still
    /// have it in `commit`: where they were, or under another name.
    fn still_open(
        &self,
        paths: &BTreeSet<PathBuf>,
        from: GitOid,
        commit: GitOid,
    ) -> Result<Vec<PathBuf>> {
        let repo = self.repo;
        let mut open = Vec::new();
        let mut gone = false;
        for path in paths {
            match file_at(repo, commit, path)? {
                Some(file) => {
                    let base = file_at(repo, self.base, path)?.unwrap_or_default();
                    if has_conflict(&file, &base, self.ws_name) {
                        open.push(path.clone());
                    }
                }
                None => gone = true,
            }
        }
        if gone {
            let tree = |commit| Ok::<_, anyhow::Error>(repo.read_commit(commit)?.tree_oid);
            for entry in repo.diff_trees(Some(tree(from)?), tree(commit)?)? {
                let path = PathBuf::from(&entry.path);
                let is_new = entry.old_oid.is_zero() && !entry.new_oid.is_zero();
                if is_new
                    && file_at(repo, commit, &path)?
                        .is_some_and(|file| is_tool_placeholder_blob(&file))
                {
                    open.push(path);
                }
            }
        }
        Ok(open)
    }

    /// The version of the workspace of all files at `commit`, without the text of
    /// a conflict, and what it is based on: two commits, made if there is none.
    ///
    /// For showing a conflict. A replay does not need it.
    fn own_version(&mut self, commit: GitOid) -> Result<Option<(GitOid, GitOid)>> {
        let commit = self.links.source(commit)?.unwrap_or(commit);
        let Some(base) = self.repo.merge_base(commit, self.main)? else {
            return Ok(None);
        };
        let open = self.of(commit)?;
        let Some(from) = open.from.filter(|_| !open.untouched.is_empty()) else {
            return Ok(Some((base, commit)));
        };
        let Some((base_below, own_below)) = self.own_version(from)? else {
            return Ok(None);
        };
        let with_files_of = |commit: GitOid, other: GitOid, parent: GitOid| -> Result<GitOid> {
            let mut edits = Vec::new();
            for path in &open.untouched {
                let name = path.display().to_string();
                edits.push(match entry_at(self.repo, other, path)? {
                    Some((mode, oid)) => TreeEdit::Upsert {
                        path: name,
                        mode,
                        oid,
                    },
                    None => TreeEdit::Remove { path: name },
                });
            }
            let tree = self.repo.read_commit(commit)?.tree_oid;
            let tree = self.repo.edit_tree(tree, &edits)?;
            let message = format!("maw: {commit} without conflict text");
            Ok(self.repo.create_commit(tree, &[parent], &message, None)?)
        };
        let base = with_files_of(base, base_below, base)?;
        Ok(Some((base, with_files_of(commit, own_below, base)?)))
    }
}

fn entry_at(repo: &GixRepo, commit: GitOid, path: &Path) -> Result<Option<(EntryMode, GitOid)>> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("not UTF-8: {}", path.display()))?;
    let file = repo.read_blob_at_path(commit, path)?;
    Ok(file.map(|(mode, oid, _bytes)| (mode, oid)))
}

/// The content of a file. `None` if the commit has no file there.
pub fn file_at(repo: &GixRepo, commit: GitOid, path: &Path) -> Result<Option<Vec<u8>>> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("not UTF-8: {}", path.display()))?;
    let file = repo.read_blob_at_path(commit, path)?;
    Ok(file.map(|(_mode, _oid, bytes)| bytes))
}

/// The version of the workspace of all files at HEAD, without the text of the
/// conflicts that a sync left, as what it is based on and a commit. `None` if HEAD
/// has no such text.
///
/// # Errors
///
/// Returns an error if a commit cannot be read.
pub fn own_version_of_head(
    ws_name: &str,
    ws_path: &Path,
    main: GitOid,
) -> Result<Option<(GitOid, GitOid)>> {
    let repo = GixRepo::open(ws_path)?;
    let links = Links::read(&repo)?;
    let head = repo.rev_parse("HEAD")?;
    let mut conflicts = OpenConflicts::new(&repo, &links, ws_name, main, main);
    if conflicts.of(head)?.untouched.is_empty() {
        return Ok(None);
    }
    conflicts.own_version(head)
}

/// For each file, the newest commit that has the version of the workspace, without
/// the text of a conflict that a sync left: HEAD, or what HEAD was made from.
///
/// # Errors
///
/// Returns an error if a commit cannot be read.
pub fn own_commits(
    ws_name: &str,
    repo: &GixRepo,
    main: GitOid,
    paths: &[&Path],
) -> Result<BTreeMap<PathBuf, GitOid>> {
    let links = Links::read(repo)?;
    let head = repo.rev_parse("HEAD")?;
    let mut conflicts = OpenConflicts::new(repo, &links, ws_name, main, main);
    let mut own = BTreeMap::new();
    for path in paths {
        let mut commit = links.source(head)?.unwrap_or(head);
        loop {
            let open = conflicts.of(commit)?;
            let has_text = open.untouched.contains(*path) || open.edited.contains(*path);
            let Some(from) = open.from.filter(|_| has_text) else {
                break;
            };
            let Some(source) = links.source(from)?.filter(|source| *source != commit) else {
                break;
            };
            commit = source;
        }
        own.insert(path.to_path_buf(), commit);
    }
    Ok(own)
}

/// Whether a sync can replace the open conflicts of a workspace: they are as an
/// earlier sync wrote them, also if there are commits on top, and nothing is
/// uncommitted. If that cannot be told: no.
pub fn can_replace(root: &Path, ws_name: &str, ws_path: &Path, open: &[PathBuf]) -> bool {
    let is_untouched = || -> Result<bool> {
        let Some(base) = read_ref(root, &workspace_epoch_ref(ws_name))? else {
            return Ok(false);
        };
        let base = base.as_str().parse()?;
        let repo = GixRepo::open(ws_path)?;
        let links = Links::read(&repo)?;
        let head = repo.rev_parse("HEAD")?;
        let found = OpenConflicts::new(&repo, &links, ws_name, base, base).of(head)?;
        Ok(found.edited.is_empty() && open.iter().all(|path| found.untouched.contains(path)))
    };
    is_untouched().unwrap_or(false) && dirty_status_entries(ws_path).is_ok_and(|d| d.is_empty())
}
