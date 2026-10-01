//! bn-2r4s3: a merge into a DIRTY target deleted every empty untracked
//! directory in it.
//!
//! When the target workspace (the repo root on the consolidated layout) has
//! uncommitted changes, the update snapshots them, cleans the worktree, checks
//! the merged tree out and replays the snapshot. The clean was `git clean
//! -fd`, which removes untracked directories, and a git snapshot cannot hold
//! an empty directory, so the replay never brought them back. A user's (or a
//! concurrent build's) empty scratch directories vanished on any merge over a
//! dirty trunk.
//!
//! The clean may only remove the untracked FILES the snapshot captured (and
//! the directories their removal leaves empty); empty directories the user
//! had stay in place, through the live path, the crash-resume path and the
//! snapshot-failed fallback.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MAW: &str = env!("CARGO_BIN_EXE_maw");

fn git_quiet(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn maw_raw(dir: &Path, args: &[&str], fp: Option<&str>) -> Output {
    let mut cmd = Command::new(MAW);
    cmd.current_dir(dir).args(args).env_remove("MAW_FP");
    if let Some(spec) = fp {
        cmd.env("MAW_FP", spec);
    }
    cmd.output().expect("run maw")
}

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn maw(dir: &Path, args: &[&str]) -> String {
    let out = maw_raw(dir, args, None);
    assert!(
        out.status.success(),
        "maw {args:?} failed:\n{}",
        combined(&out)
    );
    combined(&out)
}

fn ws_path(root: &Path, name: &str) -> PathBuf {
    root.join(".maw/workspaces").join(name)
}

/// Empty directories that no merge has any business removing.
const KEEP_EMPTY: [&str; 5] = [
    "emptytop",
    "deep/a/b",
    "src/empty_in_tracked",
    "newdir/emptysub",
    "target/n/e",
];

/// Consolidated repo with tracked `base.txt`, `src/s.txt`, an ignored
/// `target/`, and workspace `w` that commits `new.txt`. The root then gets
/// the [`KEEP_EMPTY`] directories, an untracked `newdir/f.txt` (in an
/// untracked directory), an ignored `target/out.bin` and an uncommitted edit
/// of `base.txt` so the update takes the snapshot + clean path.
fn setup(root: &Path) {
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join(".gitignore"), "target/\n").expect("io");
    std::fs::write(root.join("base.txt"), "base\n").expect("io");
    std::fs::create_dir_all(root.join("src")).expect("io");
    std::fs::write(root.join("src/s.txt"), "s\n").expect("io");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    let porcelain = Command::new("git")
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .expect("git status");
    if !porcelain.stdout.is_empty() {
        git_quiet(root, &["commit", "-m", "maw config"]);
        maw(root, &["epoch", "sync"]);
    }
    maw(root, &["ws", "create", "w", "--from", "main"]);
    let w = ws_path(root, "w");
    std::fs::write(w.join("new.txt"), "new\n").expect("io");
    maw(root, &["exec", "w", "--", "git", "add", "-A"]);
    maw(
        root,
        &["exec", "w", "--", "git", "commit", "-m", "feat: new"],
    );

    for d in KEEP_EMPTY {
        std::fs::create_dir_all(root.join(d)).expect("io");
    }
    std::fs::write(root.join("newdir/f.txt"), "untracked user file\n").expect("io");
    std::fs::write(root.join("target/out.bin"), "build output\n").expect("io");
    std::fs::write(root.join("base.txt"), "base\ndirty\n").expect("io");
}

fn merge_w(root: &Path, fp: Option<&str>) -> Output {
    maw_raw(
        root,
        &[
            "ws",
            "merge",
            "w",
            "--into",
            "default",
            "--destroy",
            "--message",
            "merge w",
        ],
        fp,
    )
}

fn assert_target_state(root: &Path, context: &str) {
    for d in KEEP_EMPTY {
        assert!(
            root.join(d).is_dir(),
            "{context}: empty untracked dir `{d}` was deleted (bn-2r4s3)"
        );
    }
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap_or_default();
    assert_eq!(
        read("base.txt"),
        "base\ndirty\n",
        "{context}: dirty edit lost"
    );
    assert_eq!(
        read("newdir/f.txt"),
        "untracked user file\n",
        "{context}: untracked file in an untracked dir lost"
    );
    assert_eq!(
        read("target/out.bin"),
        "build output\n",
        "{context}: ignored file lost"
    );
    assert_eq!(read("new.txt"), "new\n", "{context}: merged file missing");
}

#[test]
fn merge_into_dirty_root_keeps_empty_untracked_dirs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root);
    let out = merge_w(root, None);
    assert!(out.status.success(), "merge failed:\n{}", combined(&out));
    assert_target_state(root, "live merge");
}

/// The snapshot-failed fallback (pin from memory + force checkout) must not
/// delete them either.
#[cfg(feature = "failpoints")]
#[test]
fn snapshot_failed_fallback_keeps_empty_untracked_dirs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root);
    let out = merge_w(
        root,
        Some("FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT=error:injected"),
    );
    assert!(out.status.success(), "merge failed:\n{}", combined(&out));
    assert_target_state(root, "snapshot-failed fallback");
}

/// A crash between the clean and the replay resumes from the checkout intent;
/// the resumed update must not delete them.
#[cfg(feature = "failpoints")]
#[test]
fn crash_after_clean_then_recover_keeps_empty_untracked_dirs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root);
    let crash = merge_w(root, Some("FP_SNAPSHOT_AFTER_CLEAN=abort"));
    assert!(!crash.status.success(), "failpoint did not fire");
    for d in KEEP_EMPTY {
        assert!(
            root.join(d).is_dir(),
            "clean deleted empty untracked dir `{d}` before the crash (bn-2r4s3)"
        );
    }
    maw(root, &["ws", "merge", "--recover"]);
    assert_target_state(root, "crash after clean + --recover");
}

/// A crash after the checkout, before the replay, resumes by snapshotting and
/// cleaning the merged tree a second time.
#[cfg(feature = "failpoints")]
#[test]
fn crash_after_checkout_then_recover_keeps_empty_untracked_dirs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root);
    let crash = merge_w(root, Some("FP_CLEANUP_AFTER_DEFAULT_CHECKOUT=abort"));
    assert!(!crash.status.success(), "failpoint did not fire");
    maw(root, &["ws", "merge", "--recover"]);
    assert_target_state(root, "crash after checkout + --recover");
}
