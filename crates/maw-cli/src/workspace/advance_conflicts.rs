//! Durable record of `maw ws advance` conflicts that leave no conflict markers
//! (bn-k02to).
//!
//! A merge captures a workspace's uncommitted files, so an unresolved advance
//! conflict must keep the workspace out of merges. For files with markers the
//! rebase sidecar does that, with the markers as evidence. A file the epoch
//! deleted, a binary file, a symlink or a file/directory clash has no such
//! evidence on disk, so these paths are recorded here and stay unresolved
//! until the user accepts what is on disk:
//! `maw ws resolve <ws> --accept-current -- <path>`.
//!
//! The record is also written BEFORE an advance changes anything, marked
//! `interrupted`, and replaced by the real outcome at the end. If the advance
//! is killed, or its outcome cannot be recorded, the workspace therefore stays
//! unmergeable instead of looking ready.
//!
//! It lives in the worktree's private git directory, so it goes away with the
//! workspace and can never apply to a later one of the same name.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use maw_core::merge::materialize::{MAIN_LABEL, OLD_MAIN_LABEL};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "maw-advance-conflicts.json";

/// The one path of an `interrupted` record: the whole workspace.
pub const WHOLE_WORKSPACE: &str = ".";

/// One conflicted path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvanceConflictEntry {
    /// Path relative to the workspace root.
    pub path: String,
    /// Same values as in the advance JSON output.
    pub conflict_type: String,
}

/// The unresolved conflicts of a workspace's last advance.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdvanceConflictRecord {
    /// The epoch advanced to.
    pub epoch: String,
    /// Ref pinning the uncommitted files as they were before the advance.
    pub recovery_ref: Option<String>,
    /// The unresolved paths.
    pub conflicts: Vec<AdvanceConflictEntry>,
}

impl AdvanceConflictRecord {
    /// The write-ahead record: nothing about the workspace is trusted until
    /// the advance replaces or clears it.
    pub fn interrupted(epoch: &str, recovery_ref: Option<String>) -> Self {
        Self {
            epoch: epoch.to_owned(),
            recovery_ref,
            conflicts: vec![AdvanceConflictEntry {
                path: WHOLE_WORKSPACE.to_owned(),
                conflict_type: "interrupted".to_owned(),
            }],
        }
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        self.conflicts
            .iter()
            .map(|c| PathBuf::from(&c.path))
            .collect()
    }
}

/// `<worktree git dir>/maw-advance-conflicts.json`. Reads `.git` directly:
/// `ws list` and `ws status` ask for every workspace.
fn record_path(ws_path: &Path) -> Result<PathBuf> {
    let dot_git = ws_path.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git.join(FILE_NAME));
    }
    let link =
        std::fs::read_to_string(&dot_git).with_context(|| format!("read {}", dot_git.display()))?;
    let dir = link
        .trim_end()
        .strip_prefix("gitdir: ")
        .with_context(|| format!("{} is not a gitdir link", dot_git.display()))?;
    Ok(ws_path.join(dir).join(FILE_NAME))
}

/// The record, or `None` if there is none.
///
/// # Errors
///
/// A record that exists but cannot be read is an error, never "no conflicts".
pub fn read(ws_path: &Path) -> Result<Option<AdvanceConflictRecord>> {
    if ws_path.join(".git").symlink_metadata().is_err() {
        return Ok(None); // not a worktree: nothing can have been recorded
    }
    let path = record_path(ws_path)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    serde_json::from_str(&text)
        .map(Some)
        .with_context(|| format!("parse {}", path.display()))
}

/// Replace the record; one without conflicts is removed.
pub fn write(ws_path: &Path, record: &AdvanceConflictRecord) -> Result<()> {
    let path = record_path(ws_path)?;
    if !record.conflicts.is_empty() {
        return super::working_copy::write_json_atomic(&path, record);
    }
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Accept what is on disk at each of `paths` (a directory covers everything
/// recorded under it, `.` everything). Returns the arguments that match no
/// recorded conflict, for the caller to handle.
///
/// # Errors
///
/// Changes nothing if an accepted file still has conflict markers.
pub fn accept(ws_path: &Path, name: &str, paths: &[String]) -> Result<Vec<String>> {
    let Some(mut record) = read(ws_path)? else {
        return Ok(paths.to_vec());
    };
    let covers = |arg: &str, entry: &str| {
        arg == WHOLE_WORKSPACE || arg == "./" || Path::new(entry).starts_with(arg)
    };
    let (rest, matched): (Vec<String>, Vec<String>) = paths
        .iter()
        .cloned()
        .partition(|arg| !record.conflicts.iter().any(|c| covers(arg, &c.path)));
    let (accepted, left): (Vec<_>, Vec<_>) = record
        .conflicts
        .into_iter()
        .partition(|c| matched.iter().any(|arg| covers(arg, &c.path)));
    // An interrupted advance recorded no single paths, so scan for markers.
    let marked: Vec<PathBuf> = if accepted.iter().any(|c| c.path == WHOLE_WORKSPACE) {
        super::resolve::find_conflicted_files(ws_path)?
    } else {
        accepted
            .iter()
            .map(|c| PathBuf::from(&c.path))
            .filter(|p| has_markers(&ws_path.join(p)))
            .collect()
    };
    if let Some(path) = marked.first() {
        bail!(
            "'{}' in workspace '{name}' still has conflict markers; nothing was accepted.\n  \
             Edit the file to remove them, then retry: maw ws resolve {name} --accept-current -- {}",
            path.display(),
            quote_all(&matched.iter().map(PathBuf::from).collect::<Vec<_>>())
        );
    }
    record.conflicts = left;
    write(ws_path, &record)?;
    for c in &accepted {
        println!("  accepted: {}", c.path);
    }
    if !accepted.is_empty() && !record.conflicts.is_empty() {
        println!("{} path(s) still to resolve:", record.conflicts.len());
        print!("{}", instructions(name, &record));
    }
    Ok(rest)
}

/// Whether the regular file at `path` has a conflict marker of an advance.
pub fn has_markers(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
        && std::fs::read(path).is_ok_and(|bytes| {
            bytes
                .split(|b| *b == b'\n')
                .filter_map(|line| line.strip_prefix(b"<<<<<<< "))
                .any(|side| {
                    [MAIN_LABEL, OLD_MAIN_LABEL]
                        .iter()
                        .any(|label| side.starts_with(label.as_bytes()))
                })
        })
}

fn quote_all(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| super::merge::shell_quote_path(p))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What is unresolved and how to finish, as indented lines.
pub fn instructions(name: &str, record: &AdvanceConflictRecord) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if record.conflicts.iter().any(|c| c.path == WHOLE_WORKSPACE) {
        let _ = writeln!(
            out,
            "  `maw ws advance {name}` did not finish: files in the workspace may be old or missing.\n    \
             Compare: maw exec {name} -- git status"
        );
    } else {
        for c in &record.conflicts {
            let _ = writeln!(out, "    [{:>20}] {}", c.conflict_type, c.path);
        }
    }
    if let Some(r) = &record.recovery_ref {
        let _ = writeln!(
            out,
            "  Your files as they were before the advance: maw ws recover --ref {r} --show <path>"
        );
    }
    let _ = writeln!(
        out,
        "  Put the version you want on disk, then accept it (`maw ws merge` refuses until then):\n    \
         maw ws resolve {name} --accept-current -- {}",
        quote_all(&record.paths())
    );
    out
}
