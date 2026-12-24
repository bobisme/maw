//! bn-1v7b5: a program that writes to an uncommitted file of the merge target
//! (or of a workspace being advanced) WHILE maw updates that worktree must not
//! lose its write. maw used to snapshot the dirty files, reset them, check the
//! new commit out, replay the snapshot, and then "repair" them from a copy
//! taken before the merge: a write anywhere in between was overwritten.
//!
//! Each case pauses maw at one point of the update with a `pause` failpoint,
//! appends to a file as `bn comment add` does, and lets maw finish.

#![cfg(all(unix, feature = "failpoints"))]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const MAW: &str = env!("CARGO_BIN_EXE_maw");

/// The points of the update where a concurrent write could be lost.
const WINDOWS: [&str; 3] = [
    "FP_SNAPSHOT_AFTER_CLEAN",
    "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT",
    "FP_CLEANUP_REPLAY_BEFORE_APPLY",
];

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
    String::from_utf8_lossy(&out.stdout).into_owned()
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

fn ws(root: &Path, name: &str) -> PathBuf {
    root.join(".maw/workspaces").join(name)
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn append(path: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .expect("open for append");
    f.write_all(text.as_bytes()).expect("append");
}

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";

/// `journal` and `shared` are tracked; so is `clean`, which nobody has edited.
fn init(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);
    for name in ["journal", "shared", "clean"] {
        std::fs::write(root.join(name), LINES).expect("io");
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "seed"]);
    maw(root, &["init"]);
    git(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git(root, &["commit", "-q", "-m", "maw config"]);
        maw(root, &["epoch", "sync"]);
    }
}

/// Workspace `w` changes the first line of `shared` and adds `new.txt`.
fn commit_in_w(root: &Path) {
    maw(root, &["ws", "create", "w", "--from", "main"]);
    let w = ws(root, "w");
    std::fs::write(w.join("shared"), LINES.replacen('1', "one", 1)).expect("io");
    std::fs::write(w.join("new.txt"), "new\n").expect("io");
    maw(root, &["exec", "w", "--", "git", "add", "-A"]);
    maw(
        root,
        &["exec", "w", "--", "git", "commit", "-q", "-m", "feat: w"],
    );
}

/// Run maw paused at `window`; append `late` to each of `files` while it is.
fn maw_with_late_writes(root: &Path, args: &[&str], window: &str, files: &[PathBuf]) -> Output {
    maw_while_paused(root, args, window, || {
        for f in files {
            append(f, "late\n");
        }
    })
}

/// Run maw paused at `window`, and `act` while it is.
fn maw_while_paused(root: &Path, args: &[&str], window: &str, act: impl FnOnce()) -> Output {
    let markers = tempfile::tempdir().expect("tempdir");
    let marker = markers.path().join("reached");
    let mut child = Command::new(MAW)
        .current_dir(root)
        .args(args)
        .env("MAW_FP", format!("{window}=pause:{}", marker.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn maw");
    // maw waits at the failpoint until the marker is gone.
    while !marker.exists() {
        if child.try_wait().expect("poll maw").is_some() {
            let out = child.wait_with_output().expect("wait maw");
            panic!("maw never reached {window}:\n{}", combined(&out));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    act();
    std::fs::remove_file(&marker).expect("release maw");
    child.wait_with_output().expect("wait maw")
}

const MERGE: [&str; 8] = [
    "ws",
    "merge",
    "w",
    "--into",
    "default",
    "--destroy",
    "--message",
    "merge w",
];

#[test]
fn merge_keeps_writes_made_during_the_target_update() {
    for window in WINDOWS {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        commit_in_w(root);
        // Uncommitted before the merge: a tracked file the merge leaves
        // alone, an untracked file, and a file the merge also changes.
        append(&root.join("journal"), "early\n");
        append(&root.join("untracked"), "early\n");
        append(&root.join("shared"), "early\n");

        let files = ["journal", "untracked", "shared", "clean"].map(|f| root.join(f));
        let out = maw_with_late_writes(root, &MERGE, window, &files);
        let text = combined(&out);
        assert!(out.status.success(), "{window}:\n{text}");
        assert!(!text.contains("did not reproduce"), "{window}:\n{text}");

        assert_eq!(
            read(&root.join("journal")),
            format!("{LINES}early\nlate\n"),
            "{window}"
        );
        assert_eq!(read(&root.join("untracked")), "early\nlate\n", "{window}");
        assert_eq!(
            read(&root.join("clean")),
            format!("{LINES}late\n"),
            "{window}"
        );
        assert_eq!(
            read(&root.join("shared")),
            format!("{}early\nlate\n", LINES.replacen('1', "one", 1)),
            "{window}"
        );
        assert_eq!(read(&root.join("new.txt")), "new\n", "{window}");
        assert_eq!(git(root, &["symbolic-ref", "HEAD"]), "refs/heads/main\n");
        assert_eq!(
            git(root, &["status", "--porcelain"]),
            " M clean\n M journal\n M shared\n?? untracked\n",
            "{window}"
        );
    }
}

/// The target has no uncommitted change when the merge starts, then another
/// program edits files the merge changes too.
#[test]
fn merge_into_a_clean_target_keeps_late_writes() {
    for window in [
        "FP_CLEANUP_BEFORE_DEFAULT_CHECKOUT",
        "FP_SNAPSHOT_AFTER_CLEAN",
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        commit_in_w(root);
        let files = ["journal", "untracked", "shared", "new.txt"].map(|f| root.join(f));
        let out = maw_with_late_writes(root, &MERGE, window, &files);
        assert!(out.status.success(), "{window}:\n{}", combined(&out));
        assert_eq!(read(&root.join("journal")), format!("{LINES}late\n"));
        assert_eq!(read(&root.join("untracked")), "late\n");
        assert_eq!(
            read(&root.join("shared")),
            format!("{}late\n", LINES.replacen('1', "one", 1)),
            "{window}"
        );
        // Added on both sides: a conflict with both versions in it.
        let new = read(&root.join("new.txt"));
        assert!(
            new.contains("<<<<<<<") && new.contains("new\n") && new.contains("late\n"),
            "{window}:\n{new}"
        );
    }
}

/// Not only edits: a file deleted, made executable, or created at an ignored
/// path during the update is not undone or overwritten either.
#[test]
fn late_deletions_modes_and_ignored_files_are_kept() {
    use std::os::unix::fs::PermissionsExt as _;
    for advance in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        std::fs::write(root.join("tool"), LINES).expect("io");
        std::fs::write(root.join(".gitignore"), "build.log\n").expect("io");
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "ignore"]);
        maw(root, &["epoch", "sync"]);
        commit_in_w(root);
        let w = ws(root, "w");
        std::fs::write(w.join("build.log"), "committed\n").expect("io");
        std::fs::write(w.join("tool"), LINES.replacen('1', "one", 1)).expect("io");
        maw(
            root,
            &["exec", "w", "--", "git", "add", "-f", "build.log", "tool"],
        );
        maw(
            root,
            &["exec", "w", "--", "git", "commit", "-q", "-m", "more"],
        );
        let (target, args) = if advance {
            maw(
                root,
                &["ws", "create", "p", "--from", "main", "--persistent"],
            );
            // Uncommitted, so that the merge does not advance it already.
            append(&ws(root, "p").join("journal"), "early\n");
            maw(root, &MERGE);
            (ws(root, "p"), vec!["ws", "advance", "p"])
        } else {
            (root.to_path_buf(), MERGE.to_vec())
        };

        let out = maw_while_paused(root, &args, "FP_SNAPSHOT_AFTER_CLEAN", || {
            std::fs::remove_file(target.join("shared")).expect("rm");
            std::fs::write(target.join("build.log"), "secret\n").expect("write");
            std::fs::set_permissions(target.join("tool"), std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        });
        let text = combined(&out);
        // Advance fails on conflicts; a merge that landed reports them.
        assert_eq!(out.status.success(), !advance, "{text}");
        assert!(text.contains("delete_mod_conflict"), "{text}");
        assert!(read(&target.join("shared")).contains("<<<<<<<"), "{text}");
        let log = read(&target.join("build.log"));
        assert!(
            log.contains("secret\n") && log.contains("committed\n"),
            "{log}\n{text}"
        );
        assert_eq!(read(&target.join("tool")), LINES.replacen('1', "one", 1));
        let mode = std::fs::metadata(target.join("tool"))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "the mode change is lost:\n{text}");
    }
}

/// A merge driver that keeps one side must not discard a write that no
/// snapshot holds.
#[test]
fn a_late_write_is_not_discarded_by_a_merge_driver() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    std::fs::write(root.join(".gitattributes"), "shared merge=binary\n").expect("io");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "attributes"]);
    maw(root, &["epoch", "sync"]);
    commit_in_w(root);
    append(&root.join("shared"), "early\n");
    let out = maw_with_late_writes(
        root,
        &MERGE,
        "FP_CLEANUP_REPLAY_BEFORE_APPLY",
        &[root.join("shared")],
    );
    let text = combined(&out);
    assert_eq!(
        read(&root.join("shared")),
        format!("{LINES}early\nlate\n"),
        "{text}"
    );
    assert!(
        text.contains("'shared' was left as it is on disk"),
        "{text}"
    );
}

/// An uncommitted symlink that the merge changes too cannot be updated in
/// place: maw resets the files and replays the snapshot. A crash in between
/// leaves the edits only in the snapshot, and recovery puts them back.
#[test]
fn a_crash_in_the_reset_and_replay_update_is_recovered() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    symlink("journal", root.join("link")).expect("symlink");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "link"]);
    maw(root, &["epoch", "sync"]);
    commit_in_w(root);
    let relink = |dir: &Path, to: &str| {
        std::fs::remove_file(dir.join("link")).expect("rm link");
        symlink(to, dir.join("link")).expect("symlink");
    };
    relink(&ws(root, "w"), "shared");
    maw(
        root,
        &["exec", "w", "--", "git", "commit", "-qam", "relink"],
    );

    relink(root, "clean");
    append(&root.join("journal"), "early\n");
    append(&root.join("untracked"), "early\n");
    let crash = Command::new(MAW)
        .current_dir(root)
        .args(MERGE)
        .env("MAW_FP", "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT=abort")
        .output()
        .expect("run maw");
    assert!(!crash.status.success(), "{}", combined(&crash));
    assert_eq!(read(&root.join("journal")), LINES, "not the old update");

    let text = maw(root, &["ws", "merge", "--recover"]);
    assert_eq!(
        read(&root.join("journal")),
        format!("{LINES}early\n"),
        "{text}"
    );
    assert_eq!(read(&root.join("untracked")), "early\n", "{text}");
    assert_eq!(read(&root.join("new.txt")), "new\n", "{text}");
    assert!(text.contains("link"), "the conflict is reported:\n{text}");
}

#[test]
fn advance_keeps_writes_made_during_the_update() {
    for window in ["FP_SNAPSHOT_AFTER_CLEAN", "FP_CLEANUP_REPLAY_BEFORE_APPLY"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        commit_in_w(root);
        maw(
            root,
            &["ws", "create", "p", "--from", "main", "--persistent"],
        );
        let p = ws(root, "p");
        append(&p.join("journal"), "early\n");
        append(&p.join("shared"), "early\n");
        maw(root, &MERGE);

        let files = ["journal", "shared", "clean"].map(|f| p.join(f));
        let out = maw_with_late_writes(root, &["ws", "advance", "p"], window, &files);
        assert!(out.status.success(), "{window}:\n{}", combined(&out));
        assert_eq!(
            read(&p.join("journal")),
            format!("{LINES}early\nlate\n"),
            "{window}"
        );
        assert_eq!(read(&p.join("clean")), format!("{LINES}late\n"), "{window}");
        assert_eq!(
            read(&p.join("shared")),
            format!("{}early\nlate\n", LINES.replacen('1', "one", 1)),
            "{window}"
        );
        assert_eq!(read(&p.join("new.txt")), "new\n", "{window}");
    }
}

/// An edit that keeps the size and falls into the second the index recorded
/// for the file has the same stat, as git and gix compare it. The update must
/// compare the content.
#[test]
fn a_same_size_edit_in_the_same_second_is_not_overwritten() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    git(root, &["config", "core.trustCTime", "false"]);
    let past = std::time::UNIX_EPOCH + Duration::from_millis(1_700_000_000_100);
    let touch = |ms: u64| {
        std::fs::File::options()
            .write(true)
            .open(root.join("shared"))
            .and_then(|f| f.set_modified(past + Duration::from_millis(ms)))
            .expect("set mtime");
    };
    touch(0);
    git(root, &["update-index", "--refresh"]);
    commit_in_w(root);

    // Same size, same second, another line than the merge changes.
    let mine = LINES.replacen('9', "8", 1);
    std::fs::write(root.join("shared"), &mine).expect("io");
    touch(500);
    let text = maw(root, &MERGE);
    assert_eq!(
        read(&root.join("shared")),
        mine.replacen('1', "one", 1),
        "{text}"
    );
}
