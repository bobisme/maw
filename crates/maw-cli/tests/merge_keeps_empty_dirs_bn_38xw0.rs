//! bn-38xw0: `maw ws merge` deleted every empty directory in the repo.
//!
//! The checkout's stale-file sweep walked the WHOLE target worktree and ran
//! `rmdir` on every directory it reached. On the consolidated repo root (the
//! default workspace) that walk descended into `.maw/`, so a merge removed
//! maw's own empty metadata directories and the empty, gitignored `target/`
//! scratch directories of every sibling workspace — breaking concurrent cargo
//! builds and tests. A merge `--into ws:<non-default>` also resolved its
//! target to the repo root, so it checked the target branch out over the root
//! (switching the root's HEAD to that branch) instead of updating the target
//! workspace, and ran the same sweep there.
//!
//! The sweep may only remove stale TRACKED files and the tracked directories
//! they leave empty.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MAW: &str = env!("CARGO_BIN_EXE_maw");

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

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

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn maw(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(MAW)
        .current_dir(dir)
        .args(args)
        .env_remove("MAW_FP")
        .output()
        .expect("run maw");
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

/// Every empty directory under `root` outside `.git/`, sorted.
fn empty_dirs(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let mut any = false;
        for e in std::fs::read_dir(dir).expect("read_dir") {
            let e = e.expect("entry");
            any = true;
            if e.file_type().expect("file_type").is_dir() && e.file_name() != ".git" {
                walk(root, &e.path(), out);
            }
        }
        if !any {
            out.push(dir.strip_prefix(root).expect("io").display().to_string());
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// A consolidated repo with tracked `src/s.txt` and `old/only.txt`, ignored
/// `target/`, workspaces `flake` (attached to branch `flakebr`), `sib`, and
/// `src` (which adds `d.txt` and deletes `old/only.txt`), plus empty
/// directories everywhere the merge has no business touching. Returns the
/// empty directories that must survive.
fn setup(root: &Path) -> Vec<&'static str> {
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join(".gitignore"), "target/\n").expect("io");
    std::fs::create_dir_all(root.join("src")).expect("io");
    std::fs::write(root.join("src/s.txt"), "s\n").expect("io");
    std::fs::create_dir_all(root.join("old")).expect("io");
    std::fs::write(root.join("old/only.txt"), "o\n").expect("io");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw init"]);
        maw(root, &["epoch", "sync"]);
    }
    git_quiet(root, &["branch", "flakebr"]);
    for ws in ["flake", "sib", "src"] {
        maw(root, &["ws", "create", ws, "--from", "main"]);
    }
    maw(root, &["ws", "attach-branch", "flake", "flakebr"]);

    let src = ws_path(root, "src");
    std::fs::write(src.join("d.txt"), "d\n").expect("io");
    std::fs::remove_file(src.join("old/only.txt")).expect("io");
    std::fs::remove_dir(src.join("old")).expect("io");
    maw(root, &["exec", "src", "--", "git", "add", "-A"]);
    maw(
        root,
        &["exec", "src", "--", "git", "commit", "-m", "feat: d"],
    );

    let keep = vec![
        "emptytop",
        "src/empty_untracked",
        "target/rootempty",
        ".maw/workspaces/sib/target/tmp/empty1",
        ".maw/workspaces/sib/empty_untracked",
        ".maw/workspaces/flake/emptyroot",
        ".maw/workspaces/flake/target/emptyx",
    ];
    for d in &keep {
        std::fs::create_dir_all(root.join(d)).expect("io");
    }
    std::fs::create_dir_all(root.join(".maw/workspaces/sib/target/full")).expect("io");
    std::fs::write(root.join(".maw/workspaces/sib/target/full/f"), "x").expect("io");
    keep
}

fn assert_survived(root: &Path, keep: &[&str], before: &[String]) {
    for d in keep {
        assert!(
            root.join(d).is_dir(),
            "empty dir {d} was deleted by the merge"
        );
    }
    let after = empty_dirs(root);
    let lost: Vec<&String> = before.iter().filter(|d| !root.join(d).exists()).collect();
    assert!(
        lost.is_empty(),
        "merge deleted empty directories {lost:?}\nbefore: {before:?}\nafter: {after:?}"
    );
}

#[test]
fn merge_into_default_keeps_unrelated_empty_dirs_everywhere() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let keep = setup(root);
    let before = empty_dirs(root);

    maw(
        root,
        &[
            "ws",
            "merge",
            "src",
            "--into",
            "default",
            "--destroy",
            "--message",
            "feat: d",
        ],
    );

    assert_survived(root, &keep, &before);
    assert_eq!(
        std::fs::read_to_string(root.join("d.txt")).expect("io"),
        "d\n"
    );
    // The tracked directory the merge emptied is still pruned, like git.
    assert!(
        !root.join("old").exists(),
        "stale tracked dir old/ should be pruned"
    );
}

#[test]
fn merge_into_non_default_workspace_updates_that_workspace_not_the_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let keep = setup(root);
    let before = empty_dirs(root);
    let root_head = git(root, &["rev-parse", "HEAD"]);

    maw(
        root,
        &[
            "ws",
            "merge",
            "src",
            "--into",
            "ws:flake",
            "--destroy",
            "--message",
            "feat: d",
        ],
    );

    assert_survived(root, &keep, &before);
    // The root (default workspace) is untouched: still on main, same commit,
    // no merged file.
    assert_eq!(git(root, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), root_head);
    assert!(
        !root.join("d.txt").exists(),
        "merge into ws:flake wrote the root"
    );
    assert!(root.join("old/only.txt").is_file());
    // The target workspace received the merge on its branch.
    let flake = ws_path(root, "flake");
    assert_eq!(
        std::fs::read_to_string(flake.join("d.txt")).expect("io"),
        "d\n"
    );
    assert!(
        !flake.join("old").exists(),
        "stale tracked dir old/ should be pruned"
    );
    assert_eq!(
        git(&flake, &["rev-parse", "HEAD"]),
        git(root, &["rev-parse", "refs/heads/flakebr"])
    );
}

/// Crash recovery of a `--into ws:<non-default>` merge finishes the checkout
/// in the TARGET workspace, never over the repo root.
#[cfg(feature = "failpoints")]
#[test]
fn recovered_merge_into_non_default_workspace_checks_out_that_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let keep = setup(root);
    let before = empty_dirs(root);
    let root_head = git(root, &["rev-parse", "HEAD"]);

    let crash = Command::new(MAW)
        .current_dir(root)
        .args([
            "ws",
            "merge",
            "src",
            "--into",
            "ws:flake",
            "--destroy",
            "--message",
            "feat: d",
        ])
        .env("MAW_FP", "FP_CLEANUP_BEFORE_DEFAULT_CHECKOUT=abort")
        .output()
        .expect("run maw");
    assert!(
        !crash.status.success(),
        "the injected abort must kill the merge"
    );
    maw(root, &["ws", "merge", "--recover"]);

    assert_survived(root, &keep, &before);
    assert_eq!(git(root, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), root_head);
    assert!(!root.join("d.txt").exists(), "recovery wrote the root");
    let flake = ws_path(root, "flake");
    assert_eq!(
        std::fs::read_to_string(flake.join("d.txt")).expect("io"),
        "d\n"
    );
    assert_eq!(
        git(&flake, &["rev-parse", "HEAD"]),
        git(root, &["rev-parse", "refs/heads/flakebr"])
    );
}
