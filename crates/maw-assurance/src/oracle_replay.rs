//! **Replay oracle** (bn-1f3ga): replaying a workspace onto a newer epoch
//! changes only what one side changed.
//!
//! maw put old file versions back when it rebased a workspace that had merged
//! main, had taken an edit back, or had only changed a file's mode. Every ref
//! was correct and every blob reachable, so no other oracle saw it: the loss
//! is in WHICH content the replayed tip has at a path.
//!
//! The rule needs no knowledge of how maw merges. Let `base` be the newest
//! commit the old tip and the new epoch have in common. For every path:
//!
//! - the workspace has it as `base` has it: the new tip has the epoch's;
//! - the epoch has it as `base` has it: the new tip has the workspace's.
//!
//! "As" compares mode and blob, and an absent path counts as a value.
//!
//! If both sides changed a regular file, the new tip has what `git merge-file`
//! makes of the two, with the mode of the side that changed it, or a whole
//! conflict: a plain file that names both blobs and holds both contents. (Where `git` sees a conflict and maw merges, every line
//! both sides added or removed must be there or gone.)
//!
//! The same holds, at the new name, for a file the workspace renamed while the
//! epoch changed it under its old name. Renames are those `git` detects, between
//! the two trees or in any commit of the workspace. It is also right if the
//! epoch's version is still at the old name and the workspace's at the new one.
//!
//! If one side changed a file and the other deleted it (and the workspace did
//! not rename it), the new tip has a whole conflict.
//!
//! maw replays the original commits of a workspace again if one of the replayed
//! ones has a conflict (bn-1c0yx). So [`ReplayFaithfulness`] also takes a result
//! that is right for the commit the old tip was itself replayed from. It remembers
//! that one, and does not ask maw.
//!
//! Not judged: a path under (or over) a path both sides disagree on (a file
//! against a directory), and a path both sides changed where something else
//! than a regular file is involved.
//!
//! All data comes from `git`, never from maw. Paths are bytes: two names that
//! are not valid UTF-8 are two paths.
#![allow(clippy::doc_markdown)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A path as git stores it.
type PathBytes = Vec<u8>;
/// Path -> `"<mode> <blob>"`.
type Tree = BTreeMap<PathBytes, String>;

/// A path whose content after a replay is neither side's rightful version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayViolation {
    /// The replayed workspace.
    pub workspace: String,
    /// The wrong path (bytes outside ASCII are escaped).
    pub path: String,
    /// Whose version was expected there (`"epoch"`, `"workspace"` or `"merged"`).
    pub expected_side: &'static str,
    /// Expected, found, and the commits involved.
    pub detail: String,
}

impl fmt::Display for ReplayViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ReplayFaithfulness (bn-1f3ga): workspace '{}' does not have the {} version of '{}' \
             after a replay ({})",
            self.workspace, self.expected_side, self.path, self.detail
        )
    }
}

/// Judges the workspaces an op replayed.
#[derive(Debug, Default)]
pub struct ReplayFaithfulness {
    heads: BTreeMap<String, String>,
    /// Replayed tip -> the tip that somebody made.
    made_from: BTreeMap<String, String>,
    replays_judged: u64,
}

impl ReplayFaithfulness {
    /// A fresh oracle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many replays were judged (liveness evidence).
    #[must_use]
    pub const fn replays_judged(&self) -> u64 {
        self.replays_judged
    }

    /// Record the HEAD of every workspace. Call before each op.
    ///
    /// # Errors
    /// When `git` cannot list the worktrees.
    pub fn before(&mut self, root: &Path) -> Result<(), String> {
        self.heads = heads(root)?;
        Ok(())
    }

    /// Judge every workspace whose HEAD the op moved by a replay: the new
    /// HEAD contains the current epoch and not the old HEAD.
    ///
    /// # Errors
    /// When `git` fails: the step is unjudged, not passed.
    pub fn after(&mut self, root: &Path) -> Result<Vec<ReplayViolation>, String> {
        let mut out = Vec::new();
        let Ok(epoch) = git(
            root,
            &["rev-parse", "--verify", "refs/manifold/epoch/current"],
        ) else {
            return Ok(out);
        };
        for (ws, new) in heads(root)? {
            let Some(old) = self.heads.get(&ws) else {
                continue;
            };
            if *old == new
                || is_ancestor(root, old, &new)?
                || !is_ancestor(root, &epoch, &new)?
                || is_ancestor(root, &epoch, old)?
            {
                continue;
            }
            self.replays_judged += 1;
            let original = self.made_from.get(old).unwrap_or(old).clone();
            let found = check_replay(root, &ws, old, &new, &epoch)?;
            if !found.is_empty()
                && (original == *old
                    || !check_replay(root, &ws, &original, &new, &epoch)?.is_empty())
            {
                out.extend(found);
            }
            self.made_from.insert(new, original);
        }
        Ok(out)
    }
}

/// Judge one replay: `old` is the workspace's tip before it, `new` after it.
///
/// # Errors
/// When `git` fails or the two sides have no commit in common.
#[expect(
    clippy::too_many_lines,
    reason = "one verdict per path, over shared trees and renames"
)]
pub fn check_replay(
    root: &Path,
    workspace: &str,
    old: &str,
    new: &str,
    epoch: &str,
) -> Result<Vec<ReplayViolation>, String> {
    let base_oid = git(root, &["merge-base", old, epoch])?;
    let base = tree(root, &base_oid)?;
    let ws = tree(root, old)?;
    let main = tree(root, epoch)?;
    let after = tree(root, new)?;

    let paths: BTreeSet<&PathBytes> = base
        .keys()
        .chain(ws.keys())
        .chain(main.keys())
        .chain(after.keys())
        .collect();
    let ws_changed = changed(&paths, &base, &ws);
    let main_changed = changed(&paths, &base, &main);
    // New name -> old names of the files the workspace renamed and the epoch
    // changed (and kept) under the old name: between the two trees, and on the
    // way there.
    let followed =
        |from: &PathBytes| main_changed.contains(from.as_slice()) && main.contains_key(from);
    let direct: BTreeMap<PathBytes, PathBytes> = renames(root, &base_oid, old)?
        .into_iter()
        .filter(|(from, _)| followed(from))
        .map(|(from, to)| (to, from))
        .collect();
    let mut origins = renames_in_history(root, &base_oid, old)?;
    for from in origins.values_mut() {
        from.retain(followed);
    }

    // Did the epoch's change of `from` arrive at `to`?
    let arrived = |from: &PathBytes, to: &[u8]| -> Result<bool, String> {
        let sides = [base.get(from), ws.get(to), main.get(from)];
        Ok(sides.iter().all(Option::is_some)
            && check_both_changed(root, sides, after.get(to))?.is_none())
    };
    // Did it arrive where the workspace's commits moved `from`?
    let arrived_somewhere = |from: &[u8]| -> Result<bool, String> {
        for (to, names) in &origins {
            for name in names.iter().filter(|name| name.as_slice() == from) {
                if arrived(name, to)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };

    let violation = |path: &[u8], side: &'static str, detail: &str| ReplayViolation {
        workspace: workspace.to_owned(),
        path: path.escape_ascii().to_string(),
        expected_side: side,
        detail: format!("{detail}; base {base_oid}, old tip {old}, epoch {epoch}, new tip {new}"),
    };
    let mut out = Vec::new();
    for path in &paths {
        let path = path.as_slice();
        let (side, expected) = match (ws_changed.contains(path), main_changed.contains(path)) {
            (true, true) => {
                if nested_with_other_side(path, &ws_changed, &main_changed)
                    || direct.values().any(|from| from == path)
                {
                    continue;
                }
                let sides = [base.get(path), ws.get(path), main.get(path)];
                if let Some(detail) = check_both_changed(root, sides, after.get(path))?
                    && (ws.contains_key(path) || !arrived_somewhere(path)?)
                {
                    out.push(violation(path, "merged", &detail));
                }
                continue;
            }
            (false, _) => ("epoch", main.get(path)),
            (true, false) => ("workspace", ws.get(path)),
        };
        if nested_with_other_side(path, &ws_changed, &main_changed) {
            continue;
        }
        if after.get(path) == expected {
            // Not followed by the epoch's change: that must be at the old name.
            if side == "workspace"
                && let Some(from) = direct.get(path)
                && after.get(from) != main.get(from)
                && !is_whole_conflict(
                    root,
                    [base.get(from), ws.get(from), main.get(from)],
                    after.get(from),
                )?
            {
                let sides = [base.get(from), ws.get(path), main.get(from)];
                if let Some(detail) = check_both_changed(root, sides, after.get(path))?
                    && !arrived_somewhere(from)?
                {
                    out.push(violation(path, "merged", &detail));
                }
            }
            continue;
        }
        if side == "workspace" {
            let mut right = false;
            let names = origins.get(path).into_iter().flatten();
            for from in direct.get(path).into_iter().chain(names) {
                right |= arrived(from, path)?;
            }
            if right {
                continue;
            }
        }
        {
            let detail = format!(
                "expected {}, found {}",
                show(expected),
                show(after.get(path))
            );
            out.push(violation(path, side, &detail));
        }
    }
    Ok(out)
}

fn show(entry: Option<&String>) -> &str {
    entry.map_or("absent", String::as_str)
}

/// Judge a file both sides changed: `[base, workspace, epoch]` and what the
/// replay made of them. Returns what is wrong.
fn check_both_changed(
    root: &Path,
    sides: [Option<&String>; 3],
    after: Option<&String>,
) -> Result<Option<String>, String> {
    // Both agree, or one of them changed nothing.
    let [base, ws, main] = sides;
    let settled = if ws == main || main == base {
        Some(ws)
    } else if ws == base {
        Some(main)
    } else {
        None
    };
    if let Some(expected) = settled {
        return Ok((after != expected)
            .then(|| format!("expected {}, found {}", show(expected), show(after))));
    }
    let regular = |e: Option<&String>| {
        let (mode, oid) = e?.split_once(' ')?;
        mode.starts_with("100")
            .then(|| (mode.to_owned(), oid.to_owned()))
    };
    if is_whole_conflict(root, sides, after)? {
        return Ok(None);
    }
    if ws.is_none() || main.is_none() {
        let plain = regular(base).is_some() && regular(ws.or(main)).is_some();
        return Ok(plain.then(|| {
            format!(
                "expected a conflict of {} and {}, found {}",
                show(ws),
                show(main),
                show(after)
            )
        }));
    }
    let (Some(base), Some(ws), Some(main)) = (regular(base), regular(ws), regular(main)) else {
        return Ok(None);
    };
    let mode = if ws.0 == base.0 { &main.0 } else { &ws.0 };
    let content = if ws.1 == base.1 || ws.1 == main.1 {
        main.1
    } else if main.1 == base.1 {
        ws.1
    } else {
        let args = [
            "merge-file",
            "-p",
            "-q",
            "--object-id",
            &ws.1,
            &base.1,
            &main.1,
        ];
        let out = run_git(root, &args)?;
        let blob = |oid: &str| git_bytes(root, &["cat-file", "blob", oid]);
        let found = regular(after).map(|(_, oid)| blob(&oid)).transpose()?;
        let right = match &found {
            None => false,
            Some(found) if out.status.success() => *found == out.stdout,
            Some(found) => is_line_merge(
                [&blob(&base.1)?, &blob(&ws.1)?, &blob(&main.1)?],
                found,
                None,
            ),
        };
        if !right {
            return Ok(Some(format!(
                "expected the merge of {} and {} or a conflict, found {}",
                ws.1,
                main.1,
                show(after)
            )));
        }
        regular(after).map(|(_, oid)| oid).unwrap_or_default()
    };
    let expected = format!("{mode} {content}");
    Ok((after != Some(&expected)).then(|| format!("expected {expected}, found {}", show(after))))
}

fn lines(text: &[u8]) -> Vec<&[u8]> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    text.split(|b| *b == b'\n').collect()
}

/// Is `found` a merge, line by line, of what the workspace and the epoch made
/// of `base` (`sides`: base, workspace, epoch)? Needed where `git` reports a
/// conflict and maw merges (edits of lines next to each other), and for a
/// conflict read as one side has it (`of`: 1 workspace, 2 epoch).
///
/// Every line must be there as often as both edits together make it; for one
/// side of a conflict, as often as that or as in the side itself. The lines
/// must be in the order the sides have them. (Lines that occur more than once
/// have no order here.)
fn is_line_merge(sides: [&[u8]; 3], found: &[u8], of: Option<usize>) -> bool {
    let sides = sides.map(lines);
    let found = lines(found);
    let count = |text: &[&[u8]]| {
        let mut counts: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
        for line in text {
            *counts.entry(line.to_vec()).or_default() += 1;
        }
        counts
    };
    let n = |counts: &BTreeMap<Vec<u8>, i64>, line: &[u8]| counts.get(line).copied().unwrap_or(0);
    let counts = [&sides[0], &sides[1], &sides[2]].map(|side| count(side));
    let in_found = count(&found);

    let all: BTreeSet<&Vec<u8>> = counts
        .iter()
        .chain([&in_found])
        .flat_map(BTreeMap::keys)
        .collect();
    let counts_right = all.into_iter().all(|line| {
        let [base, ws, main] = [0, 1, 2].map(|i| n(&counts[i], line));
        let got = n(&in_found, line);
        let both = ws + main - base;
        let own = of.map_or(both, |i| n(&counts[i], line));
        (both.min(own)..=both.max(own)).contains(&got) || (ws == main && got == ws)
    });

    let only = |text: &[&[u8]], keep: &dyn Fn(&[u8]) -> bool| -> Vec<Vec<u8>> {
        let kept = text.iter().filter(|line| keep(line));
        kept.map(|line| line.to_vec()).collect()
    };
    let once = |line: &[u8]| n(&in_found, line) == 1;
    // What a side added is in the order that side has it.
    let added_in_order = [(1, 2), (2, 1)].into_iter().all(|(side, other)| {
        let keep = |line: &[u8]| {
            once(line)
                && n(&counts[side], line) == 1
                && n(&counts[other], line) == 0
                && n(&counts[0], line) == 0
        };
        only(&found, &keep) == only(&sides[side], &keep)
    });
    // So is what both have, unless one of them moved it.
    let common = |line: &[u8]| once(line) && n(&counts[1], line) == 1 && n(&counts[2], line) == 1;
    let [ws, main] = [1, 2].map(|i| only(&sides[i], &common));
    counts_right && added_in_order && (ws != main || only(&found, &common) == ws)
}

/// Is `after` a conflict of maw with both sides in it (`sides`: base,
/// workspace, epoch)? A regular file that names the blob of each side, and has
/// their content between markers, or for a deletion the content of the other
/// side. A marker alone proves nothing.
fn is_whole_conflict(
    root: &Path,
    sides: [Option<&String>; 3],
    after: Option<&String>,
) -> Result<bool, String> {
    // maw writes every conflict as a plain file.
    let Some(oid) = after.and_then(|e| e.strip_prefix("100644 ")) else {
        return Ok(false);
    };
    let after = git_bytes(root, &["cat-file", "blob", oid])?;
    let Some(at) = after.windows(2).position(|w| w == b"\n\n") else {
        return Ok(false);
    };
    let (header, body) = (&after[..at], &after[at + 2..]);
    let header = String::from_utf8_lossy(header).into_owned();
    let mut oids = [None; 3];
    for (oid, side) in oids.iter_mut().zip(sides) {
        *oid = side.and_then(|e| e.split_once(' ')).map(|(_, oid)| oid);
    }
    if oids[1..].iter().flatten().any(|oid| !header.contains(oid)) {
        return Ok(false);
    }
    let mut blobs: [Vec<u8>; 3] = Default::default();
    for (blob, oid) in blobs.iter_mut().zip(oids) {
        if let Some(oid) = oid {
            *blob = git_bytes(root, &["cat-file", "blob", oid])?;
        }
    }
    let [base, ws, main] = &blobs;

    let marked = lines(body);
    let has = |marker: &[u8]| marked.iter().any(|line| line.starts_with(marker));
    if !(has(b"<<<<<<< ") && has(b"=======") && has(b">>>>>>> ")) {
        return Ok(false);
    }
    let contains = |blob: &[u8]| blob.is_empty() || body.windows(blob.len()).any(|w| w == blob);
    if oids[1].is_none() || oids[2].is_none() {
        return Ok(contains(ws) && contains(main));
    }
    let is_text = |blob: &Vec<u8>| !blob.contains(&0) && std::str::from_utf8(blob).is_ok();
    if !blobs.iter().all(is_text) {
        // Not inlined but for the epoch's bytes; the header names the rest.
        return Ok(contains(main));
    }
    let is_marker = |line: &&[u8]| line.starts_with(b"<<<<<<< ") || line.starts_with(b">>>>>>> ");
    if blobs.iter().any(|blob| lines(blob).iter().any(is_marker)) {
        // A side is itself an unresolved conflict: the markers cannot be told
        // apart, so this cannot be confirmed. Fail closed.
        return Ok(false);
    }
    let Some((as_epoch, as_ws)) = conflict_sides(&marked) else {
        return Ok(false);
    };
    Ok(is_line_merge([base, ws, main], &as_epoch, Some(2))
        && is_line_merge([base, ws, main], &as_ws, Some(1)))
}

/// A file with diff3 markers as each side has it: the first side's text, and
/// the last side's. `None` if the markers do not nest right.
fn conflict_sides(marked: &[&[u8]]) -> Option<(Vec<u8>, Vec<u8>)> {
    #[derive(PartialEq)]
    enum In {
        Common,
        First,
        Base,
        Last,
    }
    let mut at = In::Common;
    let (mut first, mut last): (Vec<&[u8]>, Vec<&[u8]>) = (Vec::new(), Vec::new());
    for &line in marked {
        if line.starts_with(b"<<<<<<< ") {
            (at == In::Common).then_some(())?;
            at = In::First;
        } else if line.starts_with(b"||||||| ") && at == In::First {
            at = In::Base;
        } else if line == b"=======" && at == In::Base {
            at = In::Last;
        } else if line.starts_with(b">>>>>>> ") {
            (at == In::Last).then_some(())?;
            at = In::Common;
        } else {
            if matches!(at, In::Common | In::First) {
                first.push(line);
            }
            if matches!(at, In::Common | In::Last) {
                last.push(line);
            }
        }
    }
    (at == In::Common).then(|| (first.join(&b'\n'), last.join(&b'\n')))
}

fn changed<'a>(paths: &BTreeSet<&'a PathBytes>, from: &Tree, to: &Tree) -> BTreeSet<&'a [u8]> {
    paths
        .iter()
        .filter(|p| from.get(p.as_slice()) != to.get(p.as_slice()))
        .map(|p| p.as_slice())
        .collect()
}

/// `(from, to)` of every file renamed between two commits.
fn renames(root: &Path, from: &str, to: &str) -> Result<Vec<(PathBytes, PathBytes)>, String> {
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "-M50%",
        "--diff-filter=R",
        "--name-status",
        from,
        to,
    ];
    let out = git_bytes(root, &args)?;
    let mut fields = out.split(|b| *b == 0);
    let mut pairs = Vec::new();
    // "R<score>", from, to; the output ends with a NUL.
    while let (Some(_), Some(from), Some(to)) = (fields.next(), fields.next(), fields.next()) {
        pairs.push((from.to_vec(), to.to_vec()));
    }
    Ok(pairs)
}

/// `true` if one side changed `path` and the other a path that needs a
/// directory where `path` needs a file, or the reverse.
fn nested_with_other_side(path: &[u8], a: &BTreeSet<&[u8]>, b: &BTreeSet<&[u8]>) -> bool {
    let clash = |set: &BTreeSet<&[u8]>| set.iter().any(|q| is_under(q, path) || is_under(path, q));
    (a.contains(path) && clash(b)) || (b.contains(path) && clash(a))
}

/// New name -> every name the file had before, following the renames of each
/// commit in `from..to`.
fn renames_in_history(
    root: &Path,
    from: &str,
    to: &str,
) -> Result<BTreeMap<PathBytes, BTreeSet<PathBytes>>, String> {
    let mut origins: BTreeMap<PathBytes, BTreeSet<PathBytes>> = BTreeMap::new();
    let range = format!("{from}..{to}");
    let args = [
        "rev-list",
        "--reverse",
        "--topo-order",
        "--no-merges",
        &range,
    ];
    for commit in git(root, &args)?.lines() {
        for (old, new) in renames(root, &format!("{commit}^"), commit)? {
            let mut names = origins.get(&old).cloned().unwrap_or_default();
            names.insert(old);
            origins.entry(new).or_default().extend(names);
        }
    }
    Ok(origins)
}

fn is_under(path: &[u8], dir: &[u8]) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with(b"/"))
}

/// Worktree directory name -> HEAD, for every linked worktree on disk.
fn heads(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let list = git(root, &["worktree", "list", "--porcelain"])?;
    let mut out = BTreeMap::new();
    let mut dir: Option<PathBuf> = None;
    for line in list.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            dir = Some(PathBuf::from(path));
        } else if let Some(oid) = line.strip_prefix("HEAD ")
            && let Some(d) = dir.take()
            && d.is_dir()
            && let Some(name) = d.file_name()
        {
            out.insert(name.to_string_lossy().into_owned(), oid.to_owned());
        }
    }
    Ok(out)
}

fn tree(root: &Path, commit: &str) -> Result<Tree, String> {
    let out = git_bytes(root, &["ls-tree", "-r", "-z", commit])?;
    out.split(|b| *b == 0)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let tab = line.iter().position(|b| *b == b'\t');
            let parsed = tab.and_then(|at| {
                let mut fields = std::str::from_utf8(&line[..at]).ok()?.split(' ');
                let (mode, _, oid) = (fields.next()?, fields.next()?, fields.next()?);
                Some((line[at + 1..].to_vec(), format!("{mode} {oid}")))
            });
            parsed.ok_or_else(|| format!("git ls-tree {commit}: {}", line.escape_ascii()))
        })
        .collect()
}

fn is_ancestor(root: &Path, a: &str, b: &str) -> Result<bool, String> {
    let status = Command::new("git")
        .args(["merge-base", "--is-ancestor", a, b])
        .current_dir(root)
        .status()
        .map_err(|e| format!("git merge-base: {e}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => Err(format!("git merge-base --is-ancestor {a} {b}: {other:?}")),
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_bytes(root, args)?;
    let text = String::from_utf8(out).map_err(|e| format!("git {args:?}: {e}"))?;
    Ok(text.trim_end_matches('\n').to_owned())
}

fn git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = run_git(root, args)?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn run_git(root: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| format!("git {args:?}: {e}"))
}
