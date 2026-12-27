//! Effective conflict state — ONE source of truth (bn-8zqz / bn-21cj).
//!
//! Historically, four readers each derived "is this workspace conflicted?"
//! from a different signal and could disagree:
//!
//! * the merge gate (`merge::assert_sources_clean_for_merge`) trusted the
//!   structured/legacy sidecars verbatim,
//! * `maw ws conflicts` ran the merge engine plus an unfiltered worktree
//!   marker scan,
//! * `maw ws resolve --list` read the sidecar (then a dirty-working-copy
//!   fallback, bn-lm3i),
//! * `ws list` / `ws status` / `lifecycle:conflicted` read the raw sidecar
//!   count (bn-16x2).
//!
//! The field failure (bn-8zqz): after an agent MANUALLY resolved committed
//! conflict markers and committed the resolution, the sidecar became stale —
//! `ws conflicts` said "clean", `merge --check` blocked on the sidecar, and
//! `resolve --list` agreed with the blocker, while the actual file had zero
//! markers. Only an extra `maw ws sync` (and only on a non-stale workspace)
//! cleared the metadata.
//!
//! This module is the single helper all readers now consult. The rules:
//!
//! 1. A sidecar entry is only a GENUINE conflict if there is still evidence
//!    in the workspace: the file itself, in HEAD or on disk, has a marker as a
//!    sync writes it, other conflict text that its base does not have, or a
//!    tool-authored header
//!    (bn-3oau, bn-28d1). The file is read; whether some scan of the
//!    workspace finds it says nothing (bn-21c4l). A file that cannot be read
//!    counts as evidence.
//! 2. Sidecar-with-no-remaining-evidence = RESOLVED (a manual resolution was
//!    committed). The stale sidecar is cleared on the spot (best-effort) so
//!    no follow-up `maw ws sync` is ever required.
//! 3. No-sidecar-but-placeholder-blobs-in-HEAD = UNRESOLVED (the bn-28d1
//!    tamper tripwire). This is never auto-cleared and the merge gate keeps
//!    refusing it even under `--force`.
//! 4. COMMITTED marker literals in ordinary tracked content (docs, test
//!    fixtures) stay invisible: marker evidence is only consulted for paths
//!    the sidecar lists (bn-16x2/bn-m6ad), and the placeholder tripwire
//!    matches exact tool-authored byte prefixes only.
//!
//! The dirty-working-copy fallback (bn-lm3i — genuine conflicts with NO
//! sidecar after a dirty-default merge overlap) intentionally stays in
//! `resolve.rs`; it concerns uncommitted state in the merge TARGET, not the
//! recorded conflict metadata this helper arbitrates.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::Result;
use maw_core::merge::materialize::{MAIN_LABEL, OLD_MAIN_LABEL};
use maw_git::GitRepo as _;

/// One-line notice printed by read paths when they clear a stale sidecar.
pub const STALE_CLEAR_NOTICE: &str =
    "Cleared stale conflict metadata after a manual resolution commit.";

/// The verified conflict state of a workspace.
#[derive(Clone, Debug, Default)]
pub struct EffectiveConflictState {
    /// Conflict paths recorded by the surviving (non-stale) sidecar.
    /// Empty when no sidecar exists or when it was found stale and cleared.
    pub recorded_paths: Vec<PathBuf>,
    /// Tool-authored placeholder blobs found in the workspace HEAD tree
    /// (bn-28d1). May be non-empty even when no sidecar exists.
    pub placeholder_paths: Vec<PathBuf>,
    /// Conflicts of a `ws advance` that have no markers, or an advance that
    /// did not finish (bn-k02to). No evidence on disk can settle these; they
    /// stay until the user accepts them (see [`super::advance_conflicts`]).
    pub advance_paths: Vec<PathBuf>,
    /// True when a sidecar existed but every recorded conflict had been
    /// manually resolved and committed (no markers on recorded paths, no
    /// placeholder blobs in HEAD) — the stale sidecar was cleared.
    pub cleared_stale_sidecar: bool,
}

impl EffectiveConflictState {
    /// True when the workspace has any genuine unresolved conflict.
    pub const fn is_conflicted(&self) -> bool {
        !self.recorded_paths.is_empty()
            || !self.placeholder_paths.is_empty()
            || !self.advance_paths.is_empty()
    }

    /// Number of genuine unresolved conflict paths across both evidence
    /// sources, sorted and deduplicated.
    pub fn conflict_count(&self) -> usize {
        self.unresolved_paths().len()
    }

    /// Union of all paths with unresolved conflict evidence (sorted, deduped).
    pub fn unresolved_paths(&self) -> Vec<PathBuf> {
        let mut set: BTreeSet<PathBuf> = self.recorded_paths.iter().cloned().collect();
        set.extend(self.placeholder_paths.iter().cloned());
        set.extend(self.advance_paths.iter().cloned());
        set.into_iter().collect()
    }
}

/// Full inspection: verify the sidecars against reality AND run the HEAD
/// placeholder tripwire even when no sidecar exists.
///
/// Auto-clears a stale sidecar (rule 2 above) as a side effect; callers
/// should surface [`STALE_CLEAR_NOTICE`] when `cleared_stale_sidecar` is set
/// (to stderr on JSON-emitting paths so machine output stays parseable).
///
/// # Errors
///
/// Returns an error when the workspace HEAD tree cannot be read or the
/// marker verification scan fails — callers on informational paths may
/// degrade gracefully; the merge gate propagates (fail closed).
pub fn effective_conflict_state(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
) -> Result<EffectiveConflictState> {
    compute(root, ws_name, ws_path, true)
}

/// Cheap variant for high-fan-out surfaces (`ws list`, `maw status`,
/// `ws diff`, destroy previews): identical sidecar verification + auto-clear,
/// but the HEAD placeholder walk is skipped when no sidecar is recorded —
/// so the common no-sidecar case costs one file-existence check.
///
/// Returns the effective conflict count; on verification errors it falls
/// back to the raw sidecar count (conservative: never hides a recorded
/// conflict because verification failed).
pub fn effective_recorded_conflict_count(root: &Path, ws_name: &str, ws_path: &Path) -> u32 {
    compute(root, ws_name, ws_path, false).map_or_else(
        |_| {
            let unreadable = super::advance_conflicts::read(ws_path).is_err();
            super::resolve::recorded_conflict_count(root, ws_name) + u32::from(unreadable)
        },
        |state| u32::try_from(state.conflict_count()).unwrap_or(u32::MAX),
    )
}

/// The paths behind [`effective_recorded_conflict_count`], at the same cost.
pub fn recorded_conflict_paths(root: &Path, ws_name: &str, ws_path: &Path) -> Vec<PathBuf> {
    compute(root, ws_name, ws_path, false).map_or_else(
        |_| {
            let mut paths = recorded_sidecar_paths(root, ws_name);
            if super::advance_conflicts::read(ws_path).is_err() {
                paths.push(PathBuf::from("."));
            }
            paths
        },
        |state| state.unresolved_paths(),
    )
}

/// Which of the workspace's open conflicts are still in its files. The others were
/// resolved there, and that is not committed. All of them if that cannot be told.
pub fn conflicts_in_files(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    state: &EffectiveConflictState,
) -> Vec<PathBuf> {
    let open = state.unresolved_paths();
    let Ok(files) = Files::open(root, ws_name, ws_path) else {
        return open;
    };
    open.into_iter()
        .filter(|path| state.advance_paths.contains(path) || files.is_open_on_disk(path))
        .collect()
}

/// [`conflicts_in_files`] at the cost of [`recorded_conflict_paths`].
pub fn recorded_conflicts_in_files(root: &Path, ws_name: &str, ws_path: &Path) -> Vec<PathBuf> {
    compute(root, ws_name, ws_path, false).map_or_else(
        |_| recorded_conflict_paths(root, ws_name, ws_path),
        |state| conflicts_in_files(root, ws_name, ws_path, &state),
    )
}

/// If the recorded conflicts are not those of the workspace's commits: how to
/// get out of it (bn-1c0yx).
///
/// A sync, or its undo, writes the record, the files, HEAD and the base epoch
/// one after the other. If maw was killed in between, the record can be the one
/// of the newer main, and its version of main's side is not the one in the file.
pub fn unfinished_sync(root: &Path, ws_name: &str, ws_path: &Path) -> Option<String> {
    let recorded = super::sync::read_rebase_conflicts(root, ws_name)?.rebase_to;
    let base = maw_core::refs::workspace_epoch_ref(ws_name);
    let base = maw_core::refs::read_ref(root, &base).ok().flatten()?;
    let repo = maw_git::GixRepo::open(ws_path).ok()?;
    let is_newer = recorded != base.as_str()
        && repo
            .is_ancestor(base.as_str().parse().ok()?, recorded.parse().ok()?)
            .unwrap_or(false);
    is_newer.then(|| {
        format!(
            "The last sync of workspace '{ws_name}', or its undo, did not finish: the recorded conflicts are not those of its commits. No files were changed.\n  \
             To finish it, first drop what it has written (and any edit since that is not committed):\n    \
             git -C {} restore --source=HEAD --staged --worktree :/\n    \
             maw ws sync {ws_name}\n  \
             Or resolve the files by hand and commit them.",
            super::merge::shell_quote_path(ws_path)
        )
    })
}

/// Read the recorded conflict paths from the structured sidecar, falling
/// back to the legacy sidecar — the same priority the merge gate has always
/// used (bn-m6ad/bn-3oau).
fn recorded_sidecar_paths(root: &Path, ws_name: &str) -> Vec<PathBuf> {
    if let Some(tree) = super::resolve_structured::read_conflict_tree_sidecar(root, ws_name) {
        return tree.conflicts.into_keys().collect();
    }
    if let Some(legacy) = super::sync::read_rebase_conflicts(root, ws_name) {
        let set: BTreeSet<PathBuf> = legacy
            .conflicts
            .into_iter()
            .map(|c| PathBuf::from(c.path))
            .collect();
        return set.into_iter().collect();
    }
    Vec::new()
}

/// Remove only recorded entries that have no remaining marker or placeholder
/// evidence. This prevents one unresolved sibling path from keeping already
/// committed manual resolutions selectable through `ws resolve --keep`.
fn prune_recorded_sidecars(
    root: &Path,
    ws_name: &str,
    surviving: &BTreeSet<PathBuf>,
) -> Result<()> {
    if surviving.is_empty() {
        return super::resolve_structured::clear_conflict_sidecars(root, ws_name);
    }

    if let Some(mut tree) = super::resolve_structured::read_conflict_tree_sidecar(root, ws_name) {
        tree.conflicts.retain(|path, _| surviving.contains(path));
        return super::resolve_structured::write_conflict_tree_sidecar(root, ws_name, &tree);
    }

    if let Some(mut legacy) = super::sync::read_rebase_conflicts(root, ws_name) {
        legacy
            .conflicts
            .retain(|conflict| surviving.contains(Path::new(&conflict.path)));
        return super::sync::rebase::write_rebase_conflicts(root, ws_name, &legacy);
    }
    Ok(())
}

/// Scan the workspace HEAD tree for tool-authored placeholder blobs.
///
/// Returns `Ok(None)` when the workspace HEAD cannot be resolved (missing
/// worktree, detached state mid-surgery) — "could not verify", which callers
/// must treat conservatively. Repo/tree read failures propagate.
fn head_placeholder_paths(root: &Path, ws_path: &Path) -> Result<Option<Vec<PathBuf>>> {
    let Ok(head_oid_str) = super::merge::resolve_workspace_head_oid(ws_path) else {
        return Ok(None);
    };
    let head_oid: maw_git::GitOid = head_oid_str
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid workspace HEAD OID '{head_oid_str}': {e}"))?;
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let commit = repo
        .read_commit(head_oid)
        .map_err(|e| anyhow::anyhow!("read_commit({head_oid}) failed: {e}"))?;
    Ok(Some(super::merge::find_tool_placeholder_blobs(
        &repo,
        commit.tree_oid,
    )?))
}

/// The versions of a workspace's files that tell whether a conflict is open.
struct Files<'a> {
    repo: maw_git::GixRepo,
    ws_name: &'a str,
    ws_path: &'a Path,
    head: maw_git::GitOid,
    /// What the workspace is based on. `None` if that is not known; then every
    /// marker counts.
    base: Option<maw_git::GitOid>,
}

impl<'a> Files<'a> {
    fn open(root: &Path, ws_name: &'a str, ws_path: &'a Path) -> Result<Self> {
        let repo = maw_git::GixRepo::open(ws_path)?;
        let head = repo.rev_parse("HEAD")?;
        let base = maw_core::refs::read_ref(root, &maw_core::refs::workspace_epoch_ref(ws_name))
            .ok()
            .flatten()
            .and_then(|oid| oid.as_str().parse().ok());
        Ok(Self {
            repo,
            ws_name,
            ws_path,
            head,
            base,
        })
    }

    /// Whether the file still has a conflict in it, in HEAD or on disk.
    fn is_open(&self, path: &Path) -> bool {
        self.is_conflict(path, self.committed(self.head, path)) || self.is_open_on_disk(path)
    }

    fn is_open_on_disk(&self, path: &Path) -> bool {
        self.is_conflict(path, self.on_disk(path))
    }

    fn is_conflict(&self, path: &Path, file: Result<Option<Vec<u8>>>) -> bool {
        let base = self
            .base
            .and_then(|base| self.committed(base, path).ok().flatten())
            .unwrap_or_default();
        file.map_or(true, |bytes| {
            bytes.is_some_and(|b| has_conflict(&b, &base, self.ws_name))
        })
    }

    fn committed(&self, commit: maw_git::GitOid, path: &Path) -> Result<Option<Vec<u8>>> {
        let path = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("not UTF-8: {}", path.display()))?;
        let blob = self.repo.read_blob_at_path(commit, path)?;
        Ok(blob.map(|(_mode, _oid, bytes)| bytes))
    }

    fn on_disk(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        use std::io::ErrorKind;
        let path = self.ws_path.join(path);
        let read = path
            .symlink_metadata()
            .and_then(|meta| meta.is_file().then(|| std::fs::read(&path)).transpose());
        match read {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                Ok(None)
            }
            read => Ok(read?),
        }
    }
}

/// Whether `file` has a header that maw wrote, or conflict text that is not its
/// content.
///
/// Text with a marker as maw writes them for `ws_name` never counts as content:
/// nobody can tell it from what a sync wrote. Other conflict text does, such as
/// in a test of a merge tool, if `base`, the version of main, has the very same,
/// from the first marker to the last and as often.
pub fn has_conflict(file: &[u8], base: &[u8], ws_name: &str) -> bool {
    if maw_core::merge::materialize::is_tool_placeholder_blob(file) {
        return true;
    }
    let mut known: HashMap<&[u8], usize> = HashMap::new();
    for text in conflict_texts(base) {
        *known.entry(text).or_default() += 1;
    }
    conflict_texts(file).into_iter().any(|text| {
        let is_known = match known.get_mut(text) {
            Some(left @ 1..) => {
                *left -= 1;
                true
            }
            _ => false,
        };
        !is_known || has_marker_of_maw(text, ws_name)
    })
}

/// Whether one of the lines is a marker as a sync of `ws_name` writes it.
pub fn has_marker_of_maw(text: &[u8], ws_name: &str) -> bool {
    text.split(|b| *b == b'\n').any(|line| {
        let line = line.trim_ascii_end();
        line == b"||||||| base"
            || is_closing_marker_of_maw(line)
            || line.strip_prefix(b"<<<<<<< ").is_some_and(|side| {
                [
                    MAIN_LABEL.as_bytes(),
                    OLD_MAIN_LABEL.as_bytes(),
                    ws_name.as_bytes(),
                ]
                .contains(&side)
            })
    })
}

/// The parts of a file that are, or can be the rest of, a conflict. They do not
/// overlap.
///
/// - `<<<<<<<` up to the `>>>>>>>` after it. If that is missing, up to the next
///   `<<<<<<<` or the end.
/// - Without a `<<<<<<<` before: everything up to a base or closing marker as maw
///   writes them. Others can be something else (`>>>>>>>` is also a quoted mail,
///   `=======` a heading).
fn conflict_texts(file: &[u8]) -> Vec<&[u8]> {
    let mut texts = Vec::new();
    // Where the text that is not in `texts` begins, and whether with `<<<<<<<`.
    let (mut start, mut is_open) = (0, false);
    let mut end = 0;
    for line in file.split_inclusive(|b| *b == b'\n') {
        let line_start = end;
        end += line.len();
        let line = line.trim_ascii_end();
        if line.starts_with(b"<<<<<<<") {
            if is_open {
                texts.push(&file[start..line_start]);
            }
            (start, is_open) = (line_start, true);
        } else if (is_open && line.starts_with(b">>>>>>>"))
            || (!is_open && (line == b"||||||| base" || is_closing_marker_of_maw(line)))
        {
            texts.push(&file[start..end]);
            (start, is_open) = (end, false);
        }
    }
    if is_open {
        texts.push(&file[start..]);
    }
    texts
}

fn is_closing_marker_of_maw(line: &[u8]) -> bool {
    // `epoch`: before 1.0.0-pre.27.
    line == b">>>>>>> epoch"
        || line.strip_prefix(b">>>>>>> ").is_some_and(|side| {
            side == MAIN_LABEL.as_bytes() || side.ends_with(b" (workspace changes)")
        })
}

fn compute(
    root: &Path,
    ws_name: &str,
    ws_path: &Path,
    scan_head_without_sidecar: bool,
) -> Result<EffectiveConflictState> {
    let recorded = recorded_sidecar_paths(root, ws_name);
    let has_sidecar = !recorded.is_empty();

    // Worktree gone → nothing can be verified. Report the raw sidecar state
    // (conservative) with no placeholder info and no clearing.
    if !ws_path.exists() {
        return Ok(EffectiveConflictState {
            recorded_paths: recorded,
            ..EffectiveConflictState::default()
        });
    }

    // HEAD placeholder tripwire. Skipped on the cheap path when there is no
    // sidecar — the merge gate (full path) still runs it unconditionally.
    let head_scan: Option<Vec<PathBuf>> = if has_sidecar || scan_head_without_sidecar {
        head_placeholder_paths(root, ws_path)?
    } else {
        Some(Vec::new())
    };

    let mut state = EffectiveConflictState {
        advance_paths: super::advance_conflicts::read(ws_path)?
            .map(|r| r.paths())
            .unwrap_or_default(),
        recorded_paths: recorded,
        placeholder_paths: head_scan.clone().unwrap_or_default(),
        cleared_stale_sidecar: false,
    };

    if !has_sidecar {
        return Ok(state);
    }

    // Verify the sidecar against reality: do the recorded paths still carry
    // operation-introduced conflict markers (committed or dirty)?
    let tracked: BTreeSet<PathBuf> = state.recorded_paths.iter().cloned().collect();

    // A failed HEAD scan means we cannot distinguish a committed placeholder
    // from a committed manual resolution. Fail closed and retain every entry.
    if head_scan.is_some() {
        let files = Files::open(root, ws_name, ws_path)?;
        let surviving: BTreeSet<PathBuf> = tracked
            .iter()
            .filter(|path| files.is_open(path))
            .cloned()
            .collect();

        if surviving.len() < tracked.len() {
            // Best-effort persistence: read paths still return the verified
            // state when metadata is read-only, and a later reader retries.
            let _ = prune_recorded_sidecars(root, ws_name, &surviving);
            state.recorded_paths = surviving.into_iter().collect();
            if state.recorded_paths.is_empty() {
                state.cleared_stale_sidecar = true;
            }
        }
    }

    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::{conflict_texts, has_conflict};

    /// What a sync writes for one conflict, without the header.
    const BLOCK: &str = "<<<<<<< epoch (current)\none\n||||||| base\n5\n=======\nside\n>>>>>>> side (workspace changes)\n";

    fn check(file: &str, base: &str) -> bool {
        has_conflict(file.as_bytes(), base.as_bytes(), "side")
    }

    #[test]
    fn a_header_of_maw_is_a_conflict() {
        for header in [
            "# structured conflict at a\n",
            "// BINARY CONFLICT at a b\n",
            "# add/add conflict at a\n",
            "# modify/delete conflict at a\n",
        ] {
            assert!(check(header, ""), "{header}");
            assert!(check(header, header), "{header}");
        }
    }

    /// Only what the base has, all of it and as often, is content of the file.
    #[test]
    fn conflict_text_that_the_base_does_not_have_is_a_conflict() {
        let own = "<<<<<<< a\n1\n=======\n2\n>>>>>>> b\n";
        assert!(!check("a <<<<<<< b\nTitle\n=======\n", ""));
        assert!(!check("", BLOCK));
        assert!(check(own, ""));
        assert!(!check(own, own));
        assert!(!check(&format!("x\n{own}y\n"), &format!("y\n{own}x\n")));
        assert!(check(&format!("{own}{own}"), own), "once more");
        assert!(!check(&format!("{own}{own}"), &format!("{own}{own}")));
        assert!(check(&own.replace("=======\n", ""), own), "a part of it");
        assert!(!check(own, &format!("{BLOCK}{own}")));
    }

    /// Nothing in the base hides what a sync wrote: not the same markers, and
    /// not the very same conflict.
    #[test]
    fn what_a_sync_writes_never_passes_as_content() {
        let of_a_deleted_file = BLOCK.replace("epoch (current)", "side");
        for block in [BLOCK, &of_a_deleted_file] {
            let lines: Vec<&str> = block.split_inclusive('\n').collect();
            // Every rest of the conflict that has a marker of its own.
            for from in 0..lines.len() {
                for to in from + 1..=lines.len() {
                    let rest = lines[from..to].concat();
                    let has_marker = [0, 2, 6].iter().any(|m| (from..to).contains(m));
                    let file = format!("1\n{rest}9\n");
                    for base in ["", block, &rest, &file, &format!("{file}{file}")] {
                        assert_eq!(check(&file, base), has_marker, "{file}\n---\n{base}");
                    }
                }
            }
        }
    }

    #[test]
    fn what_only_looks_like_the_end_of_a_conflict_is_none() {
        for line in [">>>>>>> quoted mail", ">>>>>>>", "||||||| x", "======="] {
            assert!(!check(&format!("a\n{line}\nb\n"), ""), "{line}");
        }
        for line in [">>>>>>> epoch", ">>>>>>> w (workspace changes)\r"] {
            assert!(check(&format!("a\n{line}\nb\n"), ""), "{line}");
        }
    }

    /// Any order takes time in proportion to the size: with one comparison for
    /// each pair of markers this would take minutes.
    #[test]
    fn many_markers_are_no_problem() {
        let line = |n: usize| format!("<<<<<<< fixture-{n:06}\n");
        let base: String = (0..200_000).map(line).collect();
        let reversed: String = (0..200_000).rev().map(line).collect();
        assert_eq!(conflict_texts(base.as_bytes()).len(), 200_000);
        assert!(!check(&reversed, &base));
        assert!(check(&(reversed + &line(0)), &base));
    }
}
