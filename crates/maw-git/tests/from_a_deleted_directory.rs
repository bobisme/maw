//! The directory that maw was started in can be removed while it runs: it can be
//! a workspace. Git fails there; what maw asks it about the repository must not.
//!
//! In a file of its own, with one test: it changes the directory of the process.

#![cfg(unix)]

use maw_git::{GitRepo as _, GixRepo};
use std::process::Command;

#[test]
fn a_commit_on_a_branch_needs_no_recovery_ref() {
    let dir = tempfile::tempdir().expect("tempdir");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);

    let repo = GixRepo::open(dir.path()).expect("open");
    let head = repo.rev_parse("HEAD").expect("HEAD");
    let gone = tempfile::tempdir().expect("tempdir");
    std::env::set_current_dir(gone.path()).expect("chdir");
    gone.close().expect("remove");
    assert!(std::env::current_dir().is_err(), "it is gone");
    let kept = repo.keep_commit("w", head).expect("keep");
    assert_eq!(kept, None, "main has it");
}
