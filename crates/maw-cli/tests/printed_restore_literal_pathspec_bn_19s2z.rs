//! bn-19s2z: the printed `git restore --source=<oid> --worktree -- <path>`
//! commands (the bn-13aze "take the merged version" command, and the
//! unreplayed-snapshot "restore yours" command) passed `<path>` as a git
//! PATHSPEC. A path with a glob character (`x*`, `[a]`, `?`) then also
//! matches its neighbours, and `restore --worktree` overwrites each match with
//! the source's version: run exactly as printed, the command destroyed the
//! user's uncommitted edit to a different file. The commands now pass
//! `--literal-pathspecs`.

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

fn maw_raw(dir: &Path, args: &[&str]) -> Output {
    Command::new(MAW)
        .current_dir(dir)
        .args(args)
        .env_remove("MAW_FP")
        .output()
        .expect("run maw")
}

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn maw(dir: &Path, args: &[&str]) -> String {
    let out = maw_raw(dir, args);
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

fn read(dir: &Path, p: &str) -> String {
    std::fs::read_to_string(dir.join(p)).unwrap_or_else(|e| panic!("read {p}: {e}"))
}

/// The printed command labelled `label` in the report section for `path`.
fn printed_command(out: &str, path: &str, label: &str) -> String {
    let marker = format!("    {path}\n");
    let start = out
        .find(&marker)
        .unwrap_or_else(|| panic!("no report for {path} in:\n{out}"));
    let line = out[start..]
        .lines()
        .find(|l| l.contains(label))
        .unwrap_or_else(|| panic!("no '{label}' command for {path} in:\n{out}"));
    line.split_once(": ")
        .map(|(_, c)| c.trim().to_owned())
        .expect("command after ': '")
}

fn run_sh(cmd: &str) -> Output {
    Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("run printed command")
}

/// A consolidated repo with tracked `x*/a.txt` (a directory whose name is a
/// glob), `xy` and `xz`, ignoring `.env`.
fn setup(root: &Path) {
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join(".gitignore"), ".env\n").expect("io");
    std::fs::create_dir_all(root.join("x*")).expect("io");
    std::fs::write(root.join("x*/a.txt"), "a\n").expect("io");
    std::fs::write(root.join("xy"), "xy committed\n").expect("io");
    std::fs::write(root.join("xz"), "xz committed\n").expect("io");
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
}

/// A dirty sibling `s` holds ignored `x*/.env` and an uncommitted edit to
/// `xy`; a merge turns `x*` into a file; `maw ws advance s` keeps `x*/` and
/// prints the take command. Moving `x*` aside and running the command as
/// printed must write `x*` and leave the edit to `xy` alone.
#[test]
fn take_command_for_a_glob_named_path_leaves_its_neighbours_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root);
    maw(
        root,
        &["ws", "create", "s", "--from", "main", "--persistent"],
    );
    let s = ws_path(root, "s");
    std::fs::write(s.join("x*/.env"), "SIB=1\n").expect("io");
    std::fs::write(s.join("xy"), "sibling edit\n").expect("io");
    maw(root, &["ws", "create", "v", "--from", "main"]);
    let v = ws_path(root, "v");
    std::fs::remove_file(v.join("x*/a.txt")).expect("io");
    std::fs::remove_dir(v.join("x*")).expect("io");
    std::fs::write(v.join("x*"), "merged x*\n").expect("io");
    maw(root, &["exec", "v", "--", "git", "add", "-A"]);
    maw(root, &["exec", "v", "--", "git", "commit", "-m", "feat: v"]);
    let merged = combined(&maw_raw(
        root,
        &[
            "ws",
            "merge",
            "v",
            "--into",
            "default",
            "--destroy",
            "--message",
            "merge v",
        ],
    ));
    let advanced = combined(&maw_raw(root, &["ws", "advance", "s"]));
    let text = format!("{merged}\n{advanced}");
    assert_eq!(read(&s, "x*/.env"), "SIB=1\n", "{text}");
    assert_eq!(read(&s, "xy"), "sibling edit\n", "{text}");
    let cmd = printed_command(&text, "x*", "take the merged version");
    assert!(!run_sh(&cmd).status.success(), "ran over x*/: {cmd}");
    std::fs::rename(s.join("x*"), s.join("x-star.mine")).expect("move aside");
    let ran = run_sh(&cmd);
    assert!(
        ran.status.success(),
        "{cmd}\n{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(read(&s, "x*"), "merged x*\n", "{cmd}");
    assert_eq!(
        read(&s, "xy"),
        "sibling edit\n",
        "the printed take command for 'x*' overwrote the user's edit to 'xy': {cmd}"
    );
}
