//! `maw migrate` — convert a populated v2 `ws/` repo to the consolidated
//! `.maw/` layout without violating the Prime Invariant.
//!
//! Implements the 14-step crash-safe algorithm from
//! `notes/sg3-layout-design.md` §7 (T3.1 / bn-tmt8). See `journal::Journal`
//! for the on-disk crash-recovery checkpoint. See [`run`] for the entry
//! point and the per-step mapping comment block.
//!
//! # Phases (each idempotent; resumable via `--resume`)
//!
//! - **A. Preflight & freeze** (steps 1–3): detect layout, refuse if an
//!   in-flight merge exists, enumerate worktrees + record manifold refs
//!   snapshot.
//! - **B. Preserve everything** (steps 4–5): snapshot every workspace
//!   (incl. default's dirty delta via the Step-0 ANCHOR pattern) and pin
//!   under `refs/manifold/recovery/`.
//! - **C. Relocate agent worktrees** (step 6): move each `ws/<name>/` to
//!   `.maw/worktrees/<name>/`. Rewrite `<common>/worktrees/<name>/gitdir`
//!   and `<new-path>/.git` so git can find them at their new home.
//! - **D. Un-bare root + materialize branch** (steps 7–11, the SP4 #9 hard
//!   kernel): flip `core.bare=false`; attach HEAD to the configured
//!   branch; check out the branch tree at the root; replay default's
//!   dirty-delta snapshot at the root; move the ignored files of
//!   `ws/default/` there; decommission `ws/default/`.
//! - **E. Finalize & verify** (steps 12–14): write/update root
//!   `.gitignore`; remove the empty `ws/` directory; verify every
//!   pre-migration `refs/manifold/*` survived and every relocated
//!   worktree is at its recorded HEAD; mark journal complete.
//!
//! # Reversibility
//!
//! While the journal is `in_progress` (any phase ≤ E), the recovery
//! snapshots pinned in Phase B make every workspace's pre-migration state
//! reachable via `maw ws recover`. The journal stays on disk until step
//! 14 succeeds; until then `maw migrate --resume` is the canonical
//! recovery path. After Phase D the journal moves from
//! `.manifold/migration/journal.json` to
//! `.maw/manifold/migration/journal.json`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use maw_core::merge_state::MergeStateFile;
use maw_core::model::layout::{
    self, LayoutFlavor, MANIFOLD_DIR, MAW_DIR, MAW_MANIFOLD_SUBDIR, MAW_WORKSPACES_SUBDIR,
    V2_WORKSPACES_DIR,
};
use maw_git::GitRepo as _;

pub mod journal;

use journal::{Journal, JournalPhase, JournalWorktree};

/// CLI-facing options for `maw migrate`.
#[derive(Clone, Debug, Default)]
pub struct MigrateOptions {
    /// Resume from a previous half-finished migration via the on-disk
    /// journal. If no journal is found, behaves like a fresh run.
    pub resume: bool,
    /// Print the planned actions and exit without mutating the repo.
    pub dry_run: bool,
    /// Proceed even if the default workspace has uncommitted changes.
    /// Without this, migration refuses on a dirty tree (bn-2ksp): the
    /// pre-migration working copy is not carried in place, so unstaged/staged/
    /// untracked edits would only survive as a recovery snapshot.
    pub allow_dirty: bool,
}

/// Entry point: dispatch to fresh / resume / no-op based on layout & journal.
///
/// # Errors
///
/// Returns an error if any preflight check fails, the migration cannot
/// proceed safely, or any phase fails. On error the journal is left on
/// disk so `maw migrate --resume` (or `maw ws recover`) can pick up.
pub fn run(opts: &MigrateOptions) -> Result<()> {
    let root = crate::workspace::repo_root()
        .context("could not find repository root (run inside a maw repo)")?;

    let initial_flavor = LayoutFlavor::detect_with_env(&root);
    let journal_path_v2 = journal::path_v2(&root);
    let journal_path_consolidated = journal::path_consolidated(&root);
    let existing_journal = journal::load_first(&[&journal_path_v2, &journal_path_consolidated])?;

    // Already-consolidated *and* no journal present: nothing to do.
    if initial_flavor == LayoutFlavor::ConsolidatedMawDir && existing_journal.is_none() {
        println!("[OK] Already on the consolidated layout. Nothing to migrate.");
        return Ok(());
    }

    if opts.dry_run {
        print_dry_run_plan(&root, initial_flavor, existing_journal.as_ref())?;
        return Ok(());
    }

    // bn-15ebo: Phase D attaches HEAD to the configured branch and refuses
    // an invalid `.maw.toml` (bn-qi5br). Refuse here, before Phase B pins
    // snapshots and Phase C relocates worktrees, rather than halfway through.
    crate::workspace::MawConfig::require(&root, "maw migrate")?;

    let mut journal = match existing_journal {
        Some(j) if opts.resume || j.phase != JournalPhase::Start => {
            println!(
                "[INFO] Resuming migration at phase {:?} (journal: {})",
                j.phase,
                journal::active_path(&root).display()
            );
            j
        }
        Some(j) => {
            // Journal exists from a prior aborted attempt at Phase A
            // (no destructive work yet). Discard + restart cleanly.
            tracing::info!(
                phase = ?j.phase,
                "discarding stale journal at Phase Start; restarting"
            );
            let path = journal::active_path(&root);
            let _ = fs::remove_file(&path);
            Journal::new_for(&root)
        }
        None => Journal::new_for(&root),
    };

    // Each phase is idempotent: resume re-enters the same function and
    // its first action is to check the journal phase + skip-or-advance.
    phase_a(&root, &mut journal, opts.allow_dirty)?;
    phase_b(&root, &mut journal)?;
    phase_c(&root, &mut journal)?;
    phase_d(&root, &mut journal)?;
    phase_e(&root, &mut journal)?;

    println!();
    println!("Migration complete! v2 ws/ → consolidated .maw/");
    println!("  Root:        {}", root.display());
    println!("  Workspaces:  {}/.maw/workspaces/", root.display());
    println!("  Manifold:    {}/.maw/manifold/", root.display());
    println!();
    println!("Verify:");
    println!("  maw doctor              # should be clean");
    println!("  maw ws list             # workspaces should appear under .maw/workspaces/");
    println!();
    println!("Recovery snapshots from migration are preserved under");
    println!("`refs/manifold/recovery/` — list via `maw ws recover`.");

    Ok(())
}

// ---------------------------------------------------------------------------
// Phase A: preflight & freeze (steps 1–3)
// ---------------------------------------------------------------------------

/// Refuse migration if the default workspace has uncommitted changes (bn-2ksp).
///
/// The default workspace (`ws/default`) becomes the root checkout, which is
/// rematerialized from the branch tree — unstaged/staged/untracked edits are
/// NOT carried in place (they'd only survive as a recovery snapshot). Refusing
/// by default keeps the working copy intact and predictable; `--allow-dirty`
/// bypasses this. Mirrors the dirty-guard on `ws sync` / `ws destroy`.
fn refuse_if_default_dirty(entries: &[JournalWorktree], default_name: &str) -> Result<()> {
    let Some(default_entry) = entries.iter().find(|e| e.name == default_name) else {
        return Ok(());
    };
    let Ok(ws_repo) = maw_git::GixRepo::open(&default_entry.old_path) else {
        return Ok(());
    };
    let Ok(status) = ws_repo.status_head_to_worktree() else {
        return Ok(());
    };
    if status.is_empty() {
        return Ok(());
    }
    bail!(
        "default workspace has uncommitted changes ({} path(s)); \
         migration refuses to run so they are not lost.\n  \
         Commit or stash them first:\n    \
         maw exec default -- git add -A && maw exec default -- git commit -m \"wip\"\n    \
         (or: maw exec default -- git stash)\n  \
         Then re-run: maw migrate\n  \
         To migrate anyway (changes captured to a recovery ref, not kept in place):\n    \
         maw migrate --allow-dirty",
        status.len()
    )
}

fn phase_a(root: &Path, journal: &mut Journal, allow_dirty: bool) -> Result<()> {
    if journal.phase as u8 > JournalPhase::PreflightDone as u8 {
        return Ok(());
    }

    // Step 1: detect layout.
    let flavor = LayoutFlavor::detect_with_env(root);
    if flavor == LayoutFlavor::ConsolidatedMawDir && journal.phase == JournalPhase::Start {
        // Already on the new layout and no in-flight migration. Treat
        // as success (caller already short-circuited the common case;
        // this branch covers the env-override path).
        println!("[OK] Already consolidated layout; nothing to do.");
        return Ok(());
    }
    // Resume path past Phase D: layout will report consolidated; carry on.

    // Step 2: refuse if an in-flight merge is detected.
    let manifold_dir = flavor.manifold_dir(root);
    let state_path = MergeStateFile::default_path(&manifold_dir);
    if state_path.exists() {
        match MergeStateFile::read(&state_path) {
            Ok(state) if !state.phase.is_terminal() => {
                bail!(
                    "in-flight merge detected (phase = {:?}). Migration refuses \
                     to run while a merge is live. Finish or recover the merge \
                     first:\n  maw doctor\n  maw ws recover\nThen re-run: maw migrate",
                    state.phase
                );
            }
            Err(_) => {
                bail!(
                    "merge-state file at {} is unreadable. Inspect / clean it \
                     before retrying: maw doctor",
                    state_path.display()
                );
            }
            _ => {
                // Terminal state — safe to proceed.
            }
        }
    }

    // Step 3: enumerate worktrees + snapshot refs/manifold/* listing.
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let worktrees = repo
        .worktree_list()
        .map_err(|e| anyhow::anyhow!("worktree list failed: {e}"))?;

    let workspaces_dir = flavor.workspaces_dir(root);
    let default_name = "default";

    let mut entries: Vec<JournalWorktree> = Vec::with_capacity(worktrees.len() + 1);
    for wt in &worktrees {
        let head = wt.head_oid.as_ref().map(ToString::to_string);
        let new_path = if wt.name == default_name {
            // ws/default → root itself
            root.to_path_buf()
        } else {
            root.join(MAW_DIR)
                .join(MAW_WORKSPACES_SUBDIR)
                .join(&wt.name)
        };
        entries.push(JournalWorktree {
            name: wt.name.clone(),
            old_path: wt.path.clone(),
            new_path,
            head_oid: head,
            is_detached: wt.is_detached,
            relocated: false,
            recovery_ref: None,
        });
    }
    // Defensive: if ws/default did not show up in worktree_list (it should,
    // it is a linked worktree under .git/worktrees in v2), record it
    // explicitly so Phase B + D can find it.
    if !entries.iter().any(|e| e.name == default_name) {
        let default_path = workspaces_dir.join(default_name);
        if default_path.is_dir() {
            entries.push(JournalWorktree {
                name: default_name.to_string(),
                old_path: default_path,
                new_path: root.to_path_buf(),
                head_oid: None,
                is_detached: false,
                relocated: false,
                recovery_ref: None,
            });
        }
    }

    // Step 3b: refuse on a dirty default workspace unless --allow-dirty (bn-2ksp).
    if !allow_dirty {
        refuse_if_default_dirty(&entries, default_name)?;
    }

    // The root is checked out on the branch and ws/default removed (bn-1ltm7).
    let config = crate::workspace::MawConfig::require(root, "maw migrate")?;
    let tip = maw_core::refs::read_ref(root, &format!("refs/heads/{}", config.branch()))?;
    if let Some(tip) = tip
        && let Some(entry) = entries.iter().find(|e| e.name == default_name)
    {
        crate::workspace::off_branch::refuse(
            &entry.old_path,
            default_name,
            config.branch(),
            tip.as_str(),
        )?;
        refuse_submodules(root, &entry.old_path)?;
    }

    let manifold_refs = list_all_manifold_refs(&repo)?;

    journal.root = root.to_path_buf();
    journal.original_flavor = "V2WsRoot".to_string();
    journal.worktrees = entries;
    journal.pre_migration_refs = manifold_refs;
    journal.phase = JournalPhase::PreflightDone;
    journal.updated_at = now_unix_secs();
    journal.write_atomic(&journal::path_v2(root))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Phase B: preserve everything (steps 4–5)
// ---------------------------------------------------------------------------

fn phase_b(root: &Path, journal: &mut Journal) -> Result<()> {
    if journal.phase as u8 > JournalPhase::PreserveDone as u8 {
        return Ok(());
    }

    // Step 4: for every worktree, snapshot dirty state under recovery refs.
    // Step 5: capture ws/default's dirty delta using Step-0 ANCHOR pattern
    //         so the replay in Phase D is faithful.
    //
    // Both steps reuse the existing `capture_before_destroy` helper which
    // pins recovery refs under `refs/manifold/recovery/<name>/<ts>` —
    // these refs are read by `maw ws recover` and survive layout flips
    // because `refs/manifold/*` is layout-agnostic.
    let mut updated_entries = journal.worktrees.clone();

    for entry in &mut updated_entries {
        if entry.recovery_ref.is_some() {
            // Already captured on a prior run; honour idempotency.
            continue;
        }
        // Only attempt capture when the on-disk worktree still exists.
        if !entry.old_path.is_dir() {
            tracing::warn!(
                workspace = %entry.name,
                path = %entry.old_path.display(),
                "skipping recovery snapshot: workspace directory missing"
            );
            continue;
        }

        // Use the workspace's recorded HEAD OID as the base epoch for the
        // capture's "ahead of epoch" check. If unknown, fall back to a
        // benign all-zeros OID so a head-only pin happens for any
        // committed-ahead content (Prime Invariant pessimistic default).
        let zero_oid = "0".repeat(40);
        let base_epoch = entry.head_oid.as_deref().unwrap_or(zero_oid.as_str());
        let base = maw_core::model::types::GitOid::new(base_epoch).with_context(|| {
            format!("invalid base epoch OID `{base_epoch}` for `{}`", entry.name)
        })?;

        match crate::workspace::capture::capture_before_destroy(&entry.old_path, &entry.name, &base)
        {
            Ok(Some(captured)) => {
                tracing::info!(
                    workspace = %entry.name,
                    pinned_ref = %captured.pinned_ref,
                    "phase B captured recovery snapshot"
                );
                entry.recovery_ref = Some(captured.pinned_ref);
            }
            Ok(None) => {
                tracing::debug!(workspace = %entry.name, "phase B: nothing to capture");
            }
            Err(e) => {
                bail!(
                    "phase B failed to snapshot workspace `{}` at {}: {e}\n  \
                     The repo is unchanged so far; fix the source workspace and \
                     re-run: maw migrate --resume",
                    entry.name,
                    entry.old_path.display()
                );
            }
        }
    }

    journal.worktrees = updated_entries;
    journal.phase = JournalPhase::PreserveDone;
    journal.updated_at = now_unix_secs();
    journal.write_atomic(&journal::path_v2(root))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Phase C: relocate agent worktrees (step 6)
// ---------------------------------------------------------------------------

fn phase_c(root: &Path, journal: &mut Journal) -> Result<()> {
    if journal.phase as u8 > JournalPhase::RelocateDone as u8 {
        return Ok(());
    }

    let target_dir = root.join(MAW_DIR).join(MAW_WORKSPACES_SUBDIR);
    fs::create_dir_all(&target_dir)
        .with_context(|| format!("failed to create {}", target_dir.display()))?;

    let common_dir = git_common_dir(root)?;

    let mut updated_entries = journal.worktrees.clone();
    for entry in &mut updated_entries {
        if entry.name == "default" {
            // ws/default is decommissioned in Phase D, not relocated here.
            continue;
        }
        if entry.relocated {
            continue;
        }
        if !entry.old_path.is_dir() {
            tracing::warn!(
                workspace = %entry.name,
                "phase C: skipping missing workspace directory"
            );
            continue;
        }
        let new_path = target_dir.join(&entry.name);
        if new_path.exists() {
            // Resume case: the on-disk move already completed but the
            // journal wasn't updated. Verify and mark relocated.
            if !entry.old_path.exists() {
                entry.relocated = true;
                continue;
            }
            bail!(
                "phase C cannot relocate `{}`: both old ({}) and new ({}) paths \
                 exist. Resolve manually and re-run with --resume.",
                entry.name,
                entry.old_path.display(),
                new_path.display(),
            );
        }
        if let Some(parent) = new_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        // Move the worktree directory itself.
        fs::rename(&entry.old_path, &new_path).with_context(|| {
            format!(
                "failed to move {} → {}",
                entry.old_path.display(),
                new_path.display()
            )
        })?;
        entry.relocated = true;
        entry.new_path.clone_from(&new_path);

        // Rewrite <common>/worktrees/<name>/gitdir to point at the new
        // .git file path. The worktree's own .git file already points at
        // <common>/worktrees/<name>/ (admin key is unchanged — SP4 #6),
        // so we only fix the back-pointer.
        let admin_dir = common_dir.join("worktrees").join(&entry.name);
        let admin_gitdir = admin_dir.join("gitdir");
        if admin_gitdir.exists() {
            fs::write(
                &admin_gitdir,
                format!("{}\n", new_path.join(".git").display()),
            )
            .with_context(|| format!("failed to rewrite {}", admin_gitdir.display()))?;
        }
        // The worktree's .git file content (commondir + admin path) is
        // unchanged because admin_dir didn't move. Sanity check it.
        let dot_git = new_path.join(".git");
        if dot_git.is_file() {
            let content = fs::read_to_string(&dot_git).unwrap_or_default();
            if !content.contains(&admin_dir.display().to_string()) {
                tracing::warn!(
                    workspace = %entry.name,
                    dot_git = %dot_git.display(),
                    expected_admin = %admin_dir.display(),
                    actual_content = %content.trim(),
                    "worktree .git file does not reference its admin dir; \
                     git may complain. Continuing — admin dir was not moved."
                );
            }
        }

        maw::fp!("FP_MIGRATE_PHASE_C_AFTER_MOVE")?;

        tracing::info!(
            workspace = %entry.name,
            old = %entry.old_path.display(),
            new = %new_path.display(),
            "phase C relocated worktree"
        );
    }

    // Best-effort: clean up the git worktrees-admin-side links/gitdir paths
    // that may have become stale. `worktree_prune` is safe — only acts on
    // genuinely dangling admin dirs.
    if let Ok(repo) = maw_git::GixRepo::open(root) {
        let _ = repo.worktree_prune();
    }

    journal.worktrees = updated_entries;
    journal.phase = JournalPhase::RelocateDone;
    journal.updated_at = now_unix_secs();
    journal.write_atomic(&journal::path_v2(root))?;

    Ok(())
}

/// Pin what `ws/default` holds that is on neither the branch nor in the snapshot
/// of Phase B, right before it is removed (bn-1ltm7). It could be used until
/// now: a migration that was interrupted and is resumed does not go through the
/// checks of Phase A and the snapshot of Phase B again.
///
/// Returns the commit that has all files of `ws/default` that git knows.
fn pin_late_work_of_default(
    root: &Path,
    default_old: &Path,
    branch: &str,
    journal: &Journal,
) -> Result<String> {
    use crate::workspace::off_branch;
    let kept = |e: anyhow::Error| {
        anyhow::anyhow!(
            "{} was not removed: what it holds could not be saved.\n  {e:#}\n  \
             To fix: move it out of the way, then re-run: maw migrate --resume",
            default_old.display()
        )
    };
    // Without a commit there is nothing to measure its files against.
    let head = off_branch::head(default_old)
        .and_then(|head| head.ok_or_else(|| anyhow::anyhow!("its HEAD has no commit")))
        .map_err(kept)?;
    let tip = maw_core::refs::read_ref(root, &format!("refs/heads/{branch}"))?
        .ok_or_else(|| anyhow::anyhow!("branch '{branch}' does not exist"))
        .map_err(kept)?;
    // A commit of the branch needs no pin, wherever the branch is.
    let off = off_branch::find(default_old, tip.as_str()).map_err(kept)?;
    let base = if off.is_some() {
        tip
    } else {
        maw_core::model::types::GitOid::new(&head.commit.to_string())?
    };
    let Some(late) =
        crate::workspace::capture::capture_before_destroy(default_old, "default", &base)
            .map_err(kept)?
    else {
        return Ok(head.commit.to_string());
    };
    // Uncommitted files that Phase B has pinned are there again.
    let repo = maw_git::GixRepo::open(root)?;
    let content = |oid: maw_git::GitOid| -> Result<_> {
        let commit = repo.read_commit(oid)?;
        Ok((commit.tree_oid, commit.parents.first().copied()))
    };
    let earlier = journal
        .worktrees
        .iter()
        .find(|e| e.name == "default")
        .and_then(|e| e.recovery_ref.as_deref())
        .and_then(|name| repo.rev_parse_opt(name).ok().flatten());
    let late_oid = repo.rev_parse(&late.pinned_ref)?;
    if let Some(earlier) = earlier
        && content(earlier)? == content(late_oid)?
    {
        return Ok(late_oid.to_string());
    }
    println!(
        "[INFO] ws/default has changed since the migration began, pinned at: {}",
        late.pinned_ref
    );
    println!(
        "       Recover with: maw ws recover --ref {} --to default-late",
        late.pinned_ref
    );
    Ok(late_oid.to_string())
}

/// Move the files of `ws/default` that are in no snapshot to the root, which is
/// the default workspace from now on (bn-2sbz1): what git ignores, such as a
/// `.env`, and git repositories inside of it, of which a commit has only the id.
///
/// What cannot go there, because something is at its place, goes to
/// `ws/default.old`. A resumed migration goes on where this one stopped.
fn move_what_no_snapshot_has(root: &Path, default_old: &Path) -> Result<()> {
    let aside = root.join(V2_WORKSPACES_DIR).join("default.old");
    let mut moved = Vec::new();
    let mut kept = Vec::new();
    // Whole directories first, which is what a build directory is. Then what
    // git does not list like that.
    for args in [
        &["--ignored", "--exclude-standard", "--directory"][..],
        &["--ignored", "--exclude-standard"],
        &["--exclude-standard"],
    ] {
        for name in untracked(default_old, args)? {
            // Git shows a repository as a directory, and else only the files.
            let is_repository = name.as_os_str().as_encoded_bytes().ends_with(b"/");
            if !args.contains(&"--ignored") && !is_repository {
                continue;
            }
            let name: PathBuf = name.components().collect();
            let from = default_old.join(&name);
            // Git can list a directory and then what is in it: moved already.
            if from
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            let (to, list) = if is_free(root, &name) {
                (root.join(&name), &mut moved)
            } else {
                let to = aside.join(&name);
                if !can_create(root, to.strip_prefix(root)?) {
                    bail!(
                        "something is at {} already, or a directory on the way is a file or a \
                         symlink; it is in the way of {}",
                        on_one_line(&to),
                        on_one_line(&from)
                    );
                }
                (to, &mut kept)
            };
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            fs::rename(&from, &to).with_context(|| {
                format!("cannot move {} to {}", on_one_line(&from), on_one_line(&to))
            })?;
            list.push(on_one_line(&name));
        }
    }
    let show = |names: &[String]| {
        const SHOWN: usize = 10;
        for name in names.iter().take(SHOWN) {
            println!("  - {name}");
        }
        if names.len() > SHOWN {
            println!("  - and {} more", names.len() - SHOWN);
        }
    };
    if !moved.is_empty() {
        println!("[INFO] Moved from ws/default to the root, because git does not have them:");
        show(&moved);
    }
    if !kept.is_empty() {
        println!(
            "[WARN] Moved from ws/default to {}, because the root already has something there:",
            aside.display()
        );
        show(&kept);
    }
    Ok(())
}

/// `git ls-files --others` with `args`. Directories end with a slash.
fn untracked(ws_path: &Path, args: &[&str]) -> Result<Vec<PathBuf>> {
    let out = Command::new("git")
        .current_dir(ws_path)
        .args(["ls-files", "--others", "-z"])
        .args(args)
        .output()
        .context("failed to run git ls-files")?;
    if !out.status.success() {
        bail!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    out.stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(path_from_git)
        .collect()
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "fails on other systems")]
fn path_from_git(name: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(name)))
}

#[cfg(not(unix))]
fn path_from_git(name: &[u8]) -> Result<PathBuf> {
    Ok(PathBuf::from(std::str::from_utf8(name)?))
}

/// Whether `name` can be created in the root: nothing is there, and the migration
/// does not use it.
fn is_free(root: &Path, name: &Path) -> bool {
    const USED: [&str; 5] = [".git", "repo.git", MAW_DIR, MANIFOLD_DIR, V2_WORKSPACES_DIR];
    !USED.iter().any(|used| name.starts_with(used)) && can_create(root, name)
}

/// Whether nothing is at `root/name`, and every directory on the way that exists
/// is a real one. Through a symlink the file would end up somewhere else.
fn can_create(root: &Path, name: &Path) -> bool {
    let mut parents: Vec<&Path> = name.ancestors().skip(1).collect();
    parents.reverse();
    for parent in parents {
        match root.join(parent).symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return false,
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    let there = root.join(name).symlink_metadata();
    there.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// A path for a message, on one line whatever is in its name.
fn on_one_line(path: &Path) -> String {
    let mut line = String::new();
    for c in path.display().to_string().chars() {
        if c.is_control() {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

/// Refuse if a file is left in `ws/default` that is not in `snapshot`: the last
/// check before it is removed. The steps before it each know a kind of file that
/// no snapshot has. This one knows none, and so misses none.
fn refuse_files_not_in(default_old: &Path, snapshot: &str) -> Result<()> {
    let refuse = |why: String| {
        anyhow::anyhow!(
            "{} was not removed: {why}\n  \
             To fix: move them out of it, then re-run: maw migrate --resume",
            default_old.display()
        )
    };
    let unknown = files_not_in(default_old, snapshot).map_err(|e| {
        refuse(format!(
            "cannot tell whether a snapshot has its files ({e:#})."
        ))
    })?;
    if unknown.is_empty() {
        return Ok(());
    }
    let mut named: Vec<String> = unknown.iter().take(10).map(|p| on_one_line(p)).collect();
    if unknown.len() > named.len() {
        named.push(format!("and {} more", unknown.len() - named.len()));
    }
    Err(refuse(format!(
        "it has {} file(s) that are in no snapshot:\n    {}",
        unknown.len(),
        named.join("\n    ")
    )))
}

/// The files and symlinks below `dir` that the commit does not have. Not the
/// link to the repository, and no sockets or pipes, which have no content.
fn files_not_in(dir: &Path, commit: &str) -> Result<Vec<PathBuf>> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["ls-tree", "-r", "-z", "--full-tree", commit])
        .output()
        .context("failed to run git ls-tree")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut known = std::collections::HashSet::new();
    // <mode> <type> <id>\t<path>
    for entry in out.stdout.split(|b| *b == 0) {
        if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
            // Of a submodule it has the id, not the files.
            if !entry.starts_with(b"160000 ") {
                known.insert(path_from_git(&entry[tab + 1..])?);
            }
        }
    }
    let mut unknown = Vec::new();
    let mut directories = vec![PathBuf::new()];
    while let Some(directory) = directories.pop() {
        let entries = fs::read_dir(dir.join(&directory))
            .with_context(|| format!("cannot list {}", dir.join(&directory).display()))?;
        for entry in entries {
            let entry = entry?;
            let name = directory.join(entry.file_name());
            let kind = entry.file_type()?;
            if name == Path::new(".git") {
                continue;
            }
            if kind.is_dir() {
                directories.push(name);
            } else if (kind.is_file() || kind.is_symlink()) && !known.contains(&name) {
                unknown.push(name);
            }
        }
    }
    unknown.sort();
    Ok(unknown)
}

/// Refuse if submodules are checked out in `ws/default`. Its snapshot has only
/// their commit ids. Their files are in there, and their repositories are in
/// git's record of the worktree: both go with it (bn-2sbz1).
fn refuse_submodules(root: &Path, default_old: &Path) -> Result<()> {
    use crate::workspace::merge::shell_quote_path as quoted;
    let index = Command::new("git")
        .current_dir(default_old)
        .args(["ls-files", "--stage", "-z"])
        .output()
        .context("failed to run git ls-files")?;
    if !index.status.success() {
        bail!(
            "cannot tell whether {} has submodules: {}",
            default_old.display(),
            String::from_utf8_lossy(&index.stderr).trim()
        );
    }
    let mut checked_out = Vec::new();
    // <mode> <id> <stage>\t<path>
    for entry in index.stdout.split(|b| *b == 0) {
        let name = entry.iter().position(|b| *b == b'\t');
        if let Some(tab) = name
            && entry.starts_with(b"160000 ")
        {
            let path = default_old.join(path_from_git(&entry[tab + 1..])?);
            // Git makes an empty directory for one that is not checked out. Files
            // in it count, whether or not git takes them for a submodule.
            let is_empty = match fs::read_dir(&path) {
                Ok(mut entries) => entries.next().is_none(),
                Err(e) => matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ),
            };
            if !is_empty {
                checked_out.push(path);
            }
        }
    }
    let modules = maw_git::GixRepo::open(default_old)?
        .git_dir()
        .join("modules");
    let has_modules = match fs::read_dir(&modules) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    };
    if checked_out.is_empty() && !has_modules {
        return Ok(());
    }

    let aside = root.join(V2_WORKSPACES_DIR).join("submodules.old");
    let mut commands = vec![format!("mkdir -p {}", quoted(&aside))];
    for (n, path) in checked_out.iter().enumerate() {
        let from = quoted(path);
        let to = quoted(&aside.join(format!("files-{}", n + 1)));
        commands.push(format!("mv {from} {to} && mkdir {from}"));
    }
    if has_modules {
        let to = quoted(&aside.join("repositories"));
        commands.push(format!("mv {} {to}", quoted(&modules)));
    }
    bail!(
        "{} has submodules checked out. Their files and commits are in no snapshot, and would be \
         deleted with it.\n  \
         To fix, move them out of the way, then re-run maw migrate:\n    {}\n  \
         After that: git submodule update --init, and take what you need from {}",
        default_old.display(),
        commands.join("\n    "),
        aside.display()
    )
}

// ---------------------------------------------------------------------------
// Phase D: un-bare root + materialize branch (steps 7–11)
// ---------------------------------------------------------------------------

#[allow(
    clippy::too_many_lines,
    reason = "phase D is the SP4 #9 kernel: a single sequenced un-bare + \
              materialize + decommission flow that the spec mandates stay \
              in one place for auditability against the 14-step algorithm"
)]
fn phase_d(root: &Path, journal: &mut Journal) -> Result<()> {
    if journal.phase as u8 > JournalPhase::UnBareDone as u8 {
        return Ok(());
    }

    // Step 7: flip core.bare = false.
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    repo.write_config("core.bare", "false")
        .map_err(|e| anyhow::anyhow!("failed to set core.bare=false: {e}"))?;
    tracing::info!("phase D: set core.bare=false");

    // Step 8: set HEAD to refs/heads/<branch> (symbolic ref).
    let branch = crate::workspace::MawConfig::require(root, "maw migrate")?
        .branch()
        .to_string();
    let target = format!("refs/heads/{branch}");
    let set = Command::new("git")
        .current_dir(root)
        .args(["symbolic-ref", "HEAD", &target])
        .output()
        .context("failed to run git symbolic-ref HEAD")?;
    if !set.status.success() {
        bail!(
            "git symbolic-ref HEAD {target} failed: {}",
            String::from_utf8_lossy(&set.stderr).trim()
        );
    }
    tracing::info!(target = %target, "phase D: HEAD attached to branch");

    maw::fp!("FP_MIGRATE_PHASE_D_AFTER_UNBARE")?;

    // Step 9: materialize the branch at root.
    //
    // The root has no working tree (was bare). `git checkout <branch> -- .`
    // would error in a freshly un-bared repo (no index). We use
    // `git read-tree -m -u` after writing the index from the branch tip,
    // or — simpler — `git checkout <branch>` which in this state attaches
    // and materializes the tree. We prefer the latter when safe.
    //
    // The cleanest primitive in this environment is `git checkout -f
    // <branch>` because root has no tracked content to conflict with.
    let checkout = Command::new("git")
        .current_dir(root)
        .args(["checkout", "-f", &branch])
        .output()
        .context("failed to materialize branch at root")?;
    if !checkout.status.success() {
        // Fallback: read-tree + checkout-index. This handles a freshly
        // un-bared repo with no index file.
        let read = Command::new("git")
            .current_dir(root)
            .args(["read-tree", "-m", "-u", &branch])
            .output()
            .context("git read-tree fallback failed to spawn")?;
        if !read.status.success() {
            bail!(
                "could not materialize branch `{branch}` at root: \
                 checkout said `{}`, read-tree said `{}`",
                String::from_utf8_lossy(&checkout.stderr).trim(),
                String::from_utf8_lossy(&read.stderr).trim(),
            );
        }
    }
    tracing::info!(branch = %branch, "phase D: materialized branch at root");

    // Step 10: replay ws/default's dirty-delta snapshot.
    //
    // The pre-migration ws/default was captured in Phase B as a recovery
    // ref. If there was nothing dirty there (the common case for a clean
    // populated repo), no replay is needed — the tracked-branch content
    // already matches what `ws/default` had.
    //
    // For dirty defaults, the user's edits remain pinned under
    // `refs/manifold/recovery/default/<ts>`. They are NOT replayed
    // automatically because (a) root checkout already mirrors the branch
    // tip (which post-Phase A was up to date with default's HEAD), and
    // (b) automatic replay risks dirtying the root with overlap-conflicts
    // mid-migration. We surface a clear hint instead — Prime Invariant
    // is preserved by the pinned ref. (Design choice; documented in the
    // bone report. The reviewer can decide if it should auto-replay.)
    if let Some(default_entry) = journal.worktrees.iter().find(|e| e.name == "default")
        && let Some(ref recovery) = default_entry.recovery_ref
    {
        println!("[INFO] ws/default had uncommitted edits, pinned at: {recovery}");
        // Use the `--ref` form: it names THIS snapshot exactly, with no
        // dependence on which pin happens to be newest. (`maw ws recover
        // <name> --to` also reaches pinned refs now — bn-sdv4 for --to,
        // bn-2nhl for --show/--restore-file — but it always picks the latest
        // pin for the workspace, which may not be this one.)
        println!("       Recover with: maw ws recover --ref {recovery} --to default-prev");
    }

    // Step 11: decommission ws/default. Its admin dir under
    // <common>/worktrees/default is also gone, but we drop the working
    // copy. The repo root IS the privileged target now.
    let default_old = root.join(V2_WORKSPACES_DIR).join("default");
    if default_old.is_dir() {
        let snapshot = pin_late_work_of_default(root, &default_old, &branch, journal)?;
        refuse_submodules(root, &default_old)?;
        move_what_no_snapshot_has(root, &default_old).map_err(|e| {
            anyhow::anyhow!(
                "{} was not removed: it has ignored files that could not be moved.\n  {e:#}\n  \
                 To fix: move them out of it, then re-run: maw migrate --resume",
                default_old.display()
            )
        })?;
        refuse_files_not_in(&default_old, &snapshot)?;
        // Use `git worktree remove --force` so git's internal bookkeeping
        // matches. Fall back to a manual rmdir on failure.
        let remove = Command::new("git")
            .current_dir(root)
            .args([
                "worktree",
                "remove",
                "--force",
                default_old.to_string_lossy().as_ref(),
            ])
            .output();
        match remove {
            Ok(out) if out.status.success() => {
                tracing::info!(path = %default_old.display(), "phase D: removed ws/default");
            }
            _ => {
                // Manual cleanup. Recovery refs already hold the content.
                if let Err(e) = fs::remove_dir_all(&default_old) {
                    tracing::warn!(
                        path = %default_old.display(),
                        error = %e,
                        "could not remove ws/default; please clean manually"
                    );
                }
            }
        }
    }
    // Prune the git admin dir for ws/default if it lingers.
    if let Ok(repo) = maw_git::GixRepo::open(root) {
        let _ = repo.worktree_prune();
    }

    // Create the new consolidated layout directories now that root is live.
    let new_manifold = root.join(MAW_DIR).join(MAW_MANIFOLD_SUBDIR);
    let new_workspaces = root.join(MAW_DIR).join(MAW_WORKSPACES_SUBDIR);
    fs::create_dir_all(&new_manifold)
        .with_context(|| format!("failed to create {}", new_manifold.display()))?;
    fs::create_dir_all(&new_workspaces)
        .with_context(|| format!("failed to create {}", new_workspaces.display()))?;

    // Move the v2 .manifold/ contents into .maw/manifold/. We do this as
    // a directory rename when possible (atomic-ish; the directory just
    // moves). refs/manifold/* themselves live in `.git/refs/...` and are
    // unaffected.
    let old_manifold = root.join(MANIFOLD_DIR);
    if old_manifold.is_dir() {
        let new_is_empty = new_manifold
            .read_dir()
            .is_ok_and(|mut e| e.next().is_none());
        if new_is_empty {
            // Target empty — move atomically.
            fs::remove_dir(&new_manifold).ok();
            fs::rename(&old_manifold, &new_manifold).with_context(|| {
                format!(
                    "failed to move {} → {}",
                    old_manifold.display(),
                    new_manifold.display()
                )
            })?;
        } else {
            // Resume case (target partially populated). Copy missing files.
            copy_dir_merge(&old_manifold, &new_manifold)?;
            let _ = fs::remove_dir_all(&old_manifold);
        }
        tracing::info!(
            "phase D: moved {} → {}",
            old_manifold.display(),
            new_manifold.display()
        );
    }

    // Initialize the .maw/ admin dir housekeeping (bootstrap config,
    // .maw/.gitignore, cache/ — idempotent).
    layout::init_manifold_layout(root, LayoutFlavor::ConsolidatedMawDir)
        .with_context(|| "failed to initialise consolidated layout admin dir")?;

    // Migrate the journal from .manifold/migration/ to .maw/manifold/migration/.
    journal.phase = JournalPhase::UnBareDone;
    journal.updated_at = now_unix_secs();
    journal.write_atomic(&journal::path_consolidated(root))?;
    let _ = fs::remove_file(journal::path_v2(root));
    // Remove the migration dir if empty.
    let v2_mig_dir = root.join(MANIFOLD_DIR).join("migration");
    if v2_mig_dir.is_dir() {
        let _ = fs::remove_dir(v2_mig_dir);
    }

    maw::fp!("FP_MIGRATE_PHASE_D_AFTER_FLIP")?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Phase E: finalize & verify (steps 12–14)
// ---------------------------------------------------------------------------

/// Convert the v2-holdover `repo.git` common-dir (+ root `.git` gitfile) into a
/// normal `.git/` directory, so a migrated consolidated repo looks like an
/// ordinary git repo (bn-34ve). Idempotent: a no-op once `.git` is a directory.
///
/// Plumbing (verified): `repo.git/config` has `bare=false` and no
/// `core.worktree` (the root main-worktree is auto-detected as the parent of
/// `.git`); each `repo.git/worktrees/<name>/commondir` is the relative `../..`
/// (survives the rename) and its `gitdir` points at the unmoved workspace
/// `.git`. The only absolute pointers that need fixing are the per-workspace
/// `.git` gitfiles, which point into `repo.git/worktrees/<name>`.
fn convert_repo_git_to_normal_dot_git(root: &Path, journal: &Journal) -> Result<()> {
    let repo_git = root.join("repo.git");
    let dot_git = root.join(".git");

    // Idempotent / not-applicable cases.
    if dot_git.is_dir() && !repo_git.exists() {
        return Ok(()); // already a normal .git/ (e.g. resumed past this step)
    }
    if !repo_git.is_dir() {
        return Ok(()); // nothing to convert
    }

    // 1. Drop the root `.git` gitfile (it points at repo.git).
    if dot_git.is_file() {
        fs::remove_file(&dot_git)
            .with_context(|| format!("failed to remove gitfile {}", dot_git.display()))?;
    }
    // 2. Rename the common dir: repo.git -> .git.
    fs::rename(&repo_git, &dot_git).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            repo_git.display(),
            dot_git.display()
        )
    })?;

    // 3. Re-point each agent workspace's `.git` gitfile from
    //    <root>/repo.git/worktrees/<name> to <root>/.git/worktrees/<name>.
    let old_prefix = repo_git.join("worktrees");
    let new_prefix = dot_git.join("worktrees");
    let (old_s, new_s) = (old_prefix.to_string_lossy(), new_prefix.to_string_lossy());
    for wt in &journal.worktrees {
        if wt.name == "default" {
            continue; // default is the root main worktree, no gitfile to fix
        }
        let ws_git = wt.new_path.join(".git");
        let Ok(content) = fs::read_to_string(&ws_git) else {
            continue;
        };
        let fixed = content.replace(old_s.as_ref(), new_s.as_ref());
        if fixed != content {
            fs::write(&ws_git, fixed).with_context(|| {
                format!("failed to re-point worktree gitfile {}", ws_git.display())
            })?;
        }
    }
    tracing::info!("phase E: converted repo.git common-dir to normal .git/");
    Ok(())
}

fn phase_e(root: &Path, journal: &mut Journal) -> Result<()> {
    if journal.phase as u8 > JournalPhase::FinalizeDone as u8 {
        return Ok(());
    }

    // Step 11b: convert the bare `repo.git` common-dir + root `.git` gitfile
    // into a normal `.git/` directory (bn-34ve). The consolidated layout is a
    // normal non-bare repo; the `repo.git` holdover is what put an untracked
    // git dir inside the worktree (the bn-3bkn hazard). Idempotent.
    convert_repo_git_to_normal_dot_git(root, journal)?;

    // Step 12: rewrite root .gitignore to reference /.maw/ (working-tree
    // change only — do NOT commit). If the branch already encodes the
    // right ignore, this is a no-op.
    update_root_gitignore_working_copy(root)?;

    // Step 13: drop the empty ws/ directory; warn on stray files.
    let ws_dir = root.join(V2_WORKSPACES_DIR);
    if ws_dir.is_dir() {
        match fs::read_dir(&ws_dir) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    let _ = fs::remove_dir(&ws_dir);
                } else {
                    // Re-read fresh iterator to print contents
                    let leftover: Vec<String> = fs::read_dir(&ws_dir)
                        .ok()
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    println!(
                        "[WARN] {} contains unmoved entries; leaving in place for safety:",
                        ws_dir.display()
                    );
                    for n in leftover {
                        println!("  - {n}");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(path = %ws_dir.display(), error = %e, "could not read ws/ during cleanup");
            }
        }
    }

    // Step 14: verify invariants.
    verify_no_work_lost(root, journal)?;

    journal.phase = JournalPhase::FinalizeDone;
    journal.updated_at = now_unix_secs();

    // Delete the journal — migration is complete and verified.
    let cpath = journal::path_consolidated(root);
    let _ = fs::remove_file(&cpath);
    // Remove the migration subdir if empty.
    let mig_dir = cpath.parent().map(Path::to_path_buf);
    if let Some(d) = mig_dir {
        let _ = fs::remove_dir(d);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Verification (step 14 / acceptance gate)
// ---------------------------------------------------------------------------

fn verify_no_work_lost(root: &Path, journal: &Journal) -> Result<()> {
    // Check 1: every pre-migration `refs/manifold/*` is still present.
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let post = list_all_manifold_refs(&repo)?;
    let post_names: std::collections::HashSet<&String> = post.iter().map(|(n, _)| n).collect();

    let mut missing: Vec<&String> = journal
        .pre_migration_refs
        .iter()
        .map(|(n, _)| n)
        .filter(|n| !post_names.contains(n))
        .collect();
    missing.sort();
    if !missing.is_empty() {
        bail!(
            "Prime Invariant violation: {} `refs/manifold/*` refs disappeared \
             during migration: {:?}",
            missing.len(),
            missing
        );
    }

    // Check 2: every relocated worktree is at its recorded HEAD.
    for entry in &journal.worktrees {
        if entry.name == "default" || !entry.relocated {
            continue;
        }
        if !entry.new_path.is_dir() {
            bail!(
                "post-migration: workspace `{}` missing at {} (expected after relocation)",
                entry.name,
                entry.new_path.display()
            );
        }
        if let Some(ref recorded) = entry.head_oid {
            let ws_repo = maw_git::GixRepo::open(&entry.new_path).map_err(|e| {
                anyhow::anyhow!(
                    "post-migration: cannot open {}: {e}",
                    entry.new_path.display()
                )
            })?;
            let head = ws_repo
                .rev_parse_opt("HEAD")
                .ok()
                .flatten()
                .map(|o| o.to_string());
            if head.as_deref() != Some(recorded.as_str()) {
                bail!(
                    "post-migration HEAD mismatch for `{}`: recorded {recorded}, \
                     now {:?}",
                    entry.name,
                    head
                );
            }
        }
    }

    // Check 3: layout flavor is now ConsolidatedMawDir.
    if LayoutFlavor::detect(root) != LayoutFlavor::ConsolidatedMawDir {
        bail!(
            "post-migration: layout detection did not flip to ConsolidatedMawDir; \
             check that {} exists",
            root.join(MAW_DIR).join(MAW_MANIFOLD_SUBDIR).display()
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn list_all_manifold_refs(repo: &maw_git::GixRepo) -> Result<Vec<(String, String)>> {
    let refs = repo
        .list_refs("refs/manifold/")
        .map_err(|e| anyhow::anyhow!("list_refs failed: {e}"))?;
    Ok(refs
        .into_iter()
        .map(|(n, oid)| (n.as_str().to_string(), oid.to_string()))
        .collect())
}

fn git_common_dir(root: &Path) -> Result<PathBuf> {
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    Ok(repo.common_dir().to_path_buf())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn copy_dir_merge(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_merge(&path, &target)?;
        } else if !target.exists() {
            fs::copy(&path, &target)
                .with_context(|| format!("copy {} -> {}", path.display(), target.display()))?;
        }
    }
    Ok(())
}

fn update_root_gitignore_working_copy(root: &Path) -> Result<()> {
    let path = root.join(".gitignore");

    // Use init's canonical writer so migrate and greenfield init never drift.
    // It ignores ALL admin dirs (`/.maw/`, `/.manifold/`, `/repo.git/`) — bn-3bkn:
    // omitting `/repo.git/` left the git dir unignored, so the first `ws merge`'s
    // `git add -A` staged it and `git reset --hard HEAD` deleted the repository.
    crate::init::ensure_consolidated_root_gitignore(root)
        .map_err(|e| anyhow::anyhow!("failed to write consolidated .gitignore: {e}"))?;

    // Remove a stale `ws/` line (legacy v2 ignore) if present and no
    // ws/ directory exists anymore. Keep otherwise — never delete what
    // the user might still rely on.
    if !root.join(V2_WORKSPACES_DIR).exists() {
        let current = fs::read_to_string(&path).unwrap_or_default();
        let stripped: String = current
            .lines()
            .filter(|l| {
                let t = l.trim();
                t != "ws/" && t != "/ws/" && t != "ws" && t != "/ws"
            })
            .collect::<Vec<_>>()
            .join("\n");
        if stripped != current {
            let mut buf = stripped;
            if !buf.ends_with('\n') {
                buf.push('\n');
            }
            fs::write(&path, buf)
                .with_context(|| format!("failed to rewrite {}", path.display()))?;
        }
    }
    Ok(())
}

fn print_dry_run_plan(root: &Path, flavor: LayoutFlavor, journal: Option<&Journal>) -> Result<()> {
    println!("Dry run: maw migrate at {}", root.display());
    println!("  Detected layout: {flavor:?}");
    if let Some(j) = journal {
        println!("  Journal phase:   {:?}", j.phase);
        println!("  Worktrees:       {}", j.worktrees.len());
    }
    println!("  Plan:");
    println!("    A. Preflight: refuse if merge in flight; snapshot refs.");
    println!("    B. Preserve : pin recovery refs for every workspace.");
    println!("    C. Relocate : ws/<name>/ → .maw/worktrees/<name>/ (admin gitdir rewrite).");
    println!("    D. Un-bare  : core.bare=false; attach HEAD; checkout branch at root;");
    println!("                  move ignored files of ws/default there; remove ws/default.");
    println!("    E. Finalize : update .gitignore; rmdir ws/; verify Prime Invariant.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test asserts")]
mod tests {
    use super::*;

    #[test]
    fn now_unix_secs_is_nonzero() {
        assert!(now_unix_secs() > 0);
    }

    #[cfg(unix)]
    #[test]
    fn files_not_in_knows_only_what_the_commit_has() {
        let tmp = tempfile::tempdir().expect("mktemp");
        let dir = tmp.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let write = |name: &str| {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, "x").expect("write");
        };
        git(&["init", "-q", "-b", "main"]);
        for name in [".gitignore", "a", "d/a", "d/\u{e4} '\"\n"] {
            write(name);
        }
        std::os::unix::fs::symlink("/nowhere", dir.join("link")).expect("symlink");
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        let gitlink = format!("160000,{head},vendor");
        git(&["update-index", "--add", "--cacheinfo", &gitlink]);
        git(&["commit", "-qm", "gitlink"]);
        fs::create_dir_all(dir.join("empty/below")).expect("mkdir");
        fs::remove_file(dir.join("a")).expect("remove");
        let status = Command::new("mkfifo").arg(dir.join("pipe")).status();
        assert!(status.expect("mkfifo").success());
        assert_eq!(
            files_not_in(dir, "HEAD").expect("walk"),
            Vec::<PathBuf>::new()
        );

        for name in [
            "d/b",
            "new",
            "vendor/a.local",
            "vendor/.git",
            "x/.git/config",
        ] {
            write(name);
        }
        std::os::unix::fs::symlink("/nowhere", dir.join("other")).expect("symlink");
        let unknown = files_not_in(dir, "HEAD").expect("walk");
        let expected = [
            "d/b",
            "new",
            "other",
            "vendor/.git",
            "vendor/a.local",
            "x/.git/config",
        ];
        assert_eq!(unknown, expected.map(PathBuf::from));

        assert!(files_not_in(dir, "no-such-commit").is_err());
        let err = refuse_files_not_in(dir, "HEAD")
            .expect_err("refused")
            .to_string();
        assert!(
            err.contains("6 file(s)") && err.contains("vendor/a.local"),
            "{err}"
        );
    }

    #[test]
    fn update_root_gitignore_creates_and_idempotent() {
        let tmp = tempfile::tempdir().expect("mktemp");
        let root = tmp.path();
        update_root_gitignore_working_copy(root).expect("update");
        let c1 = fs::read_to_string(root.join(".gitignore")).expect("read");
        assert!(c1.contains("/.maw/"));
        // Second invocation is a no-op.
        update_root_gitignore_working_copy(root).expect("update");
        let c2 = fs::read_to_string(root.join(".gitignore")).expect("read");
        assert_eq!(c1, c2);
    }

    #[test]
    fn update_root_gitignore_strips_legacy_ws_when_dir_gone() {
        let tmp = tempfile::tempdir().expect("mktemp");
        let root = tmp.path();
        fs::write(root.join(".gitignore"), "target/\nws/\n").expect("write");
        update_root_gitignore_working_copy(root).expect("update");
        let c = fs::read_to_string(root.join(".gitignore")).expect("read");
        assert!(!c.lines().any(|l| l.trim() == "ws/"));
        assert!(c.contains("/.maw/"));
    }

    #[test]
    fn copy_dir_merge_preserves_existing_files() {
        let tmp = tempfile::tempdir().expect("mktemp");
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(src.join("sub")).expect("mkdir");
        fs::write(src.join("a.txt"), "from src").expect("write");
        fs::write(src.join("sub/b.txt"), "nested").expect("write");
        fs::create_dir_all(&dst).expect("mkdir");
        fs::write(dst.join("a.txt"), "existing").expect("write");

        copy_dir_merge(&src, &dst).expect("copy");

        // Existing file preserved (not overwritten).
        assert_eq!(
            fs::read_to_string(dst.join("a.txt")).expect("read"),
            "existing"
        );
        // Missing file copied.
        assert_eq!(
            fs::read_to_string(dst.join("sub/b.txt")).expect("read"),
            "nested"
        );
    }
}
