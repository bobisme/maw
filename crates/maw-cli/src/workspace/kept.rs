//! Kept dir<->file conflicts as the CLI shows and gates them (bn-k8848).
//!
//! A checkout that keeps a user's directory where the merged tree has a file
//! (or a user's file where it has a directory) records the path in the
//! worktree's git dir and marks the merged index entries skip-worktree (see
//! `maw_git::KeptConflict`). This module lists those conflicts with commands
//! that work as printed, and refuses a merge of a workspace whose change set
//! touches a kept path: that change would be the user's entry read as a
//! deletion (or a replacement) of the merged one, made without the user ever
//! seeing the merged entry.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use maw_git::{GitRepo as _, KeptConflict, KeptKind};

use super::merge::shell_quote_path;

/// The kept conflicts in force in the worktree at `ws_path` (the record and
/// the index brought in line with the disk first). Errors are returned: a
/// caller that gates on them must fail closed.
pub fn current(ws_path: &Path) -> Result<Vec<KeptConflict>> {
    let repo = maw_git::GixRepo::open(ws_path)
        .with_context(|| format!("cannot open the worktree at {}", ws_path.display()))?;
    repo.kept_conflicts()
        .with_context(|| format!("cannot read the kept conflicts of {}", ws_path.display()))
}

/// [`current`] for display: an error is shown as a warning and yields none.
pub fn current_for_display(ws_path: &Path) -> Vec<KeptConflict> {
    match current(ws_path) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("{e:#}");
            Vec::new()
        }
    }
}

/// The merged side's kind, as words.
const fn merged_word(kind: KeptKind) -> &'static str {
    match kind {
        KeptKind::Directory => "file",
        KeptKind::File => "directory",
    }
}

/// The user's side's kind, as words.
const fn yours_word(kind: KeptKind) -> &'static str {
    match kind {
        KeptKind::Directory => "directory",
        KeptKind::File => "file",
    }
}

/// One-line description of a kept conflict.
pub fn describe(c: &KeptConflict) -> String {
    format!(
        "{}: merged {} not written; your {} was kept (directory_change)",
        c.path.display(),
        merged_word(c.kind),
        yours_word(c.kind)
    )
}

/// The resolution commands for `c`, each working as printed (paths quoted).
pub fn commands(ws_path: &Path, ws_name: &str, c: &KeptConflict) -> Vec<(String, String)> {
    let ws_quoted = shell_quote_path(ws_path);
    let quoted = shell_quote_path(&c.path);
    let abs = shell_quote_path(&ws_path.join(&c.path));
    let oid = c.merged_in;
    // `--ignore-skip-worktree-bits`: the merged entry carries git's
    // skip-worktree bit while it is kept; without the flag git refuses the
    // path ("did not match any file(s) known to git").
    let restore = format!(
        "git --literal-pathspecs -C {ws_quoted} restore --ignore-skip-worktree-bits --source={oid} --worktree -- {quoted}"
    );
    let mut out = Vec::new();
    match c.kind {
        KeptKind::Directory => {
            let spec = shell_quote_path(Path::new(&format!("{oid}:{}", c.path.display())));
            out.push((
                "print the merged file".to_owned(),
                format!("git -C {ws_quoted} show {spec}"),
            ));
            out.push((
                "take the merged file (move your directory aside first; refuses while it is there)"
                    .to_owned(),
                format!("test ! -e {abs} && test ! -L {abs} && {restore}"),
            ));
        }
        KeptKind::File => {
            out.push((
                "list the merged files".to_owned(),
                format!("git --literal-pathspecs -C {ws_quoted} ls-tree -r --name-only {oid} -- {quoted}"),
            ));
            out.push((
                "take the merged directory (move your file aside first; refuses while it is there)"
                    .to_owned(),
                format!("mkdir -- {abs} && {restore}"),
            ));
        }
    }
    out.push((
        format!(
            "keep yours instead: the next merge of '{ws_name}' then DELETES the merged {}",
            merged_word(c.kind)
        ),
        format!("maw ws resolve {ws_name} --accept-current -- {quoted}"),
    ));
    out
}

/// Whether `path` is `kept` or lies under it.
fn at_or_under(path: &Path, kept: &Path) -> bool {
    path == kept || path.starts_with(kept)
}

/// The changes the workspace at `ws_path` would carry into a merge (its
/// committed changes since `base`, and its uncommitted ones) at or under each
/// kept path. A kept path the epoch `base` no longer has the merged side of
/// (it deleted the file, say) is moot and skipped.
fn touched(
    ws_path: &Path,
    base: &str,
    conflicts: &[KeptConflict],
) -> Result<Vec<(KeptConflict, Vec<PathBuf>)>> {
    let repo = maw_git::GixRepo::open(ws_path)
        .with_context(|| format!("cannot open the worktree at {}", ws_path.display()))?;
    let base_oid = repo
        .rev_parse(base)
        .with_context(|| format!("cannot resolve the workspace base '{base}'"))?;
    let dirty: Vec<PathBuf> = repo
        .status_head_to_worktree()
        .context("cannot read the workspace status")?
        .into_iter()
        .map(|e| PathBuf::from(e.path))
        .collect();
    let mut out = Vec::new();
    for c in conflicts {
        let Some(rel) = c.path.to_str() else {
            out.push((c.clone(), vec![c.path.clone()]));
            continue;
        };
        let in_base = repo
            .find_entry_at_path(base_oid, rel)
            .with_context(|| format!("cannot read '{rel}' at the workspace base"))?;
        let still = match c.kind {
            KeptKind::Directory => {
                matches!(in_base, Some((mode, _)) if mode != maw_git::EntryMode::Tree)
            }
            KeptKind::File => matches!(in_base, Some((maw_git::EntryMode::Tree, _))),
        };
        if !still {
            continue;
        }
        let committed = git_diff_names(ws_path, base, &c.path)?;
        let mut paths: Vec<PathBuf> = committed;
        paths.extend(dirty.iter().filter(|p| at_or_under(p, &c.path)).cloned());
        paths.sort();
        paths.dedup();
        if !paths.is_empty() {
            out.push((c.clone(), paths));
        }
    }
    Ok(out)
}

/// `git diff --name-only <base> HEAD` limited to `path` (literally).
fn git_diff_names(ws_path: &Path, base: &str, path: &Path) -> Result<Vec<PathBuf>> {
    let spec = format!(":(literal){}", path.display());
    let out = std::process::Command::new("git")
        .current_dir(ws_path)
        .args([
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            base,
            "HEAD",
            "--",
            &spec,
        ])
        .output()
        .context("cannot run git diff")?;
    if !out.status.success() {
        anyhow::bail!(
            "git diff {base} HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| PathBuf::from(String::from_utf8_lossy(f).into_owned()))
        .collect())
}

/// Refuse a merge of workspace `ws_name` whose change set touches one of its
/// kept paths (bn-k8848). Such a change is the user's entry read as a
/// deletion or replacement of a merged entry they never had on disk: merging
/// it would drop committed work from the target silently. A merge whose
/// change set leaves every kept path alone goes ahead, and the merged entry
/// stays exactly as committed (the change set has nothing at that path).
/// Not bypassable by `--force`; `--accept-current` is the explicit way.
pub fn refuse_merge_touching_kept(root: &Path, ws_name: &str, ws_path: &Path) -> Result<()> {
    let conflicts = current(ws_path)?;
    if conflicts.is_empty() {
        return Ok(());
    }
    let ws_epoch = maw_core::refs::workspace_epoch_ref(ws_name);
    let base = if matches!(maw_core::refs::read_ref(root, &ws_epoch), Ok(Some(_))) {
        ws_epoch
    } else {
        maw_core::refs::EPOCH_CURRENT.to_owned()
    };
    let hits = touched(ws_path, &base, &conflicts)?;
    if hits.is_empty() {
        return Ok(());
    }
    let mut msg = format!(
        "Workspace '{ws_name}' changes {} path(s) where a checkout kept your entry in place of \
         the merged one (a directory_change conflict).\n  \
         Merging would read your entry as a deletion or replacement of committed work you \
         never had on disk, so the merge is refused. Nothing was changed.\n",
        hits.len()
    );
    for (c, paths) in &hits {
        let _ = writeln!(msg, "  {}", describe(c));
        for p in paths {
            let _ = writeln!(msg, "    changed: {}", p.display());
        }
        for (what, cmd) in commands(ws_path, ws_name, c) {
            let _ = write!(msg, "    {what}:\n      {cmd}\n");
        }
    }
    msg.push_str(
        "  After taking the merged version, undo the workspace's change at that path \
         (commit the restored entry) and merge again.",
    );
    anyhow::bail!(msg)
}

/// Refuse to publish trunk commit `tip`, or to move the epoch to it, if it
/// lost the merged side of a path kept in the trunk worktree (bn-k8848). Git
/// keeps the skip-worktree bit across `reset` and `stash`, but not when the
/// index is rebuilt (`git read-tree HEAD`, a deleted index); then `git add -A
/// && git commit` commits the kept entry as a deletion. maw cannot stop that
/// commit, but must not build on it or push it silently.
///
/// Every maw command that pushes the trunk or moves the epoch to it calls this
/// before its first write: `push`, `release`, `epoch sync`, `doctor --repair`,
/// `init` re-runs, `ws create` and the trunk absorb of `ws merge`.
///
/// A path counts as lost when `tip` contains the merge that brought it but not
/// the entry. Going back to before that merge (`git reset`) is therefore
/// allowed. A `tip` that forked off the epoch may be an amended merge commit,
/// so there the epoch's own entry counts too.
///
/// # Errors
///
/// Names the paths, and the commands to put them back or to accept the loss.
pub fn refuse_trunk_dropping_kept(root: &Path, tip: &str) -> Result<()> {
    let config = super::MawConfig::load_or_warn(root);
    let ws_name = config.default_workspace();
    let ws_path = maw_core::model::layout::LayoutFlavor::detect_with_env(root)
        .default_target_path(root, ws_name);
    if !ws_path.exists() {
        return Ok(());
    }
    let conflicts = current(&ws_path)?;
    if conflicts.is_empty() {
        return Ok(());
    }
    let repo = maw_git::GixRepo::open(&ws_path)
        .with_context(|| format!("cannot open the worktree at {}", ws_path.display()))?;
    let tip = repo
        .rev_parse(tip)
        .with_context(|| format!("cannot resolve '{tip}'"))?;
    let epoch = repo
        .rev_parse_opt(maw_core::refs::EPOCH_CURRENT)
        .context("cannot read the epoch")?;
    // `tip` at or behind the epoch only goes back in history.
    let rewinds = match epoch {
        Some(e) => repo.is_ancestor(tip, e).context("cannot compare commits")?,
        None => true,
    };
    let mut lost = Vec::new();
    for c in conflicts {
        if repo.has_kept_merged_side(tip, &c)? {
            continue;
        }
        let has_merge = repo
            .is_ancestor(c.merged_in, tip)
            .context("cannot compare commits")?;
        let epoch_has = match epoch {
            Some(e) if !rewinds => repo.has_kept_merged_side(e, &c)?,
            _ => false,
        };
        if has_merge || epoch_has {
            lost.push(c);
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    let ws_quoted = shell_quote_path(&ws_path);
    let quoted: Vec<String> = lost.iter().map(|c| shell_quote_path(&c.path)).collect();
    let paths = quoted.join(" ");
    let mut msg = format!(
        "Commits made directly on the trunk deleted {} merged path(s) that '{ws_name}' never had \
         on disk, because your own file or directory was kept there: {paths}\n  \
         This happens when the git index was rebuilt before `git add -A`. Nothing was changed.\n  \
         Put the merged version back (your entry stays on disk):\n",
        lost.len()
    );
    for (c, path) in lost.iter().zip(&quoted) {
        let _ = writeln!(
            msg,
            "    git --literal-pathspecs -C {ws_quoted} restore --ignore-skip-worktree-bits \
             --source={} --staged -- {path}",
            c.merged_in
        );
    }
    let _ = write!(
        msg,
        "    git -C {ws_quoted} commit -m \"restore merged paths\"\n  \
         Or accept the deletion (also if you dropped that merge on purpose):\n    \
         maw ws resolve {ws_name} --accept-current -- {paths}\n  \
         Then retry."
    );
    anyhow::bail!(msg)
}

/// One resolution command, for machine-readable output.
#[derive(Clone, Debug, serde::Serialize)]
pub struct KeptCommand {
    pub what: String,
    pub command: String,
}

/// A kept conflict, for machine-readable output (`ws status`, `ws list`,
/// `ws resolve --list` as JSON).
#[derive(Clone, Debug, serde::Serialize)]
pub struct KeptConflictInfo {
    pub path: String,
    /// What is on disk (yours): `directory` or `file`.
    pub yours: &'static str,
    /// What the merged tree has there: `file` or `directory`.
    pub merged: &'static str,
    /// The commit holding the merged entry.
    pub merged_in: String,
    pub commands: Vec<KeptCommand>,
}

/// The kept conflicts of `ws_name` (at `ws_path`) for display.
pub fn infos(ws_path: &Path, ws_name: &str) -> Vec<KeptConflictInfo> {
    if !ws_path.exists() {
        return Vec::new();
    }
    current_for_display(ws_path)
        .iter()
        .map(|c| KeptConflictInfo {
            path: c.path.display().to_string(),
            yours: yours_word(c.kind),
            merged: merged_word(c.kind),
            merged_in: c.merged_in.to_string(),
            commands: commands(ws_path, ws_name, c)
                .into_iter()
                .map(|(what, command)| KeptCommand { what, command })
                .collect(),
        })
        .collect()
}

/// Text lines for `infos` (stdout renderers), indented by `indent`.
pub fn render_infos(infos: &[KeptConflictInfo], indent: &str) -> String {
    let mut s = String::new();
    for i in infos {
        let _ = writeln!(
            s,
            "{indent}kept conflict {}: merged {} not written; your {} was kept (directory_change)",
            i.path, i.merged, i.yours
        );
        for c in &i.commands {
            let _ = write!(s, "{indent}  {}:\n{indent}    {}\n", c.what, c.command);
        }
    }
    s
}

/// Print the kept conflicts of `ws_name` as a titled section: to stdout in
/// text output, to stderr when stdout carries JSON (bn-k8848: `ws
/// conflicts`, `ws resolve --list`). Returns how many there are.
pub fn print_section(ws_path: &Path, ws_name: &str, json: bool) -> usize {
    let infos = infos(ws_path, ws_name);
    if infos.is_empty() {
        return 0;
    }
    let text = format!(
        "Kept conflicts in '{ws_name}': {} path(s) where a checkout kept your entry in place of \
         the merged one (the merged one stays as committed until you resolve):\n{}",
        infos.len(),
        render_infos(&infos, "  ")
    );
    if json {
        eprint!("{text}");
    } else {
        print!("{text}");
    }
    infos.len()
}
