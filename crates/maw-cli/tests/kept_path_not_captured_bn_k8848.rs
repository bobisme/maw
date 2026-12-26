//! bn-k8848: a path a checkout kept in place of the merged entry (bn-13aze:
//! the user's directory holding ignored content where the merged tree has a
//! FILE, or the user's ignored file where it has a DIRECTORY) used to stay in
//! the index as the merged entry, so git showed ` D d`. The workspace's next
//! `maw ws merge` captured that phantom deletion and silently removed the
//! merged file from main: committed work lost from trunk.
//!
//! Now the merged index entries are skip-worktree while the user's entry is
//! there (no capture, `git add -A` or `git commit -a` reads it as a change),
//! the kept path is recorded per workspace and shown by `ws status`, `ws
//! list`, `ws conflicts` and `ws resolve --list` with working commands, and
//! a merge whose change set touches a kept path is refused.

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

fn git_out(dir: &Path, args: &[&str]) -> String {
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

fn main_has(root: &Path, path: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(["show", &format!("main:{path}")])
        .output()
        .expect("git show");
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Consolidated repo with tracked `base.txt` and `d/a.txt`, `.gitignore`
/// ignoring `.env`, `target/` and `log`.
fn init(root: &Path) {
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join(".gitignore"), ".env\ntarget/\nlog\n").expect("io");
    std::fs::write(root.join("base.txt"), "base\n").expect("io");
    std::fs::create_dir_all(root.join("d")).expect("io");
    std::fs::write(root.join("d/a.txt"), "a\n").expect("io");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git_out(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw config"]);
        maw(root, &["epoch", "sync"]);
    }
}

fn commit_in(root: &Path, ws: &str, msg: &str) {
    maw(root, &["exec", ws, "--", "git", "add", "-A"]);
    maw(root, &["exec", ws, "--", "git", "commit", "-q", "-m", msg]);
}

fn merge(root: &Path, ws: &str, destroy: bool) -> Output {
    let mut args = vec!["ws", "merge", ws, "--into", "default", "--message"];
    let msg = format!("merge {ws}");
    args.push(&msg);
    if destroy {
        args.push("--destroy");
    }
    maw_raw(root, &args, None)
}

fn merge_ok(root: &Path, ws: &str, destroy: bool) -> String {
    let out = merge(root, ws, destroy);
    let text = combined(&out);
    assert!(out.status.success(), "merge {ws} failed:\n{text}");
    text
}

/// Workspace `v` turns directory `d/` into the file `d` and is merged.
fn merge_d_becomes_file(root: &Path) {
    maw(root, &["ws", "create", "v", "--from", "main"]);
    let v = ws_path(root, "v");
    std::fs::remove_file(v.join("d/a.txt")).expect("io");
    std::fs::remove_dir(v.join("d")).expect("io");
    std::fs::write(v.join("d"), "merged d\n").expect("io");
    commit_in(root, "v", "feat: d is a file");
    merge_ok(root, "v", true);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"));
}

/// Sibling `s` (created first) has ignored `d/.env`; `v` turns `d/` into a
/// file and is merged; `s` is brought up to the new epoch by `op`.
fn sibling_with_kept_dir(root: &Path, persistent: bool, op: &[&str]) -> PathBuf {
    init(root);
    let mut create = vec!["ws", "create", "s", "--from", "main"];
    if persistent {
        create.push("--persistent");
    }
    maw(root, &create);
    let s = ws_path(root, "s");
    std::fs::write(s.join("d/.env"), "SIB=1\n").expect("io");
    merge_d_becomes_file(root);
    if !op.is_empty() {
        maw(root, op);
    }
    assert!(
        s.join("d").is_dir(),
        "the sibling's directory d/ was not kept"
    );
    assert_eq!(
        std::fs::read_to_string(s.join("d/.env")).expect("d/.env"),
        "SIB=1\n"
    );
    s
}

fn assert_no_phantom(ws: &Path, context: &str) {
    assert_eq!(
        git_out(ws, &["status", "--porcelain", "--", "d"]),
        "",
        "{context}: git reads the kept directory as a change"
    );
    assert_eq!(
        git_out(ws, &["ls-files", "-v", "--", "d"]),
        "S d\n",
        "{context}: merged entry not skip-worktree"
    );
}

// ---------------------------------------------------------------------------
// The repro (scratchpad b19/s3.sh) and its variants
// ---------------------------------------------------------------------------

/// The finding: after `maw ws sync s` keeps `d/`, `maw ws merge s` with no
/// edits to `d` (an uncommitted edit elsewhere) must leave main's `d`.
#[test]
fn sync_kept_dir_then_merge_with_uncommitted_edit_keeps_merged_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    assert_no_phantom(&s, "after sync");
    std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
    let text = merge_ok(root, "s", true);
    assert_eq!(
        main_has(root, "d").as_deref(),
        Some("merged d\n"),
        "merging the sibling deleted the merged file d from main:\n{text}"
    );
    assert_eq!(main_has(root, "base.txt").as_deref(), Some("s edit\n"));
}

/// Same, the agent way: `git add -A && git commit` in the sibling first.
#[test]
fn sync_kept_dir_then_git_add_all_commit_and_merge_keeps_merged_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
    commit_in(root, "s", "feat: s");
    assert_eq!(
        git_out(&s, &["show", "--name-status", "--format=", "HEAD"]),
        "M\tbase.txt\n",
        "the agent's commit carried more than its edit"
    );
    let text = merge_ok(root, "s", false);
    assert_eq!(
        main_has(root, "d").as_deref(),
        Some("merged d\n"),
        "merging the sibling deleted the merged file d from main:\n{text}"
    );
    // The workspace kept its ignored content.
    assert_eq!(
        std::fs::read_to_string(s.join("d/.env")).expect("d/.env"),
        "SIB=1\n"
    );
}

/// The kept directory reached through the replay of a sibling with committed
/// work: before its next git command, and through `maw ws advance` of a
/// persistent one.
#[test]
fn replayed_and_advanced_siblings_keep_merged_file() {
    for (persistent, op) in [
        (false, ["exec", "s", "--", "git", "status"].as_slice()),
        (true, &["ws", "advance", "s"]),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        let mut create = vec!["ws", "create", "s", "--from", "main"];
        if persistent {
            create.push("--persistent");
        }
        maw(root, &create);
        let s = ws_path(root, "s");
        std::fs::write(s.join("d/.env"), "SIB=1\n").expect("io");
        std::fs::write(s.join("s.txt"), "s\n").expect("io");
        commit_in(root, "s", "feat: s.txt");
        merge_d_becomes_file(root);
        // `advance` exits 1 to report the kept directory.
        let text = combined(&maw_raw(root, op, None));
        assert!(text.contains("directory_change"), "{text}");
        let context = format!("persistent={persistent}");
        assert!(s.join("d").is_dir(), "{context}: d/ not kept");
        assert_eq!(
            git_out(&s, &["rev-parse", "HEAD:d"]).trim(),
            git_out(root, &["rev-parse", "main:d"]).trim(),
            "{context}: sibling not on the new epoch"
        );
        assert_no_phantom(&s, &context);
        std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
        commit_in(root, "s", "feat: s edit");
        let text = merge_ok(root, "s", true);
        assert_eq!(
            main_has(root, "d").as_deref(),
            Some("merged d\n"),
            "{context}: merged file d deleted from main:\n{text}"
        );
        assert_eq!(main_has(root, "s.txt").as_deref(), Some("s\n"));
    }
}

/// The symmetric case: the sibling's ignored FILE `log` where the merge adds
/// directory `log/`; merging the sibling keeps `log/x.txt` on main.
#[test]
fn kept_file_where_merge_added_directory_keeps_merged_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    maw(root, &["ws", "create", "s", "--from", "main"]);
    let s = ws_path(root, "s");
    std::fs::write(s.join("log"), "user log\n").expect("io");
    maw(root, &["ws", "create", "v", "--from", "main"]);
    let v = ws_path(root, "v");
    std::fs::create_dir(v.join("log")).expect("io");
    std::fs::write(v.join("log/x.txt"), "merged x\n").expect("io");
    maw(root, &["exec", "v", "--", "git", "add", "-f", "log/x.txt"]);
    maw(
        root,
        &["exec", "v", "--", "git", "commit", "-q", "-m", "feat: log/"],
    );
    merge_ok(root, "v", true);
    maw(root, &["ws", "sync", "s"]);
    assert_eq!(
        std::fs::read_to_string(s.join("log")).expect("log"),
        "user log\n"
    );
    assert_eq!(git_out(&s, &["status", "--porcelain"]), "");
    assert_eq!(
        git_out(&s, &["ls-files", "-v", "--", "log"]),
        "S log/x.txt\n"
    );
    std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
    commit_in(root, "s", "feat: s");
    let text = merge_ok(root, "s", true);
    assert_eq!(
        main_has(root, "log/x.txt").as_deref(),
        Some("merged x\n"),
        "merging the sibling deleted the merged log/x.txt from main:\n{text}"
    );
}

/// The root (default) workspace: a merge keeps the root's `d/` (ignored
/// content); a direct trunk commit with `git add -A` / `git commit -a`, and a
/// later merge into the dirty root, both leave main's `d`.
#[test]
fn root_kept_dir_survives_direct_commits_and_later_merges() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    std::fs::write(root.join("d/.env"), "ROOT=1\n").expect("io");
    merge_d_becomes_file(root);
    assert!(root.join("d").is_dir(), "root's d/ not kept");
    assert_no_phantom(root, "root after merge");
    // A direct trunk commit, the agent way.
    std::fs::write(root.join("base.txt"), "trunk edit\n").expect("io");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-q", "-a", "-m", "trunk edit"]);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"));
    maw(root, &["epoch", "sync"]);
    // A later merge into the root while it has an uncommitted edit.
    maw(root, &["ws", "create", "w", "--from", "main"]);
    std::fs::write(ws_path(root, "w").join("w.txt"), "w\n").expect("io");
    commit_in(root, "w", "feat: w");
    std::fs::write(root.join("base.txt"), "trunk edit\nuncommitted\n").expect("io");
    let text = merge_ok(root, "w", true);
    assert_eq!(
        main_has(root, "d").as_deref(),
        Some("merged d\n"),
        "merged file d lost:\n{text}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("d/.env")).expect("d/.env"),
        "ROOT=1\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("base.txt")).expect("base"),
        "trunk edit\nuncommitted\n"
    );
    assert_no_phantom(root, "root after second merge");
    // And the root's next commit still carries no deletion.
    git_quiet(root, &["commit", "-q", "-a", "-m", "trunk edit 2"]);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"));
}

/// `d/` becomes the file `d` in a commit made directly on main, outside maw;
/// the next merge (of `w`) absorbs it, and leaves the sibling `s` alone.
fn absorb_d_becomes_file(root: &Path) -> String {
    maw(root, &["ws", "create", "w", "--from", "main"]);
    std::fs::write(ws_path(root, "w").join("w.txt"), "w\n").expect("io");
    commit_in(root, "w", "feat: w");
    std::fs::remove_dir_all(root.join("d")).expect("io");
    std::fs::write(root.join("d"), "merged d\n").expect("io");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-q", "-m", "direct: d is a file"]);
    merge_ok(root, "w", true)
}

/// The sibling's own sync after an absorbed commit records the kept directory.
#[test]
fn absorbed_trunk_commit_keeps_merged_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    maw(root, &["ws", "create", "s", "--from", "main"]);
    let s = ws_path(root, "s");
    std::fs::write(s.join("d/.env"), "SIB=1\n").expect("io");
    std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
    absorb_d_becomes_file(root);
    assert!(s.join("d/a.txt").exists(), "the merge wrote to the sibling");
    commit_in(root, "s", "feat: s");
    maw(root, &["ws", "sync", "s"]);
    assert_no_phantom(&s, "after sync");
    assert!(!s.join("d/a.txt").exists(), "deleted file left behind");
    let text = merge_ok(root, "s", false);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"), "{text}");
    assert_eq!(main_has(root, "base.txt").as_deref(), Some("s edit\n"));
}

/// If the kept path cannot be recorded, the workspace is left as it was, by its
/// sync and by its merge: moved on without the record, the merge would delete
/// `d`.
#[test]
fn a_workspace_stays_as_it_is_when_the_kept_path_cannot_be_recorded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    maw(root, &["ws", "create", "s", "--from", "main"]);
    let s = ws_path(root, "s");
    std::fs::write(s.join("d/.env"), "SIB=1\n").expect("io");
    std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
    commit_in(root, "s", "feat: s");
    let head = git_out(&s, &["rev-parse", "HEAD"]);
    // A directory in the way of the record: it cannot be read or replaced.
    let git_dir = git_out(&s, &["rev-parse", "--absolute-git-dir"]);
    let record = Path::new(git_dir.trim()).join("maw-kept-conflicts");
    std::fs::create_dir(&record).expect("io");

    absorb_d_becomes_file(root);
    for refused in [
        maw_raw(root, &["ws", "sync", "s"], None),
        merge(root, "s", false),
    ] {
        let text = combined(&refused);
        assert!(!refused.status.success(), "{text}");
        assert!(
            text.contains("cannot read kept-conflict record")
                || text.contains("cannot read the kept conflicts"),
            "{text}"
        );
        assert_eq!(git_out(&s, &["rev-parse", "HEAD"]), head, "{text}");
        assert_eq!(
            std::fs::read_to_string(s.join("d/a.txt")).expect("a"),
            "a\n"
        );
        assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"));
    }

    std::fs::remove_dir(&record).expect("io");
    maw(root, &["ws", "sync", "s"]);
    let text = merge_ok(root, "s", false);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"), "{text}");
}

/// `git reset` and `git stash` keep the skip-worktree bit: a commit made
/// right after them, with no maw command in between, carries no deletion.
#[test]
fn git_reset_and_stash_keep_the_guard() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    std::fs::write(root.join("d/.env"), "ROOT=1\n").expect("io");
    merge_d_becomes_file(root);
    for (i, args) in [
        &["reset", "-q", "--mixed", "HEAD"][..],
        &["reset", "-q", "--hard", "HEAD"],
        &["stash", "-q"],
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(root.join("base.txt"), format!("before {i}\n")).expect("io");
        git_quiet(root, args);
        std::fs::write(root.join("base.txt"), format!("edit {i}\n")).expect("io");
        git_quiet(root, &["add", "-A"]);
        git_quiet(root, &["commit", "-q", "-m", "edit"]);
        assert_eq!(
            main_has(root, "d").as_deref(),
            Some("merged d\n"),
            "git {args:?}"
        );
        assert!(root.join("d/.env").is_file(), "git {args:?}");
    }
}

/// No command publishes the trunk to `origin` (set up here) or moves the epoch
/// to it.
fn assert_nothing_takes_the_trunk(root: &Path, origin: &Path, ctx: &str) {
    git_quiet(origin, &["init", "-q", "--bare", "-b", "main"]);
    let url = origin.to_str().expect("utf8");
    git_quiet(root, &["remote", "add", "origin", url]);
    let epoch = git_out(root, &["rev-parse", "refs/manifold/epoch/current"]);
    for args in [
        &["push"][..],
        &["push", "--no-tags"],
        &["push", "--advance"],
        &["release", "v9.9.9"],
        &["epoch", "sync"],
        &["init"],
        &["doctor", "--repair"],
    ] {
        let out = maw_raw(root, args, None);
        let text = combined(&out);
        assert!(text.contains("never had"), "{ctx}: {args:?}:\n{text}");
        // doctor reports a failed repair as one of its checks
        assert!(
            args[0] == "doctor" || !out.status.success(),
            "{ctx}: {args:?}:\n{text}"
        );
        assert_eq!(
            git_out(root, &["rev-parse", "refs/manifold/epoch/current"]),
            epoch,
            "{ctx}: {args:?} moved the epoch"
        );
        assert_eq!(git_out(origin, &["for-each-ref"]), "", "{ctx}: {args:?}");
    }
    assert_eq!(git_out(root, &["tag"]), "", "{ctx}");
}

/// Rebuilding the index loses the skip-worktree bit, so `git add -A` can then
/// commit the kept entry as a deletion before maw runs again. maw does not
/// take such a commit into the epoch silently; both printed ways out work as
/// written.
#[test]
fn trunk_commit_that_drops_a_kept_path_is_not_absorbed_silently() {
    for (kept_file, accept) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        let (path, merged) = if kept_file {
            ("log", "log/x.txt")
        } else {
            ("d", "d")
        };
        if kept_file {
            std::fs::write(root.join("log"), "user log\n").expect("io");
            maw(root, &["ws", "create", "v", "--from", "main"]);
            let v = ws_path(root, "v");
            std::fs::create_dir(v.join("log")).expect("io");
            std::fs::write(v.join("log/x.txt"), "merged d\n").expect("io");
            maw(root, &["exec", "v", "--", "git", "add", "-f", "log/x.txt"]);
            maw(
                root,
                &["exec", "v", "--", "git", "commit", "-q", "-m", "log"],
            );
            merge_ok(root, "v", true);
        } else {
            std::fs::write(root.join("d/.env"), "ROOT=1\n").expect("io");
            merge_d_becomes_file(root);
        }
        maw(root, &["ws", "create", "w", "--from", "main"]);
        std::fs::write(ws_path(root, "w").join("w.txt"), "w\n").expect("io");
        commit_in(root, "w", "feat: w");

        git_quiet(root, &["read-tree", "HEAD"]);
        git_quiet(root, &["add", "-A"]);
        git_quiet(root, &["commit", "-q", "-m", "edit"]);
        let ctx = format!("kept_file={kept_file} accept={accept}");
        let list = maw(root, &["ws", "resolve", "default", "--list"]);
        assert!(
            list.contains(&format!("kept conflict {path}:")),
            "{ctx}: {list}"
        );
        assert_eq!(main_has(root, merged), None, "{ctx}: reproducer is off");

        let origin = tempfile::tempdir().expect("tempdir");
        assert_nothing_takes_the_trunk(root, origin.path(), &ctx);
        let out = merge(root, "w", false);
        let text = combined(&out);
        assert!(!out.status.success(), "{ctx}: absorbed:\n{text}");
        assert!(text.contains("never had on disk"), "{ctx}:\n{text}");
        if accept {
            maw(
                root,
                &["ws", "resolve", "default", "--accept-current", "--", path],
            );
        } else {
            for line in text
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("git "))
            {
                let out = Command::new("sh").arg("-c").arg(line).output().expect("sh");
                assert!(out.status.success(), "{ctx}: {line}: {}", combined(&out));
            }
        }
        merge_ok(root, "w", true);
        maw(root, &["push"]);
        assert_eq!(
            git_out(origin.path(), &["rev-parse", "main"]),
            git_out(root, &["rev-parse", "main"]),
            "{ctx}"
        );
        let want = (!accept).then_some("merged d\n");
        assert_eq!(main_has(root, merged).as_deref(), want, "{ctx}");
        assert_eq!(main_has(root, "w.txt").as_deref(), Some("w\n"), "{ctx}");
        assert!(
            root.join(if kept_file { "log" } else { "d/.env" })
                .is_file()
        );
    }
}

/// The check asks for the merge that brought the path, not for the epoch:
/// going back to before that merge stays possible, an amended merge commit
/// that lost the path does not get through.
#[test]
fn epoch_sync_allows_a_rewind_but_not_an_amended_loss() {
    for amend in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        init(root);
        std::fs::write(root.join("d/.env"), "ROOT=1\n").expect("io");
        let before = git_out(root, &["rev-parse", "main"]);
        merge_d_becomes_file(root);
        let epoch = git_out(root, &["rev-parse", "refs/manifold/epoch/current"]);
        if amend {
            git_quiet(root, &["read-tree", "HEAD"]);
            git_quiet(root, &["add", "-A"]);
            git_quiet(root, &["commit", "-q", "--amend", "-m", "amended"]);
            assert_eq!(main_has(root, "d"), None, "reproducer is off");
        } else {
            git_quiet(root, &["reset", "-q", "--soft", before.trim()]);
        }
        let out = maw_raw(root, &["epoch", "sync"], None);
        assert_eq!(out.status.success(), !amend, "{}", combined(&out));
        assert_eq!(
            git_out(root, &["rev-parse", "refs/manifold/epoch/current"]),
            if amend { epoch } else { before }
        );
        assert!(root.join("d/.env").is_file());
    }
}

/// When the user really removes their directory, that IS a deletion of `d`
/// and the merge carries it.
#[test]
fn removing_the_kept_directory_is_captured_as_a_deletion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    std::fs::remove_file(s.join("d/.env")).expect("io");
    std::fs::remove_dir(s.join("d")).expect("io");
    let text = merge_ok(root, "s", true);
    assert_eq!(
        main_has(root, "d"),
        None,
        "the user's removal of d was not captured:\n{text}"
    );
}

// ---------------------------------------------------------------------------
// Durable record: shown everywhere, with commands that work as printed
// ---------------------------------------------------------------------------

#[test]
fn kept_conflict_shown_by_status_list_conflicts_and_resolve_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let _s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    let accept = "maw ws resolve s --accept-current -- d";
    for args in [
        vec!["ws", "status"],
        vec!["ws", "list"],
        vec!["ws", "conflicts", "s"],
        vec!["ws", "resolve", "s", "--list"],
    ] {
        let text = maw(root, &args);
        assert!(
            text.contains("kept conflict d: merged file not written; your directory was kept"),
            "{args:?} does not show the kept conflict:\n{text}"
        );
        assert!(
            text.contains(accept),
            "{args:?}: no accept command:\n{text}"
        );
        assert!(
            text.contains("restore --ignore-skip-worktree-bits"),
            "{args:?}: no take command:\n{text}"
        );
    }
    let status: serde_json::Value =
        serde_json::from_str(&maw(root, &["ws", "status", "--format", "json"])).expect("json");
    let ws = status["workspaces"]
        .as_array()
        .expect("workspaces")
        .iter()
        .find(|w| w["name"] == "s")
        .expect("s");
    assert_eq!(ws["kept_conflicts"][0]["path"], "d");
    assert_eq!(ws["kept_conflicts"][0]["yours"], "directory");
    assert_eq!(ws["kept_conflicts"][0]["merged"], "file");
    let list_out = maw_raw(root, &["ws", "list", "--format", "json"], None);
    let list: serde_json::Value = serde_json::from_slice(&list_out.stdout).expect("list json");
    let entries = list
        .as_array()
        .cloned()
        .or_else(|| list["workspaces"].as_array().cloned())
        .expect("list entries");
    let ws = entries.iter().find(|w| w["name"] == "s").expect("s");
    assert_eq!(ws["kept_conflicts"][0]["path"], "d");
}

/// The printed "take the merged file" command refuses while the user's
/// directory is there and works as printed once it is moved aside; the
/// conflict is then gone and the merge keeps `d`.
#[test]
fn take_merged_command_works_as_printed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    let text = maw(root, &["ws", "status"]);
    let cmd = text
        .lines()
        .skip_while(|l| !l.contains("take the merged file"))
        .nth(1)
        .unwrap_or_else(|| panic!("no take command:\n{text}"))
        .trim()
        .to_owned();
    let run = || Command::new("sh").arg("-c").arg(&cmd).output().expect("sh");
    assert!(
        !run().status.success(),
        "{cmd} ran over the user's directory"
    );
    assert!(s.join("d/.env").exists());
    std::fs::rename(s.join("d"), s.join("d.mine")).expect("io");
    let out = run();
    assert!(out.status.success(), "{cmd}: {}", combined(&out));
    assert_eq!(
        std::fs::read_to_string(s.join("d")).expect("d"),
        "merged d\n"
    );
    let after = maw(root, &["ws", "status"]);
    assert!(!after.contains("kept conflict"), "still reported:\n{after}");
    assert_eq!(git_out(&s, &["ls-files", "-v", "--", "d"]), "H d\n");
    assert_eq!(git_out(&s, &["status", "--porcelain", "--", "d"]), "");
    let text = merge_ok(root, "s", true);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"), "{text}");
}

/// `maw ws resolve s --accept-current -- d` accepts the user's directory:
/// the merged file is no longer held back and the next merge deletes it.
#[test]
fn accept_current_carries_the_users_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    let text = maw(root, &["ws", "resolve", "s", "--accept-current", "--", "d"]);
    assert!(text.contains("Accepted your entry at 'd'"), "{text}");
    assert_eq!(git_out(&s, &["ls-files", "-v", "--", "d"]), "H d\n");
    assert!(!maw(root, &["ws", "status"]).contains("kept conflict"));
    let text = merge_ok(root, "s", false);
    assert_eq!(main_has(root, "d"), None, "{text}");
    assert_eq!(
        std::fs::read_to_string(s.join("d/.env")).expect("d/.env"),
        "SIB=1\n"
    );
}

/// A change at a kept path (here: an untracked file the user put in their
/// kept directory, committed with `git add -A`, which replaces the merged
/// file `d` in the index) is refused, even with --force, naming the
/// commands; main is unchanged.
#[test]
fn merge_refuses_a_change_at_a_kept_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let s = sibling_with_kept_dir(root, false, &["ws", "sync", "s"]);
    std::fs::write(s.join("d/u.txt"), "u\n").expect("io");
    std::fs::write(s.join("base.txt"), "s edit\n").expect("io");
    commit_in(root, "s", "feat: s");
    let main_before = git_out(root, &["rev-parse", "main"]);
    for force in [false, true] {
        let mut args = vec!["ws", "merge", "s", "--into", "default", "--message", "m"];
        if force {
            args.push("--force");
        }
        let out = maw_raw(root, &args, None);
        let text = combined(&out);
        assert!(
            !out.status.success(),
            "force={force}: merge went ahead:\n{text}"
        );
        assert!(text.contains("directory_change"), "{text}");
        assert!(
            text.contains("maw ws resolve s --accept-current -- d"),
            "{text}"
        );
        assert_eq!(git_out(root, &["rev-parse", "main"]), main_before);
    }
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"));
    // Accepting it is the explicit way through.
    maw(root, &["ws", "resolve", "s", "--accept-current", "--", "d"]);
    merge_ok(root, "s", false);
    assert_eq!(git_out(root, &["cat-file", "-t", "main:d"]), "tree\n");
    assert_eq!(main_has(root, "d/u.txt").as_deref(), Some("u\n"));
}

// ---------------------------------------------------------------------------
// Crash / recover
// ---------------------------------------------------------------------------

/// A merge into the dirty root crashes after its checkout kept `d/`; the
/// recovered merge, and the root's next `git commit -a`, keep main's `d`.
#[cfg(feature = "failpoints")]
#[test]
fn crash_after_checkout_then_recover_keeps_merged_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    init(root);
    std::fs::write(root.join("d/.env"), "ROOT=1\n").expect("io");
    std::fs::write(root.join("base.txt"), "uncommitted\n").expect("io");
    maw(root, &["ws", "create", "v", "--from", "main"]);
    let v = ws_path(root, "v");
    std::fs::remove_file(v.join("d/a.txt")).expect("io");
    std::fs::remove_dir(v.join("d")).expect("io");
    std::fs::write(v.join("d"), "merged d\n").expect("io");
    commit_in(root, "v", "feat: d is a file");
    let crash = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "v",
            "--into",
            "default",
            "--message",
            "merge v",
        ],
        Some("FP_CLEANUP_AFTER_DEFAULT_CHECKOUT=abort"),
    );
    assert!(!crash.status.success(), "{}", combined(&crash));
    maw(root, &["ws", "merge", "--recover"]);
    assert_eq!(
        std::fs::read_to_string(root.join("d/.env")).expect("d/.env"),
        "ROOT=1\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("base.txt")).expect("base"),
        "uncommitted\n"
    );
    assert_no_phantom(root, "after recover");
    git_quiet(root, &["commit", "-q", "-a", "-m", "trunk"]);
    assert_eq!(main_has(root, "d").as_deref(), Some("merged d\n"));
    assert_eq!(main_has(root, "base.txt").as_deref(), Some("uncommitted\n"));
}
