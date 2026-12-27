use std::path::Path;
use std::process::Command;

use anyhow::Result;
use serde::Serialize;

use crate::format::OutputFormat;
use crate::workspace;

// ---------------------------------------------------------------------------
// Git version check
// ---------------------------------------------------------------------------

/// Minimum supported git version. Features used by maw (e.g. `git worktree`
/// improvements, `--orphan` flag) require at least this version.
const MIN_GIT_VERSION: (u32, u32, u32) = (2, 40, 0);

/// Parse a git version string like "git version 2.47.1" into (major, minor, patch).
///
/// Tolerates extra suffixes (e.g. "2.47.1.windows.1" or "2.39.3 (Apple Git-146)").
fn parse_git_version(version_output: &str) -> Option<(u32, u32, u32)> {
    // Expect first line to start with "git version "
    let line = version_output.lines().next()?;
    let version_str = line.strip_prefix("git version ")?;

    // Split on '.' and parse up to 3 numeric components
    let mut parts = version_str.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    // Patch may contain extra suffixes (e.g. "1 (Apple Git-146)") — take digits only
    let patch: u32 = parts
        .next()
        .and_then(|s| {
            let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .unwrap_or(0);

    Some((major, minor, patch))
}

/// Get the installed git version by running `git --version`.
///
/// Diagnostic carveout: the whole point of this check is to inspect the
/// user's installed git CLI binary. gix's compiled-in version is irrelevant
/// for the warn-if-old check.
#[must_use]
pub fn get_git_version() -> Option<(u32, u32, u32)> {
    let output = Command::new("git").arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_git_version(&stdout)
}

/// Emit a warning to stderr if the installed git version is below the minimum.
///
/// This is a no-op if git is not found or the version is at or above the minimum.
/// Intended to be called from `maw init` and other entry points as a soft check.
pub fn warn_git_version_if_old() {
    if let Some(version) = get_git_version()
        && version < MIN_GIT_VERSION
    {
        eprintln!(
            "WARNING: git {}.{}.{} detected; maw requires git {}.{}.{} or later. \
                 Some features may not work correctly.\n  \
                 Upgrade: https://git-scm.com/downloads",
            version.0,
            version.1,
            version.2,
            MIN_GIT_VERSION.0,
            MIN_GIT_VERSION.1,
            MIN_GIT_VERSION.2,
        );
    }
}

#[derive(Serialize)]
struct DoctorEnvelope {
    checks: Vec<DoctorCheck>,
    all_ok: bool,
    advice: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct DoctorCheck {
    name: String,
    status: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

fn print_check(check: &DoctorCheck) {
    let prefix = match check.status.as_str() {
        "ok" => "[OK]",
        "warn" => "[WARN]",
        "fail" => "[FAIL]",
        _ => "[???]",
    };
    println!("{} {}", prefix, check.message);
    if let Some(fix) = &check.fix {
        println!("       {fix}");
    }
}

/// Build the final summary line for `maw doctor` text output.
///
/// A run with only [WARN] checks (no [FAIL]) still exits 0, but printing the
/// same "Some checks failed." message as a real failure made green-ish runs
/// read as red (bn-34wr). Distinguish the three cases explicitly.
fn summary_line(checks: &[DoctorCheck], all_ok: bool) -> String {
    if all_ok {
        return "All checks passed!".to_string();
    }
    if checks.iter().any(|c| c.status == "fail") {
        return "Some checks failed. See above for details.".to_string();
    }
    let warnings = checks.iter().filter(|c| c.status == "warn").count();
    format!("{warnings} warning(s), no failures.")
}

#[allow(clippy::unnecessary_wraps)]
/// # Errors
///
/// Returns an error if repository checks or output serialization fail.
pub fn run(format: Option<OutputFormat>) -> Result<()> {
    run_with_repair(format, false)
}

/// Run all doctor checks (bn-1ieb).
///
/// When `repair = true`, attempt auto-fixes for checks with a known-safe
/// repair path. Currently the only such path is `ff_absorbable` epoch
/// drift, which is auto-advanced via
/// [`crate::workspace::epoch_drift::auto_advance_if_safe`] (the FF-absorb
/// safety predicate guarantees no in-flight workspace's diff3 base would
/// change). All other checks are run unchanged.
///
/// # Errors
///
/// Returns an error if output serialization fails. Individual check or
/// repair errors are reported in-band as `DoctorCheck` entries.
#[allow(clippy::unnecessary_wraps)]
pub fn run_with_repair(format: Option<OutputFormat>, repair: bool) -> Result<()> {
    let format = OutputFormat::resolve(format);
    let mut checks = Vec::new();

    checks.push(check_tool(
        "git",
        &["--version"],
        "https://git-scm.com/downloads",
    ));
    checks.push(check_git_version());

    let root = workspace::repo_root().ok();

    checks.push(check_manifold_initialized(root.as_deref()));
    checks.push(check_default_workspace(root.as_deref()));
    checks.push(check_lfs(root.as_deref()));
    checks.push(check_root_bare(root.as_deref()));
    checks.push(check_reserved_workspace_names(root.as_deref()));
    // State-coherence checks (ghost-working-copy, dangling-snapshots,
    // abandoned-with-snapshot, destroy-record-unpinned, stale-head-refs,
    // merge-state) are backed by the shared fsck invariant catalog so the
    // logic lives once (bn-1uot). Doctor runs only the fast `in_doctor`
    // subset; `maw fsck` runs the whole catalog.
    if let Some(root) = root.as_deref() {
        for delegation in crate::fsck::doctor_delegations(root) {
            checks.push(DoctorCheck {
                name: delegation.name,
                status: delegation.status,
                message: delegation.message,
                fix: delegation.fix,
            });
        }
    }
    if repair {
        // Try the auto-advance BEFORE the drift check so the check reflects
        // the post-repair state. Push a repair receipt so the user sees
        // exactly what was advanced.
        if let Some(receipt) = try_repair_epoch_drift(root.as_deref()) {
            checks.push(receipt);
        }
    }
    checks.push(check_epoch_drift(root.as_deref()));
    checks.push(check_epoch_lock(root.as_deref()));
    checks.push(check_git_head());
    if let Some(root) = root.as_deref() {
        checks.push(check_git_hook(root, repair));
    }

    let all_ok = checks.iter().all(|c| c.status == "ok");

    match format {
        OutputFormat::Json => {
            let envelope = DoctorEnvelope {
                checks,
                all_ok,
                advice: vec![],
            };
            println!("{}", format.serialize(&envelope)?);
        }
        OutputFormat::Text | OutputFormat::Pretty => {
            println!("maw doctor");
            println!("==========");
            println!();

            for check in &checks {
                print_check(check);
            }

            println!();
            println!("{}", summary_line(&checks, all_ok));
        }
    }

    Ok(())
}

/// Attempt the epoch auto-advance when safe (bn-1ieb). Returns a
/// `DoctorCheck` "receipt" entry only when a meaningful action was taken
/// (advance succeeded) or when the user explicitly asked to repair but
/// the drift was non-auto-fixable (so they see the structured "skipped:
/// reason" message). Returns `None` for the in-sync / epoch-unset cases
/// to avoid noise.
fn try_repair_epoch_drift(root: Option<&Path>) -> Option<DoctorCheck> {
    use crate::workspace::epoch_drift::{
        AutoAdvanceOutcome, AutoAdvanceSkip, auto_advance_if_safe,
    };

    let root = root?;
    // bn-qi5br: never repair on default settings; the epoch-drift check
    // reports the config error itself.
    let Ok(config) = crate::workspace::MawConfig::load(root) else {
        return Some(DoctorCheck {
            name: "epoch repair".to_string(),
            status: "warn".to_string(),
            message: "epoch repair: skipped — .maw.toml is invalid (see the epoch drift check)"
                .to_string(),
            fix: None,
        });
    };
    let branch = config.branch();
    let default_ws = config.default_workspace();

    match auto_advance_if_safe(root, branch, default_ws) {
        Ok(AutoAdvanceOutcome::Advanced {
            report,
            new_epoch_short,
        }) => Some(DoctorCheck {
            name: "epoch repair".to_string(),
            status: "ok".to_string(),
            message: format!(
                "epoch repair: advanced epoch {} → {} ({} commit(s) absorbed on branch '{}').",
                report.epoch_short, new_epoch_short, report.ff_commit_count, report.branch,
            ),
            fix: None,
        }),
        Ok(AutoAdvanceOutcome::NoOp {
            reason: AutoAdvanceSkip::InSync | AutoAdvanceSkip::EpochUnset,
        }) => None,
        Ok(AutoAdvanceOutcome::NoOp {
            reason: AutoAdvanceSkip::FfBlocked(report),
        }) => Some(DoctorCheck {
            name: "epoch repair".to_string(),
            status: "warn".to_string(),
            message: format!(
                "epoch repair: skipped — branch '{}' ahead by {} commit(s) but blocked by workspace(s): {}",
                report.branch,
                report.ff_commit_count,
                report.blocking_workspaces.join(", "),
            ),
            fix: Some(format!(
                "Resolve first: maw ws merge {} --into default --check",
                report
                    .blocking_workspaces
                    .first()
                    .map_or("<ws>", String::as_str),
            )),
        }),
        Ok(AutoAdvanceOutcome::NoOp {
            reason: AutoAdvanceSkip::MergeInProgress { phase },
        }) => Some(DoctorCheck {
            name: "epoch repair".to_string(),
            status: "warn".to_string(),
            message: format!(
                "epoch repair: skipped \u{2014} an unfinished `maw ws merge` left its journal \
                 behind (phase: {phase}); moving the epoch now would strand its recovery."
            ),
            fix: Some(format!(
                "Recover it first: {}",
                maw::merge::prepare::MERGE_RECOVER_CMD
            )),
        }),
        Ok(AutoAdvanceOutcome::NoOp {
            reason: AutoAdvanceSkip::Diverged(report),
        }) => Some(DoctorCheck {
            name: "epoch repair".to_string(),
            status: "fail".to_string(),
            message: format!(
                "epoch repair: refused — epoch ({}) and branch '{}' ({}) have forked; auto-advance unsafe.",
                report.epoch_short, report.branch, report.branch_short,
            ),
            fix: Some("Investigate with: git log --oneline --all".to_string()),
        }),
        Err(e) => Some(DoctorCheck {
            name: "epoch repair".to_string(),
            status: "warn".to_string(),
            message: format!("epoch repair: classify/advance failed ({e})"),
            fix: None,
        }),
    }
}

/// Diagnostic carveout: probes the user's installed `<name>` binary (here:
/// "git", "git-lfs", etc.) to surface its presence and version in `maw doctor`.
/// This is intentionally a subprocess: it's checking the external tool, not
/// performing a repo operation.
fn check_tool(name: &str, args: &[&str], install_url: &str) -> DoctorCheck {
    match Command::new(name).args(args).output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            let version = version.lines().next().unwrap_or("unknown").trim();
            DoctorCheck {
                name: name.to_string(),
                status: "ok".to_string(),
                message: format!("{name}: {version}"),
                fix: None,
            }
        }
        Ok(_) => DoctorCheck {
            name: name.to_string(),
            status: "fail".to_string(),
            message: format!("{name}: found but returned error"),
            fix: Some(format!("Install: {install_url}")),
        },
        Err(_) => DoctorCheck {
            name: name.to_string(),
            status: "fail".to_string(),
            message: format!("{name}: not found"),
            fix: Some(format!("Install: {install_url}")),
        },
    }
}

fn check_git_version() -> DoctorCheck {
    match get_git_version() {
        Some(version) if version >= MIN_GIT_VERSION => DoctorCheck {
            name: "git version".to_string(),
            status: "ok".to_string(),
            message: format!(
                "git version: {}.{}.{} (>= {}.{}.{})",
                version.0,
                version.1,
                version.2,
                MIN_GIT_VERSION.0,
                MIN_GIT_VERSION.1,
                MIN_GIT_VERSION.2
            ),
            fix: None,
        },
        Some(version) => DoctorCheck {
            name: "git version".to_string(),
            status: "warn".to_string(),
            message: format!(
                "git version: {}.{}.{} (minimum {}.{}.{} recommended)",
                version.0,
                version.1,
                version.2,
                MIN_GIT_VERSION.0,
                MIN_GIT_VERSION.1,
                MIN_GIT_VERSION.2
            ),
            fix: Some("Upgrade: https://git-scm.com/downloads".to_string()),
        },
        None => DoctorCheck {
            name: "git version".to_string(),
            status: "warn".to_string(),
            message: "git version: could not determine version".to_string(),
            fix: Some("Ensure git is installed: https://git-scm.com/downloads".to_string()),
        },
    }
}

/// The hook that warns after a commit (bn-25kuv). With `repair`, register it.
fn check_git_hook(root: &Path, repair: bool) -> DoctorCheck {
    use crate::git_hook::{NEEDS_GIT, SWITCH_OFF, State, register, state};
    let check = |status: &str, message: &str, fix: Option<String>| DoctorCheck {
        name: "git hook".to_string(),
        status: status.to_string(),
        message: format!("git hook: {message}"),
        fix,
    };
    let now = if repair {
        register(root)
            .map_err(|e| e.context("not registered"))
            .and_then(|_| state(root))
    } else {
        state(root)
    };
    let (major, minor, _) = NEEDS_GIT;
    match now {
        Ok(State::Off) => check("ok", "the warning after a commit is switched off", None),
        Ok(_) if get_git_version().is_some_and(|version| version < NEEDS_GIT) => check(
            "ok",
            &format!(
                "no warning after a commit that conflicts with main: that needs git \
                 {major}.{minor}. `maw exec` warns with any git"
            ),
            None,
        ),
        Ok(State::Registered) => check(
            "ok",
            &format!("git warns after a commit that conflicts with main (off: {SWITCH_OFF})"),
            None,
        ),
        Ok(State::Missing) => check(
            "warn",
            "git does not warn after a commit that conflicts with main",
            Some("Fix: maw doctor --repair  (the next `maw ws create` does it too)".to_string()),
        ),
        Ok(State::Other) => check(
            "warn",
            "hook.maw-conflicts.command in git's config is not the one of this maw",
            Some(
                "Check: git config --show-origin --get-all hook.maw-conflicts.command\n  \
                 Fix: maw doctor --repair  (sets the one of this maw)"
                    .to_string(),
            ),
        ),
        Err(e) => check("warn", &format!("{e:#}"), None),
    }
}

fn check_manifold_initialized(root: Option<&Path>) -> DoctorCheck {
    let Some(root) = root else {
        return DoctorCheck {
            name: "manifold metadata".to_string(),
            status: "warn".to_string(),
            message: "manifold metadata: could not determine repo root".to_string(),
            fix: None,
        };
    };

    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let manifold = flavor.manifold_dir(root);
    if manifold.exists() {
        let label = match flavor {
            maw_core::model::layout::LayoutFlavor::ConsolidatedMawDir => ".maw/manifold/",
            maw_core::model::layout::LayoutFlavor::V2WsRoot => ".manifold/",
        };
        DoctorCheck {
            name: "manifold metadata".to_string(),
            status: "ok".to_string(),
            message: format!("manifold metadata: {label} exists"),
            fix: None,
        }
    } else {
        DoctorCheck {
            name: "manifold metadata".to_string(),
            status: "fail".to_string(),
            message: format!(
                "manifold metadata: {} is missing",
                manifold.strip_prefix(root).unwrap_or(&manifold).display()
            ),
            fix: Some("Run: maw init".to_string()),
        }
    }
}

fn check_default_workspace(root: Option<&Path>) -> DoctorCheck {
    let Some(root) = root else {
        return DoctorCheck {
            name: "default workspace".to_string(),
            status: "warn".to_string(),
            message: "default workspace: could not determine repo root".to_string(),
            fix: None,
        };
    };

    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let default_ws = flavor.default_target_path(root, "default");

    // Consolidated layout: the root itself IS the default workspace; it
    // always exists (we're checking via the repo root), no worktree
    // registration is needed because the root is the primary worktree.
    if matches!(
        flavor,
        maw_core::model::layout::LayoutFlavor::ConsolidatedMawDir
    ) {
        return DoctorCheck {
            name: "default workspace".to_string(),
            status: "ok".to_string(),
            message: format!(
                "default workspace: consolidated layout — root checkout at {}",
                default_ws.display()
            ),
            fix: None,
        };
    }

    if !default_ws.exists() {
        return DoctorCheck {
            name: "default workspace".to_string(),
            status: "fail".to_string(),
            message: "default workspace: ws/default/ does not exist".to_string(),
            fix: Some("Run: maw init".to_string()),
        };
    }

    if !is_valid_default_worktree(root, &default_ws) {
        return DoctorCheck {
            name: "default workspace".to_string(),
            status: "fail".to_string(),
            message: "default workspace: ws/default/ exists but is not a registered git worktree"
                .to_string(),
            fix: Some("Fix: maw init (repairs default workspace registration)".to_string()),
        };
    }

    let has_files = std::fs::read_dir(&default_ws).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| !e.file_name().to_string_lossy().starts_with('.'))
    });

    if has_files {
        DoctorCheck {
            name: "default workspace".to_string(),
            status: "ok".to_string(),
            message: "default workspace: ws/default/ exists with source files".to_string(),
            fix: None,
        }
    } else {
        DoctorCheck {
            name: "default workspace".to_string(),
            status: "warn".to_string(),
            message: "default workspace: ws/default/ exists but appears empty".to_string(),
            fix: Some("Run: maw init".to_string()),
        }
    }
}

fn is_valid_default_worktree(root: &Path, default_ws: &Path) -> bool {
    if !is_inside_worktree(default_ws) {
        return false;
    }

    is_registered_worktree(root, default_ws)
}

/// Returns true if `path` resolves to a git work tree.
///
/// Replaces `git rev-parse --is-inside-work-tree`. We open the repo at
/// `path` (which walks parents) and confirm the discovered `.git` dir is a
/// linked-worktree gitdir or a non-bare repo — i.e. there is a real working
/// tree associated with the path. Bare repos have no gitdir distinct from
/// their root, so we fall back to checking that `path` resolves under a
/// listed worktree's directory.
fn is_inside_worktree(path: &Path) -> bool {
    use maw_git::GitRepo as _;

    // A linked worktree has a `.git` file that points at
    // <common-dir>/worktrees/<name>/. If `.git` exists at the path (as either
    // a file or directory), it's a working tree.
    if path.join(".git").exists() {
        return true;
    }
    // Fallback: ask the repo for its worktree list and check if `path` is in it.
    let Ok(canon) = std::fs::canonicalize(path) else {
        return false;
    };
    let Ok(repo) = maw_git::GixRepo::open(path) else {
        return false;
    };
    let Ok(worktrees) = repo.worktree_list() else {
        return false;
    };
    worktrees.iter().any(|wt| {
        let listed = std::fs::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone());
        listed == canon
    })
}

/// Returns true if `ws_path` is a registered worktree of the repo at `root`.
///
/// Uses `GitRepo::worktree_list` and compares canonicalized paths.
fn is_registered_worktree(root: &Path, ws_path: &Path) -> bool {
    use maw_git::GitRepo as _;

    let Ok(repo) = maw_git::GixRepo::open(root) else {
        return false;
    };
    let Ok(worktrees) = repo.worktree_list() else {
        return false;
    };

    let ws_path = std::fs::canonicalize(ws_path).unwrap_or_else(|_| ws_path.to_path_buf());
    worktrees.iter().any(|wt| {
        let listed = std::fs::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone());
        listed == ws_path
    })
}

fn check_root_bare(root: Option<&Path>) -> DoctorCheck {
    let Some(root) = root else {
        return DoctorCheck {
            name: "repo root".to_string(),
            status: "ok".to_string(),
            message: "repo root: could not check (no root)".to_string(),
            fix: None,
        };
    };

    // Consolidated layout: the root is intentionally a live checkout, so
    // "stray" project files are expected. Skip the bare-root strict check.
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    if matches!(
        flavor,
        maw_core::model::layout::LayoutFlavor::ConsolidatedMawDir
    ) {
        return DoctorCheck {
            name: "repo root".to_string(),
            status: "ok".to_string(),
            message: "repo root: consolidated layout (live checkout at root)".to_string(),
            fix: None,
        };
    }

    let stray = stray_root_entries(root);
    if stray.is_empty() {
        DoctorCheck {
            name: "repo root".to_string(),
            status: "ok".to_string(),
            message: "repo root: bare (no source files)".to_string(),
            fix: None,
        }
    } else {
        DoctorCheck {
            name: "repo root".to_string(),
            status: "fail".to_string(),
            message: format!(
                "repo root: {} unexpected file(s)/dir(s) — should be bare: {}",
                stray.len(),
                stray.join(", ")
            ),
            fix: Some("Fix: maw init (moves project files) or move/remove manually".to_string()),
        }
    }
}

const BARE_ROOT_ALLOWED: &[&str] = &[".git", ".manifold", ".maw", "repo.git", "ws"];

#[must_use]
pub fn stray_root_entries(root: &Path) -> Vec<String> {
    // Layout-aware: in the consolidated `.maw/` layout the repo root IS the
    // live default checkout, so every project file there is expected — nothing
    // is "stray". Only the bare/v2 layout keeps root metadata-only, where this
    // check applies. Without this guard `maw status` (which calls this directly)
    // reports every source file as a "Root extra" after `maw migrate` (bn-2h3g).
    // `maw doctor`'s repo-root check guards separately; this makes the guard
    // hold for every caller.
    if matches!(
        maw_core::model::layout::LayoutFlavor::detect_with_env(root),
        maw_core::model::layout::LayoutFlavor::ConsolidatedMawDir
    ) {
        return Vec::new();
    }

    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if BARE_ROOT_ALLOWED.contains(&name.as_str()) {
                None
            } else {
                Some(name)
            }
        })
        .collect()
}

/// Warn about workspaces whose names are now reserved (bn-asqh7).
///
/// Older maw accepted `maw ws create undo` (and `epoch-delta`). An `undo`
/// workspace's destroy pins share `refs/manifold/recovery/undo/` with
/// `maw undo`'s pins; gc then keeps every pin there (it cannot tell them
/// apart while the workspace exists), so nothing is lost, but the name should
/// go. Live workspaces and (for `undo`) destroyed ones with destroy records
/// are reported with a rename hint. Quarantine names are maw's own and are
/// not reported.
fn check_reserved_workspace_names(root: Option<&Path>) -> DoctorCheck {
    let Some(root) = root else {
        return reserved_names_check(&[], &[]);
    };
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let mut live: Vec<String> = std::fs::read_dir(flavor.workspaces_dir(root))
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| is_reserved_legacy_name(n))
                .collect()
        })
        .unwrap_or_default();
    live.sort();
    // bn-1axaz: `(name, restored)`: whether the `<name>-work` workspace the
    // hint restores into already exists (the records outlive the rename).
    let destroyed: Vec<(String, bool)> = workspace::destroy_record::list_destroyed_workspaces(root)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n == maw_core::model::types::WorkspaceId::UNDO_PIN_NAMESPACE)
        .filter(|n| !live.contains(n))
        .map(|n| {
            let restored = flavor.workspace_path(root, &format!("{n}-work")).exists();
            (n, restored)
        })
        .collect();
    reserved_names_check(&live, &destroyed)
}

/// A name that parses as an existing workspace id but may no longer be
/// created because it is reserved for a synthetic side or `maw undo` pins.
fn is_reserved_legacy_name(name: &str) -> bool {
    use maw_core::model::types::{WorkspaceId, WorkspaceNameRule};
    WorkspaceId::check_name_bytes(name.as_bytes()).is_ok()
        && matches!(
            WorkspaceId::check_create_name_bytes(name.as_bytes()),
            Err(WorkspaceNameRule::Reserved | WorkspaceNameRule::ReservedUndo)
        )
}

/// Pure core of [`check_reserved_workspace_names`].
fn reserved_names_check(live: &[String], destroyed_undo: &[(String, bool)]) -> DoctorCheck {
    let name = "reserved workspace names".to_string();
    if live.is_empty() && destroyed_undo.is_empty() {
        return DoctorCheck {
            name,
            status: "ok".to_string(),
            message: "reserved workspace names: none in use".to_string(),
            fix: None,
        };
    }
    let why = |ws: &str| {
        if ws == maw_core::model::types::WorkspaceId::UNDO_PIN_NAMESPACE {
            format!(
                "its recovery snapshots share refs/manifold/recovery/{ws}/ with `maw undo` pins, \
                 so gc keeps them all"
            )
        } else {
            "the merge engine uses it for the synthetic stale-workspace side".to_string()
        }
    };
    let mut parts = Vec::new();
    let mut fixes = Vec::new();
    for ws in live {
        parts.push(format!(
            "workspace '{ws}' uses a reserved name ({})",
            why(ws)
        ));
        fixes.push(format!(
            "maw ws destroy {ws} --force && maw ws recover {ws} --to {ws}-work"
        ));
    }
    for (ws, restored) in destroyed_undo {
        // bn-1axaz: with no live `undo` workspace, gc ages these snapshots
        // like any destroyed workspace's (only a pending redo's pin is kept),
        // so "gc keeps them all" would be false here.
        parts.push(format!(
            "destroyed workspace '{ws}' has destroy records under a reserved name (its \
             recovery snapshots share refs/manifold/recovery/{ws}/ with `maw undo` pins)"
        ));
        if *restored {
            // Re-running the recover would fail: `{ws}-work` exists.
            fixes.push(format!(
                "already restored as '{ws}-work'; nothing to run (the records clear when \
                 `maw gc --recovery-snapshots` sweeps their snapshots)"
            ));
        } else {
            fixes.push(format!("maw ws recover {ws} --to {ws}-work"));
        }
    }
    DoctorCheck {
        name,
        status: "warn".to_string(),
        message: format!("reserved workspace names: {}", parts.join("; ")),
        fix: Some(format!("Rename: {}", fixes.join("  |  "))),
    }
}

/// Report the repo-level epoch lock state (bn-13rc). Informational only —
/// always `ok`. Names who currently holds the single-writer epoch lock (if
/// anyone) so an operator can see why a mutation might be waiting, and
/// distinguishes a live holder from stale metadata left by a crashed process
/// (the flock, not the file content, is ground truth).
fn check_epoch_lock(root: Option<&Path>) -> DoctorCheck {
    let name = "epoch-lock".to_string();
    let Some(root) = root else {
        return DoctorCheck {
            name,
            status: "ok".to_string(),
            message: "epoch-lock: could not check (no root)".to_string(),
            fix: None,
        };
    };

    let status = crate::epoch_lock::inspect(root);
    let message = if status.held {
        let who = status
            .holder
            .map_or_else(|| "an unknown process".to_string(), |h| h.describe());
        format!("epoch-lock: held by {who}")
    } else if let Some(prev) = status.holder {
        format!("epoch-lock: free (last held by {})", prev.describe())
    } else {
        "epoch-lock: free".to_string()
    };

    DoctorCheck {
        name,
        status: "ok".to_string(),
        message,
        fix: None,
    }
}

/// Detect drift between `refs/manifold/epoch/current` and the configured
/// branch HEAD (bn-1ieb / SG4 `epoch_sync_required` mitigation).
///
/// This is the proactive surface for the `epoch_sync_required` friction
/// cluster: when an agent runs `maw doctor` (or any tool that invokes the
/// check), drift is named with the exact recovery verb instead of waiting
/// for a downstream `maw ws merge` to fail with "Target branch has
/// diverged".
///
/// Status mapping:
/// - `in_sync` → `[OK]` "epoch is in sync".
/// - `ff_absorbable` → `[WARN]` "branch ahead of epoch by N commit(s);
///   safe to advance" + fix hint `maw epoch sync`.
/// - `ff_blocked` → `[WARN]` "blocked by uncommitted changes in ...";
///   the merge will absorb once they are committed or stashed.
/// - `diverged` → `[FAIL]` "epoch and branch have forked".
///
/// `warn` (not `fail`) for the auto-advanceable case because the system is
/// not broken — the next `maw ws merge` would absorb it transparently via
/// the existing FF-absorb path. The check exists to short-circuit the
/// agent's discovery cost; the architectural auto-advance is still doing
/// most of the work.
fn check_epoch_drift(root: Option<&Path>) -> DoctorCheck {
    use crate::workspace::epoch_drift::{EpochDriftKind, classify_drift};

    let name = "epoch drift".to_string();

    let Some(root) = root else {
        return DoctorCheck {
            name,
            status: "ok".to_string(),
            message: "epoch drift: could not check (no root)".to_string(),
            fix: None,
        };
    };

    // bn-qi5br: an invalid .maw.toml is a failure to report, not an "ok".
    let config = match crate::workspace::MawConfig::load(root) {
        Ok(config) => config,
        Err(e) => {
            return DoctorCheck {
                name,
                status: "fail".to_string(),
                message: format!("epoch drift: could not check — {e}"),
                fix: Some(
                    "Correct .maw.toml (the parse error above names the line), then re-run: maw doctor"
                        .to_string(),
                ),
            };
        }
    };
    let branch = config.branch();

    let report = match classify_drift(root, branch) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return DoctorCheck {
                name,
                status: "ok".to_string(),
                message: "epoch drift: epoch ref not set (run `maw init`)".to_string(),
                fix: None,
            };
        }
        Err(e) => {
            return DoctorCheck {
                name,
                status: "warn".to_string(),
                message: format!("epoch drift: could not classify drift ({e})"),
                fix: None,
            };
        }
    };

    match report.kind {
        EpochDriftKind::InSync => DoctorCheck {
            name,
            status: "ok".to_string(),
            message: format!(
                "epoch drift: in sync ({} == '{branch}')",
                report.epoch_short
            ),
            fix: None,
        },
        EpochDriftKind::FfAbsorbable => DoctorCheck {
            name,
            status: "warn".to_string(),
            message: format!(
                "epoch drift: branch '{branch}' is {} commit(s) ahead of epoch \
                 ({} → {}); safe to auto-advance.",
                report.ff_commit_count, report.epoch_short, report.branch_short,
            ),
            fix: Some("Fix: maw epoch sync".to_string()),
        },
        EpochDriftKind::FfBlocked => DoctorCheck {
            name,
            status: "warn".to_string(),
            message: format!(
                "epoch drift: branch '{branch}' is {} commit(s) ahead of epoch \
                 ({} → {}), blocked by uncommitted changes in {}. The next \
                 `maw ws merge` absorbs the commits once they are committed or stashed.",
                report.ff_commit_count,
                report.epoch_short,
                report.branch_short,
                report.blocking_workspaces.join(", "),
            ),
            fix: Some(
                "Fix: maw exec default -- git status  (commit or stash the changes, then retry)"
                    .to_string(),
            ),
        },
        EpochDriftKind::Diverged => DoctorCheck {
            name,
            status: "fail".to_string(),
            message: format!(
                "epoch drift: epoch ({}) and branch '{branch}' ({}) have forked. \
                 Manual recovery required — auto-advance is unsafe.",
                report.epoch_short, report.branch_short,
            ),
            fix: Some(
                "Fix: investigate with `git log --oneline --all`; \
                       reset branch or epoch ref deliberately."
                    .to_string(),
            ),
        },
    }
}

/// What to do about a default workspace that is not on its branch: `None` if it
/// is (bn-1ltm7). `git symbolic-ref` or a reset there would drop its commits and
/// leave its files as edits that take back what the branch has.
fn default_workspace_off_branch(root: &Path) -> Option<DoctorCheck> {
    use crate::workspace::off_branch;
    let config = crate::workspace::MawConfig::load(root).ok()?;
    let branch = config.branch();
    let name = config.default_workspace();
    let layout = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let path = layout.default_target_path(root, name);
    let tip = maw_core::refs::read_ref(root, &format!("refs/heads/{branch}")).ok()??;
    let head = off_branch::head(&path).ok()??;
    if head.branch.as_deref() == Some(branch) {
        return None;
    }
    let check = |status: &str, message: String, fix: Option<String>| {
        Some(DoctorCheck {
            name: "git HEAD".to_string(),
            status: status.to_string(),
            message: format!("git HEAD: {message}"),
            fix,
        })
    };
    match off_branch::find(&path, tip.as_str()) {
        Ok(Some(off)) => check("fail", off.describe(&path, name, branch), None),
        // Normal in the old layout before the first merge.
        Ok(None) if path != root => None,
        // The next merge brings it to the branch.
        Ok(None) => check(
            "warn",
            format!("workspace '{name}' is not on '{branch}'"),
            Some(format!(
                "Fix: {}",
                off_branch::git_command(&path, &["switch", branch])
            )),
        ),
        Err(e) => check("fail", format!("{e:#}"), None),
    }
}

fn check_git_head() -> DoctorCheck {
    if let Ok(root) = crate::workspace::repo_root()
        && let Some(check) = default_workspace_off_branch(&root)
    {
        return check;
    }
    // Read the HEAD file directly to determine if it's symbolic. A symbolic
    // HEAD has the form "ref: refs/heads/<branch>\n"; a detached HEAD contains
    // only an OID. We read the common-dir HEAD because that's the canonical
    // location for the maw bare repo's branch pointer.
    let head_ref_name = crate::workspace::repo_root()
        .ok()
        .and_then(|root| read_symbolic_head_target(&root));

    head_ref_name.map_or_else(
        || {
            let root = crate::workspace::repo_root().unwrap_or_else(|_| ".".into());
            let branch = crate::workspace::MawConfig::load_or_warn(&root)
                .branch()
                .to_string();
            DoctorCheck {
                name: "git HEAD".to_string(),
                status: "fail".to_string(),
                message: "git HEAD: detached (git log may be stale)".to_string(),
                fix: Some(format!(
                    "Fix: git symbolic-ref HEAD refs/heads/{branch}  (or run: maw init)"
                )),
            }
        },
        |name| DoctorCheck {
            name: "git HEAD".to_string(),
            status: "ok".to_string(),
            message: format!("git HEAD: {name}"),
            fix: None,
        },
    )
}

/// Returns the symbolic ref target of HEAD (e.g. `refs/heads/main`), or `None`
/// if HEAD is detached or cannot be read.
///
/// Open the repo via gix so we honour the same common-dir discovery that
/// `git symbolic-ref HEAD` uses (worktrees, repo.git layout, etc.).
fn read_symbolic_head_target(root: &Path) -> Option<String> {
    let repo = maw_git::GixRepo::open(root).ok()?;
    let head_path = repo.common_dir().join("HEAD");
    let content = std::fs::read_to_string(&head_path).ok()?;
    let target = content.trim().strip_prefix("ref:")?;
    Some(format!("ref: {}", target.trim()))
}

// ---------------------------------------------------------------------------
// LFS check
// ---------------------------------------------------------------------------

#[cfg(not(feature = "lfs"))]
fn check_lfs(_root: Option<&Path>) -> DoctorCheck {
    DoctorCheck {
        name: "lfs".to_string(),
        status: "ok".to_string(),
        message: "lfs: feature disabled".to_string(),
        fix: None,
    }
}

#[cfg(feature = "lfs")]
fn check_lfs(root: Option<&Path>) -> DoctorCheck {
    let Some(root) = root else {
        return DoctorCheck {
            name: "lfs".to_string(),
            status: "ok".to_string(),
            message: "lfs: could not determine repo root".to_string(),
            fix: None,
        };
    };

    check_lfs_in(root)
}

#[cfg(feature = "lfs")]
fn check_lfs_in(root: &Path) -> DoctorCheck {
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let ws_root = flavor.workspaces_dir(root);
    if !has_any_gitattributes(&ws_root) {
        return DoctorCheck {
            name: "lfs".to_string(),
            status: "ok".to_string(),
            message: "lfs: no LFS tracked patterns".to_string(),
            fix: None,
        };
    }

    // Count objects in .git/lfs/objects/
    let object_count = count_lfs_objects(&root.join(".git").join("lfs").join("objects"));

    let mut workspaces = 0usize;
    let mut files_checked = 0usize;
    let mut stubs: Vec<String> = Vec::new();

    let Ok(entries) = std::fs::read_dir(&ws_root) else {
        return DoctorCheck {
            name: "lfs".to_string(),
            status: "ok".to_string(),
            message: "lfs: could not read ws/".to_string(),
            fix: None,
        };
    };

    for entry in entries.flatten() {
        let ws_path = entry.path();
        if !ws_path.is_dir() {
            continue;
        }
        let ws_name = entry.file_name().to_string_lossy().to_string();
        workspaces += 1;

        let Ok(matcher) = maw_lfs::AttrsMatcher::from_workdir(&ws_path) else {
            continue;
        };

        scan_for_stubs(
            &ws_path,
            &ws_path,
            &matcher,
            &mut files_checked,
            &mut stubs,
            &ws_name,
        );
    }

    let stub_count = stubs.len();
    if stub_count == 0 {
        DoctorCheck {
            name: "lfs".to_string(),
            status: "ok".to_string(),
            message: format!(
                "lfs: {workspaces} workspace(s) healthy, {files_checked} LFS files checked, \
                 {object_count} object(s) in store"
            ),
            fix: None,
        }
    } else {
        let sample: Vec<String> = stubs.iter().take(5).cloned().collect();
        DoctorCheck {
            name: "lfs".to_string(),
            status: "warn".to_string(),
            message: format!(
                "lfs: {stub_count} pointer stub(s) detected (corrupted checkout), \
                 {object_count} object(s) in store: {}",
                sample.join(", ")
            ),
            fix: Some(
                "Run `maw ws sync <name>` on each stale workspace, or recreate the workspace."
                    .to_string(),
            ),
        }
    }
}

#[cfg(feature = "lfs")]
fn has_any_gitattributes(ws_root: &Path) -> bool {
    fn walk(dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".git" || name_str == ".manifold" {
                continue;
            }
            if path.is_file() && name_str == ".gitattributes" {
                return true;
            }
            if path.is_dir() && walk(&path) {
                return true;
            }
        }
        false
    }
    walk(ws_root)
}

#[cfg(feature = "lfs")]
fn count_lfs_objects(dir: &Path) -> usize {
    fn walk(dir: &Path, count: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, count);
            } else if path.is_file() {
                *count += 1;
            }
        }
    }
    let mut count = 0;
    walk(dir, &mut count);
    count
}

#[cfg(feature = "lfs")]
fn scan_for_stubs(
    ws_root: &Path,
    dir: &Path,
    matcher: &maw_lfs::AttrsMatcher,
    files_checked: &mut usize,
    stubs: &mut Vec<String>,
    ws_name: &str,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == ".manifold" {
            continue;
        }
        if path.is_dir() {
            scan_for_stubs(ws_root, &path, matcher, files_checked, stubs, ws_name);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Ok(meta) = path.metadata() else { continue };
        if meta.len() > 1024 {
            continue;
        }
        let Ok(rel) = path.strip_prefix(ws_root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if !matcher.is_lfs(&rel_str) {
            continue;
        }
        *files_checked += 1;
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        // bn-hcbc8: a stub is anything git-lfs smudge would have replaced.
        if maw_lfs::git_lfs_decode(&bytes).is_some_and(|p| p.size > 0) {
            stubs.push(format!("{ws_name}/{rel_str}"));
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn check(status: &str) -> DoctorCheck {
        DoctorCheck {
            name: "x".to_string(),
            status: status.to_string(),
            message: "x: message".to_string(),
            fix: None,
        }
    }

    // bn-asqh7
    #[test]
    fn reserved_names_check_flags_undo_and_epoch_delta_only() {
        assert!(is_reserved_legacy_name("undo"));
        assert!(is_reserved_legacy_name("epoch-delta"));
        assert!(!is_reserved_legacy_name("undo-work"));
        assert!(!is_reserved_legacy_name("merge-quarantine-abc123def456"));
        assert!(!is_reserved_legacy_name("default"));
        assert!(!is_reserved_legacy_name(".hidden"));

        assert_eq!(reserved_names_check(&[], &[]).status, "ok");
        let c = reserved_names_check(&["undo".to_string()], &[]);
        assert_eq!(c.status, "warn");
        assert!(c.message.contains("maw undo"), "{}", c.message);
        let fix = c.fix.expect("fix");
        assert!(fix.contains("maw ws recover undo --to undo-work"), "{fix}");
        let c = reserved_names_check(&[], &[("undo".to_string(), false)]);
        assert!(c.message.contains("destroy record"), "{}", c.message);
        // bn-1axaz: no live `undo` workspace, so gc does NOT keep them all;
        // once restored, the hint does not repeat the (now failing) recover.
        assert!(!c.message.contains("gc keeps them all"), "{}", c.message);
        assert!(
            c.fix
                .as_deref()
                .unwrap_or_default()
                .contains("maw ws recover undo --to undo-work")
        );
        let c = reserved_names_check(&[], &[("undo".to_string(), true)]);
        let fix = c.fix.expect("fix");
        assert!(!fix.contains("maw ws recover"), "{fix}");
        assert!(fix.contains("already restored as 'undo-work'"), "{fix}");
    }

    #[test]
    fn summary_line_all_ok() {
        let checks = vec![check("ok"), check("ok")];
        assert_eq!(summary_line(&checks, true), "All checks passed!");
    }

    #[test]
    fn summary_line_warnings_only_does_not_say_failed() {
        // bn-34wr: a run with only [WARN] lines (no [FAIL]) must not print
        // "Some checks failed." — it exits 0 and shouldn't read as red.
        let checks = vec![check("ok"), check("warn"), check("warn")];
        assert_eq!(summary_line(&checks, false), "2 warning(s), no failures.");
    }

    #[test]
    fn summary_line_single_warning_is_not_pluralized_specially() {
        let checks = vec![check("warn")];
        assert_eq!(summary_line(&checks, false), "1 warning(s), no failures.");
    }

    #[test]
    fn summary_line_failure_present_keeps_current_message() {
        let checks = vec![check("ok"), check("warn"), check("fail")];
        assert_eq!(
            summary_line(&checks, false),
            "Some checks failed. See above for details."
        );
    }

    #[test]
    fn stray_root_entries_flags_project_dotfiles() {
        let tmp = tempfile::tempdir().expect("operation should succeed");
        let root = tmp.path();
        std::fs::write(root.join(".git"), "gitdir: repo.git\n").expect("operation should succeed");
        std::fs::create_dir_all(root.join(".manifold")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("repo.git")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("ws")).expect("operation should succeed");
        std::fs::create_dir_all(root.join(".bones")).expect("operation should succeed");
        std::fs::create_dir_all(root.join("notes")).expect("operation should succeed");

        let mut stray = stray_root_entries(root);
        stray.sort();

        assert_eq!(stray, [".bones", "notes"]);
    }

    /// bn-2h3g: in the consolidated `.maw/` layout the root is the live
    /// default checkout, so project files there are NOT stray. `maw status`
    /// calls `stray_root_entries` directly; without the layout guard it
    /// reported every source file as a "Root extra" after `maw migrate`.
    #[test]
    fn stray_root_entries_empty_in_consolidated_layout() {
        let tmp = tempfile::tempdir().expect("operation should succeed");
        let root = tmp.path();
        // `.maw/manifold/` presence => ConsolidatedMawDir per detect_with_env.
        std::fs::create_dir_all(root.join(".maw").join("manifold"))
            .expect("operation should succeed");
        std::fs::create_dir_all(root.join("crates")).expect("operation should succeed");
        std::fs::write(root.join("Cargo.toml"), "").expect("operation should succeed");
        std::fs::write(root.join("AGENTS.md"), "").expect("operation should succeed");

        assert!(
            stray_root_entries(root).is_empty(),
            "consolidated layout root is a live checkout — nothing is stray"
        );
    }

    #[test]
    fn parse_standard_git_version() {
        assert_eq!(parse_git_version("git version 2.47.1"), Some((2, 47, 1)));
    }

    #[test]
    fn parse_git_version_two_components() {
        // Some distributions emit "git version 2.40" with no patch
        assert_eq!(parse_git_version("git version 2.40"), Some((2, 40, 0)));
    }

    #[test]
    fn parse_git_version_with_suffix() {
        // macOS Apple Git
        assert_eq!(
            parse_git_version("git version 2.39.3 (Apple Git-146)"),
            Some((2, 39, 3))
        );
    }

    #[test]
    fn parse_git_version_windows() {
        assert_eq!(
            parse_git_version("git version 2.43.0.windows.1"),
            Some((2, 43, 0))
        );
    }

    #[test]
    fn parse_git_version_multiline() {
        // Only the first line matters
        assert_eq!(
            parse_git_version("git version 2.45.2\nsome extra info"),
            Some((2, 45, 2))
        );
    }

    #[test]
    fn parse_git_version_invalid() {
        assert_eq!(parse_git_version("not git output"), None);
        assert_eq!(parse_git_version(""), None);
        assert_eq!(parse_git_version("git version "), None);
        assert_eq!(parse_git_version("git version abc.def.ghi"), None);
    }

    #[test]
    fn version_comparison_at_minimum() {
        let v = (2, 40, 0);
        assert!(v >= MIN_GIT_VERSION);
    }

    #[test]
    fn version_comparison_above_minimum() {
        let v = (2, 47, 1);
        assert!(v >= MIN_GIT_VERSION);
    }

    #[test]
    fn version_comparison_below_minimum() {
        let v = (2, 39, 3);
        assert!(v < MIN_GIT_VERSION);
    }

    #[test]
    fn version_comparison_major_below() {
        let v = (1, 99, 99);
        assert!(v < MIN_GIT_VERSION);
    }

    #[test]
    fn version_comparison_major_above() {
        let v = (3, 0, 0);
        assert!(v >= MIN_GIT_VERSION);
    }

    #[cfg(feature = "lfs")]
    #[test]
    fn check_lfs_detects_pointer_stub() {
        let tmp = tempfile::tempdir().expect("operation should succeed");
        let root = tmp.path();
        let ws_default = root.join("ws").join("default");
        std::fs::create_dir_all(&ws_default).expect("operation should succeed");
        std::fs::write(
            ws_default.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .expect("operation should succeed");
        let pointer = "version https://git-lfs.github.com/spec/v1\n\
                       oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
                       size 12345\n";
        std::fs::write(ws_default.join("hero.bin"), pointer).expect("operation should succeed");

        let check = check_lfs(Some(root));
        assert_eq!(check.status, "warn", "got: {}", check.message);
        assert!(
            check.message.contains("pointer stub"),
            "message: {}",
            check.message
        );
        assert!(
            check.message.contains("default/hero.bin"),
            "message: {}",
            check.message
        );
        assert!(check.fix.is_some());
    }

    #[cfg(feature = "lfs")]
    #[test]
    fn check_lfs_no_gitattributes_is_ok() {
        let tmp = tempfile::tempdir().expect("operation should succeed");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("ws").join("default")).expect("operation should succeed");
        let check = check_lfs(Some(root));
        assert_eq!(check.status, "ok");
        assert!(check.message.contains("no LFS tracked patterns"));
    }

    #[cfg(feature = "lfs")]
    #[test]
    fn check_lfs_healthy_workspace() {
        let tmp = tempfile::tempdir().expect("operation should succeed");
        let root = tmp.path();
        let ws_default = root.join("ws").join("default");
        std::fs::create_dir_all(&ws_default).expect("operation should succeed");
        std::fs::write(
            ws_default.join(".gitattributes"),
            "*.bin filter=lfs -text\n",
        )
        .expect("operation should succeed");
        // A non-pointer (real binary content) file
        std::fs::write(ws_default.join("real.bin"), vec![0u8; 2048])
            .expect("operation should succeed");
        let check = check_lfs(Some(root));
        assert_eq!(check.status, "ok", "message: {}", check.message);
        assert!(check.message.contains("healthy"));
    }

    /// bn-1ieb: end-to-end doctor coverage for the `epoch_sync_required`
    /// mitigation. `check_epoch_drift` must surface the structured warning
    /// (status=warn, fix=maw epoch sync) for a real ff-absorbable drift —
    /// agents reading doctor output thus get the exact recovery verb
    /// without having to run a separate merge attempt to discover it.
    #[test]
    fn check_epoch_drift_warns_for_ff_absorbable_state() {
        let (dir, root, _epoch0) = maw_git::test_support::init_test_repo_with_commit();
        let _ = dir;

        // Set up manifold metadata + epoch ref pointing at the initial
        // commit; advance branch HEAD by 2 commits without advancing epoch.
        std::fs::create_dir_all(root.join(".manifold/epochs")).expect("mkdir manifold");
        let epoch0 = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);
        let epoch0 = epoch0.trim();
        maw_core::refs::write_epoch_current(
            &root,
            &maw_core::model::types::GitOid::new(epoch0).expect("oid"),
        )
        .expect("write epoch_current");

        std::fs::write(root.join("ff1.txt"), "ff1").expect("write");
        let _ = maw_git::test_support::commit_all(&root, "ff1");
        std::fs::write(root.join("ff2.txt"), "ff2").expect("write");
        let _ = maw_git::test_support::commit_all(&root, "ff2");

        let check = check_epoch_drift(Some(&root));
        assert_eq!(
            check.status, "warn",
            "ff-absorbable drift must surface as [WARN], got: {check:?}"
        );
        assert!(
            check.message.contains("ahead of epoch"),
            "message must name the drift direction: {}",
            check.message
        );
        // The fix string is the load-bearing signal for the agent —
        // hardcode the exact verb the friction cluster names.
        let fix = check.fix.as_deref().unwrap_or("");
        assert!(
            fix.contains("maw epoch sync"),
            "fix must recommend `maw epoch sync` verbatim, got: {fix}"
        );
    }

    /// bn-1ieb: in-sync state must NOT raise a doctor warning (no false
    /// positives — otherwise the check becomes noise and agents start
    /// ignoring it).
    #[test]
    fn check_epoch_drift_ok_when_in_sync() {
        let (dir, root, _oid) = maw_git::test_support::init_test_repo_with_commit();
        let _ = dir;
        std::fs::create_dir_all(root.join(".manifold/epochs")).expect("mkdir manifold");
        let head = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);
        let head = head.trim();
        maw_core::refs::write_epoch_current(
            &root,
            &maw_core::model::types::GitOid::new(head).expect("oid"),
        )
        .expect("write epoch_current");

        let check = check_epoch_drift(Some(&root));
        assert_eq!(check.status, "ok", "in-sync must be [OK]: {check:?}");
        assert!(check.fix.is_none(), "no fix needed when in sync");
    }

    /// bn-1ieb: when the epoch ref has never been set (pre-`maw init`),
    /// the check is informational, not a fail — `check_manifold_initialized`
    /// owns that diagnosis.
    #[test]
    fn check_epoch_drift_ok_when_epoch_unset() {
        let (dir, root, _oid) = maw_git::test_support::init_test_repo_with_commit();
        let _ = dir;
        // Deliberately do NOT write epoch_current.
        let check = check_epoch_drift(Some(&root));
        assert_eq!(
            check.status, "ok",
            "epoch-unset should not raise here: {check:?}"
        );
        assert!(
            check.message.contains("not set") || check.message.contains("unset"),
            "message should name the unset state: {}",
            check.message
        );
    }
}
