//! bn-13aze: a merge whose tree turns directory `d/` into file `d` used to
//! delete the target's `d/` with `remove_dir_all` — its IGNORED content too
//! (`d/.env`, `d/target/...`), which no snapshot holds, so it was gone for
//! good. And a tracked file the user replaced with an EMPTY directory became
//! a plain deletion after the update.
//!
//! The merged side is committed, so it can always be read back from the
//! merged commit; the user's ignored files exist nowhere else. So the
//! update keeps the user's directory, does not write the merged file there,
//! and reports a `directory_change` conflict with a command that prints the
//! merged file. Covered: the live update (clean and dirty target), the
//! snapshot-failed fallback, both crash-resume points, and `maw ws sync` of
//! a sibling workspace.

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
    assert!(out.status.success(), "git {args:?} failed");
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

fn read(root: &Path, p: &str) -> String {
    std::fs::read_to_string(root.join(p)).unwrap_or_else(|e| panic!("read {p}: {e}"))
}

/// Consolidated repo with tracked `base.txt`, `d/a.txt`, `f`, and
/// `.gitignore` ignoring `.env` and `target/`. Workspace `w` commits the
/// changes `edit` makes in it.
fn setup(root: &Path, edit: impl FnOnce(&Path)) {
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join(".gitignore"), ".env\ntarget/\n").expect("io");
    std::fs::write(root.join("base.txt"), "base\n").expect("io");
    std::fs::create_dir_all(root.join("d")).expect("io");
    std::fs::write(root.join("d/a.txt"), "a\n").expect("io");
    std::fs::write(root.join("f"), "f v1\n").expect("io");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    let porcelain = git_out(root, &["status", "--porcelain"]);
    if !porcelain.is_empty() {
        git_quiet(root, &["commit", "-m", "maw config"]);
        maw(root, &["epoch", "sync"]);
    }
    maw(root, &["ws", "create", "w", "--from", "main"]);
    let w = ws_path(root, "w");
    edit(&w);
    maw(root, &["exec", "w", "--", "git", "add", "-A"]);
    maw(root, &["exec", "w", "--", "git", "commit", "-m", "feat: w"]);
}

/// `w` turns directory `d/` into file `d`.
fn d_becomes_file(w: &Path) {
    std::fs::remove_file(w.join("d/a.txt")).expect("io");
    std::fs::remove_dir(w.join("d")).expect("io");
    std::fs::write(w.join("d"), "merged d\n").expect("io");
}

/// The target root's ignored content inside tracked `d/`.
fn plant_ignored(root: &Path) {
    std::fs::write(root.join("d/.env"), "SECRET=1\n").expect("io");
    std::fs::create_dir_all(root.join("d/target/x")).expect("io");
    std::fs::write(root.join("d/target/x/out.bin"), "build\n").expect("io");
}

fn assert_ignored_kept(root: &Path, context: &str) {
    assert!(
        root.join("d").symlink_metadata().is_ok_and(|m| m.is_dir()),
        "{context}: the user's directory d/ was replaced"
    );
    assert_eq!(read(root, "d/.env"), "SECRET=1\n", "{context}: d/.env lost");
    assert_eq!(
        read(root, "d/target/x/out.bin"),
        "build\n",
        "{context}: d/target/x/out.bin lost"
    );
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

/// The printed `print the merged ...` command for `path`, run through `sh`
/// exactly as printed, must print the merged bytes.
fn assert_printed_command_prints(out: &str, path: &str, root: &Path, expected: &str) {
    let marker = format!("    {path}\n");
    let start = out
        .find(&marker)
        .unwrap_or_else(|| panic!("no report for {path} in:\n{out}"));
    let rest = &out[start..];
    let line = rest
        .lines()
        .find(|l| l.contains("print the merged"))
        .unwrap_or_else(|| panic!("no command for {path} in:\n{out}"));
    let cmd = line
        .split_once(": ")
        .map(|(_, c)| c.trim())
        .expect("command after ': '");
    let run = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(root.join("d").parent().unwrap_or(root))
        .output()
        .expect("run printed command");
    assert!(
        run.status.success(),
        "printed command failed: {cmd}\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), expected, "{cmd}");
}

/// The lead's scenario: a sibling workspace turns `d` into a file; the target
/// root holds `d/.env` and `d/target/x/...`. The target is otherwise clean
/// (ignored files are not dirt), so no snapshot is taken at all.
#[test]
fn merge_dir_to_file_keeps_ignored_content_of_clean_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, d_becomes_file);
    plant_ignored(root);
    let out = merge_w(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "merge failed:\n{text}");
    assert_ignored_kept(root, "clean target");
    assert!(
        !root.join("d/a.txt").exists(),
        "stale tracked d/a.txt removed"
    );
    assert!(
        text.contains("directory_change"),
        "no conflict report:\n{text}"
    );
    assert_printed_command_prints(&text, "d", root, "merged d\n");
    // HEAD and the index hold the merged file. bn-k8848: the index entry
    // carries git's skip-worktree bit, so the user's directory never reads
    // as a deletion of it (no ` D d` for a `git commit -a` to carry).
    assert_eq!(git_out(root, &["show", "HEAD:d"]), "merged d\n");
    assert_eq!(git_out(root, &["status", "--porcelain", "--", "d"]), "");
    assert_eq!(git_out(root, &["ls-files", "-v", "--", "d"]), "S d\n");
}

/// Same, with a dirty target: an uncommitted edit elsewhere, an edit of the
/// tracked `d/a.txt` and an untracked `d/new.txt` inside the directory the
/// merge turns into a file. All of it stays, in the user's directory.
fn dirty_target(root: &Path) {
    plant_ignored(root);
    std::fs::write(root.join("base.txt"), "base\ndirty\n").expect("io");
    std::fs::write(root.join("d/a.txt"), "a\nuser edit\n").expect("io");
    std::fs::write(root.join("d/new.txt"), "untracked\n").expect("io");
}

fn assert_dirty_target_kept(root: &Path, context: &str) {
    assert_ignored_kept(root, context);
    assert_eq!(
        read(root, "base.txt"),
        "base\ndirty\n",
        "{context}: base edit"
    );
    assert_eq!(
        read(root, "d/a.txt"),
        "a\nuser edit\n",
        "{context}: d/a.txt edit"
    );
    assert_eq!(
        read(root, "d/new.txt"),
        "untracked\n",
        "{context}: d/new.txt"
    );
    assert_eq!(
        git_out(root, &["show", "HEAD:d"]),
        "merged d\n",
        "{context}"
    );
}

#[test]
fn merge_dir_to_file_keeps_ignored_content_of_dirty_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, d_becomes_file);
    dirty_target(root);
    let out = merge_w(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "merge failed:\n{text}");
    assert_dirty_target_kept(root, "dirty target");
    assert_printed_command_prints(&text, "d", root, "merged d\n");
}

#[cfg(feature = "failpoints")]
#[test]
fn snapshot_failed_fallback_keeps_ignored_dir_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, d_becomes_file);
    dirty_target(root);
    let out = merge_w(
        root,
        Some("FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT=error:injected"),
    );
    let text = combined(&out);
    assert!(out.status.success(), "merge failed:\n{text}");
    assert_dirty_target_kept(root, "snapshot-failed fallback");
    assert_printed_command_prints(&text, "d", root, "merged d\n");
}

#[cfg(feature = "failpoints")]
#[test]
fn crash_after_clean_then_recover_keeps_ignored_dir_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, d_becomes_file);
    dirty_target(root);
    let crash = merge_w(root, Some("FP_SNAPSHOT_AFTER_CLEAN=abort"));
    assert!(!crash.status.success(), "failpoint did not fire");
    assert_ignored_kept(root, "crash after clean");
    let text = maw(root, &["ws", "merge", "--recover"]);
    assert_dirty_target_kept(root, "crash after clean + --recover");
    assert_printed_command_prints(&text, "d", root, "merged d\n");
}

#[cfg(feature = "failpoints")]
#[test]
fn crash_after_checkout_then_recover_keeps_ignored_dir_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, d_becomes_file);
    dirty_target(root);
    let crash = merge_w(root, Some("FP_CLEANUP_AFTER_DEFAULT_CHECKOUT=abort"));
    assert!(!crash.status.success(), "failpoint did not fire");
    assert_ignored_kept(root, "crash after checkout");
    let text = maw(root, &["ws", "merge", "--recover"]);
    assert_dirty_target_kept(root, "crash after checkout + --recover");
    assert!(
        !text.contains("held changes beyond the interrupted update"),
        "a kept directory is not an edit made since the crash:\n{text}"
    );
    assert_printed_command_prints(&text, "d", root, "merged d\n");
}

/// Item 2: the user replaced tracked file `f` with an EMPTY directory, and
/// the merge changed `f`. The directory survives; the merged `f` is reported.
#[test]
fn merge_keeps_empty_dir_replacing_a_file_the_merge_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, |w| std::fs::write(w.join("f"), "f v2\n").expect("io"));
    std::fs::remove_file(root.join("f")).expect("io");
    std::fs::create_dir(root.join("f")).expect("io");
    let out = merge_w(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "merge failed:\n{text}");
    assert!(
        root.join("f").symlink_metadata().is_ok_and(|m| m.is_dir()),
        "the user's empty directory f/ became a deletion:\n{text}"
    );
    assert_printed_command_prints(&text, "f", root, "f v2\n");
}

/// Item 2, the merge leaves `f` alone: the user's change (file -> empty
/// directory, ignored content too) is theirs and replays as is, unreported.
#[test]
fn merge_keeps_users_dir_replacing_a_file_the_merge_left_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, |w| {
        std::fs::write(w.join("other.txt"), "o\n").expect("io");
    });
    std::fs::remove_file(root.join("f")).expect("io");
    std::fs::create_dir_all(root.join("f/empty")).expect("io");
    std::fs::write(root.join("f/.env"), "S=1\n").expect("io");
    let out = merge_w(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "merge failed:\n{text}");
    assert!(root.join("f/empty").is_dir(), "f/empty lost:\n{text}");
    assert_eq!(read(root, "f/.env"), "S=1\n");
    assert_eq!(read(root, "other.txt"), "o\n");
    assert!(
        !text.contains("directory_change"),
        "the user's own change is not a conflict:\n{text}"
    );
    assert!(
        !text.contains("WARNING"),
        "the replay must go through cleanly:\n{text}"
    );
}

/// `maw ws sync` of a sibling workspace whose tracked `d/` holds ignored
/// content, after the epoch turned `d` into a file.
#[test]
fn sync_keeps_ignored_content_of_sibling_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, |w| {
        std::fs::write(w.join("w.txt"), "w\n").expect("io");
    });
    maw(root, &["ws", "create", "s", "--from", "main"]);
    let s = ws_path(root, "s");
    std::fs::write(s.join("d/.env"), "SIB=1\n").expect("io");
    std::fs::create_dir_all(s.join("d/target")).expect("io");
    std::fs::write(s.join("d/target/o"), "o\n").expect("io");
    // A second workspace turns d into a file and is merged.
    maw(root, &["ws", "create", "v", "--from", "main"]);
    d_becomes_file(&ws_path(root, "v"));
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
        None,
    ));
    let synced = combined(&maw_raw(root, &["ws", "sync", "s"], None));
    let text = format!("{merged}\n{synced}");
    assert_eq!(
        std::fs::read_to_string(s.join("d/.env")).unwrap_or_default(),
        "SIB=1\n",
        "sibling's ignored d/.env lost:\n{text}"
    );
    assert_eq!(
        std::fs::read_to_string(s.join("d/target/o")).unwrap_or_default(),
        "o\n",
        "sibling's ignored d/target/o lost:\n{text}"
    );
    assert!(text.contains("directory_change"), "no report:\n{text}");
    // The kept directory is a reported conflict, not a failed checkout: no
    // materialization "repair" alarm, no pin of it.
    assert!(
        !text.contains("did not materialize cleanly"),
        "kept directory misreported as a materialization failure:\n{text}"
    );
}

/// `maw ws advance` of a DIRTY sibling (auto-rebase skips dirty siblings)
/// whose tracked `d/` holds ignored content, after the epoch turned `d` into
/// a file: snapshot, checkout and replay keep the directory.
#[test]
fn advance_keeps_ignored_content_of_dirty_sibling_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, |w| {
        std::fs::write(w.join("w.txt"), "w\n").expect("io");
    });
    maw(
        root,
        &["ws", "create", "s", "--from", "main", "--persistent"],
    );
    let s = ws_path(root, "s");
    std::fs::write(s.join("d/.env"), "SIB=1\n").expect("io");
    std::fs::write(s.join("base.txt"), "base\nsibling edit\n").expect("io");
    maw(root, &["ws", "create", "v", "--from", "main"]);
    d_becomes_file(&ws_path(root, "v"));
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
        None,
    ));
    let advanced = combined(&maw_raw(root, &["ws", "advance", "s"], None));
    let text = format!("{merged}\n{advanced}");
    assert_eq!(
        std::fs::read_to_string(s.join("d/.env")).unwrap_or_default(),
        "SIB=1\n",
        "sibling's ignored d/.env lost:\n{text}"
    );
    assert_eq!(
        std::fs::read_to_string(s.join("base.txt")).unwrap_or_default(),
        "base\nsibling edit\n",
        "sibling's edit lost:\n{text}"
    );
    assert!(text.contains("directory_change"), "no report:\n{text}");
}

// ---------------------------------------------------------------------------
// bn-13aze follow-up: the symmetric case (an ignored FILE where the merge
// adds a directory), the FF-absorb materializer, and the printed commands.
// ---------------------------------------------------------------------------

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

/// The printed `take the merged version` command for `path` in `ws` must
/// refuse, changing nothing, while the user's entry is in the way, and put
/// the merged version in place once the user's entry is moved aside.
/// Returns the moved-aside path.
fn assert_take_command(out: &str, path: &str, ws: &Path) -> PathBuf {
    let cmd = printed_command(out, path, "take the merged version");
    let before = std::fs::symlink_metadata(ws.join(path)).expect("user's entry is on disk");
    let refused = run_sh(&cmd);
    assert!(
        !refused.status.success(),
        "take command ran over the user's entry: {cmd}"
    );
    let after = std::fs::symlink_metadata(ws.join(path)).expect("user's entry survives");
    assert_eq!(before.file_type(), after.file_type(), "{cmd}");
    let aside = ws.join(format!("{path}.mine"));
    std::fs::rename(ws.join(path), &aside).expect("move aside");
    let ran = run_sh(&cmd);
    assert!(
        ran.status.success(),
        "take command failed once the way was clear: {cmd}\n{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    aside
}

/// `w` adds the tracked directory `.env/` (ignored by `.gitignore`, so
/// force-added) where the target has an ignored FILE `.env`.
fn env_becomes_dir(w: &Path) {
    std::fs::create_dir_all(w.join(".env")).expect("io");
    std::fs::write(w.join(".env/x"), "merged x\n").expect("io");
    let status = Command::new("git")
        .current_dir(w)
        .args(["add", "-f", ".env/x"])
        .status()
        .expect("git add");
    assert!(status.success());
}

fn assert_ignored_file_kept(ws: &Path, context: &str) {
    let meta = std::fs::symlink_metadata(ws.join(".env"))
        .unwrap_or_else(|e| panic!("{context}: .env gone: {e}"));
    assert!(
        meta.is_file(),
        "{context}: the user's ignored file .env was replaced"
    );
    assert_eq!(read(ws, ".env"), "SECRET=1\n", "{context}: .env changed");
}

#[test]
#[cfg(feature = "failpoints")]
fn snapshot_failed_fallback_keeps_already_empty_tracked_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    setup(root, |w| {
        std::fs::remove_file(w.join("d/a.txt")).unwrap();
        std::fs::remove_dir(w.join("d")).unwrap();
    });
    std::fs::remove_file(root.join("d/a.txt")).unwrap();
    let out = merge_w(root, Some("FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT=error"));
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(
        root.join("d").is_dir(),
        "already-empty directory lost: {text}"
    );
    assert!(!root.join("d/a.txt").exists());
}

#[test]
#[cfg(feature = "lfs")]
fn merge_lfs_post_pass_preserves_content_behind_kept_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 0\n",
        "0".repeat(64)
    );
    setup(root, |w| {
        git_quiet(w, &["config", "filter.lfs.process", ""]);
        git_quiet(w, &["config", "filter.lfs.required", "false"]);
        git_quiet(w, &["config", "filter.lfs.clean", "cat"]);
        git_quiet(w, &["config", "filter.lfs.smudge", "cat"]);
        std::fs::write(w.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::create_dir(w.join(".env")).unwrap();
        for name in ["missing.bin", "existing.bin"] {
            std::fs::write(w.join(".env").join(name), &pointer).unwrap();
        }
        git_quiet(w, &["add", "-f", ".env"]);
    });
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("existing.bin"), &pointer).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join(".env")).unwrap();
    let out = merge_w(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("directory_change"), "{text}");
    assert_eq!(
        std::fs::read_link(root.join(".env")).unwrap(),
        outside.path()
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("existing.bin")).unwrap(),
        pointer
    );
    assert!(!outside.path().join("missing.bin").exists());
}

#[test]
fn take_command_treats_kept_filename_as_literal_pathspec() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let path = ":(glob)**";
    setup(root, |w| {
        std::fs::write(w.join(path), "merged file\n").unwrap();
    });
    std::fs::create_dir(root.join(path)).unwrap();
    std::fs::write(root.join(path).join(".env"), "secret\n").unwrap();
    let out = merge_w(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    std::fs::write(root.join("base.txt"), "edits after merge\n").unwrap();
    let aside = assert_take_command(&text, path, root);
    assert_eq!(read(root, "base.txt"), "edits after merge\n");
    assert_eq!(read(root, path), "merged file\n");
    assert_eq!(
        std::fs::read_to_string(aside.join(".env")).unwrap(),
        "secret\n"
    );
}

#[test]
fn clean_target_take_command_for_kept_directory_works_as_printed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, d_becomes_file);
    plant_ignored(root);
    let text = combined(&merge_w(root, None));
    assert_ignored_kept(root, "before take");
    let aside = assert_take_command(&text, "d", root);
    assert_eq!(read(root, "d"), "merged d\n");
    assert_eq!(
        std::fs::read_to_string(aside.join(".env")).expect("aside"),
        "SECRET=1\n"
    );
    assert_eq!(git_out(root, &["status", "--porcelain", "--", "d"]), "");
}

fn merge_into_ignored_file(fp: Option<&str>, crash_then_recover: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, env_becomes_dir);
    std::fs::write(root.join(".env"), "SECRET=1\n").expect("io");
    std::fs::write(root.join("base.txt"), "base\ndirty\n").expect("io");
    let out = merge_w(root, fp);
    let mut text = combined(&out);
    if crash_then_recover {
        assert!(!out.status.success(), "failpoint did not fire:\n{text}");
        assert_ignored_file_kept(root, "after the crash");
        text = maw(root, &["ws", "merge", "--recover"]);
    } else {
        assert!(out.status.success(), "merge failed:\n{text}");
    }
    let context = format!("{fp:?}");
    assert_ignored_file_kept(root, &context);
    assert_eq!(read(root, "base.txt"), "base\ndirty\n", "{context}");
    assert_eq!(git_out(root, &["show", "HEAD:.env/x"]), "merged x\n");
    assert!(text.contains("merged (w): directory"), "{context}:\n{text}");
    assert!(
        !text.contains("held changes beyond the interrupted update"),
        "a kept file is not an edit made since the crash:\n{text}"
    );
    let list = printed_command(&text, ".env", "list the merged files");
    let listed = run_sh(&list);
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        ".env/x\n",
        "{list}"
    );
    let aside = assert_take_command(&text, ".env", root);
    assert_eq!(read(root, ".env/x"), "merged x\n", "{context}");
    assert_eq!(std::fs::read_to_string(aside).expect("aside"), "SECRET=1\n");
}

#[test]
fn merge_keeps_ignored_file_where_merge_adds_directory() {
    merge_into_ignored_file(None, false);
}

#[cfg(feature = "failpoints")]
#[test]
fn snapshot_failed_fallback_keeps_ignored_file_where_merge_adds_directory() {
    merge_into_ignored_file(
        Some("FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT=error:injected"),
        false,
    );
}

#[cfg(feature = "failpoints")]
#[test]
fn crash_after_checkout_keeps_ignored_file_where_merge_adds_directory() {
    merge_into_ignored_file(Some("FP_CLEANUP_AFTER_DEFAULT_CHECKOUT=abort"), true);
}

#[cfg(feature = "failpoints")]
#[test]
fn crash_after_clean_keeps_ignored_file_where_merge_adds_directory() {
    merge_into_ignored_file(Some("FP_SNAPSHOT_AFTER_CLEAN=abort"), true);
}

/// A workspace `s` holds the ignored file `.env`; another merge adds the
/// tracked directory `.env/`; `op` brings `s` up to date.
fn sibling_ignored_file(persistent: bool, dirty: bool, op: &[&str]) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, |w| {
        std::fs::write(w.join("w.txt"), "w\n").expect("io");
    });
    let mut create = vec!["ws", "create", "s", "--from", "main"];
    if persistent {
        create.push("--persistent");
    }
    maw(root, &create);
    let s = ws_path(root, "s");
    std::fs::write(s.join(".env"), "SECRET=1\n").expect("io");
    if dirty {
        std::fs::write(s.join("base.txt"), "base\nsibling edit\n").expect("io");
    }
    maw(root, &["ws", "create", "v", "--from", "main"]);
    env_becomes_dir(&ws_path(root, "v"));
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
        None,
    ));
    let synced = combined(&maw_raw(root, op, None));
    let text = format!("{merged}\n{synced}");
    assert_ignored_file_kept(&s, &text);
    if dirty {
        assert_eq!(read(&s, "base.txt"), "base\nsibling edit\n", "{text}");
    }
    assert!(
        text.contains("merged (epoch): directory"),
        "no report:\n{text}"
    );
    assert!(
        !text.contains("did not materialize cleanly"),
        "kept file misreported as a materialization failure:\n{text}"
    );
    let aside = assert_take_command(&text, ".env", &s);
    assert_eq!(read(&s, ".env/x"), "merged x\n");
    assert_eq!(std::fs::read_to_string(aside).expect("aside"), "SECRET=1\n");
}

#[test]
fn sync_keeps_ignored_file_of_sibling_where_epoch_adds_directory() {
    sibling_ignored_file(false, false, &["ws", "sync", "s"]);
}

#[test]
fn advance_keeps_ignored_file_of_dirty_sibling_where_epoch_adds_directory() {
    sibling_ignored_file(true, true, &["ws", "advance", "s"]);
}

/// bn-13aze (2): an absorbed commit. A commit lands on `main` outside maw
/// (here: on the repo root) turning `e` into a file while a clean sibling `s`
/// holds an EMPTY directory `e` (and `f`: an ignored file where the commit adds
/// `f/x`). The next merge absorbs the commit; syncing `s` then keeps both of
/// the user's entries, and reports them.
#[test]
fn sync_after_ff_absorb_keeps_sibling_empty_dir_and_ignored_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    setup(root, |w| {
        std::fs::write(w.join("w.txt"), "w\n").expect("io");
    });
    std::fs::write(root.join(".gitignore"), ".env\ntarget/\nff\n").expect("io");
    git_quiet(root, &["add", ".gitignore"]);
    git_quiet(root, &["commit", "-m", "ignore ff"]);
    maw(root, &["epoch", "sync"]);
    maw(root, &["ws", "create", "s", "--from", "main"]);
    let s = ws_path(root, "s");
    std::fs::create_dir(s.join("ee")).expect("io");
    std::fs::write(s.join("ff"), "user f\n").expect("io");
    // Out-of-maw commit on main.
    std::fs::write(root.join("ee"), "upstream e\n").expect("io");
    std::fs::create_dir(root.join("ff")).expect("io");
    std::fs::write(root.join("ff/x"), "upstream f/x\n").expect("io");
    git_quiet(root, &["add", "-f", "ee", "ff/x"]);
    git_quiet(root, &["commit", "-m", "upstream"]);
    let text = combined(&merge_w(root, None));
    assert!(
        text.contains("Absorbed 1 upstream commit"),
        "no FF absorb:\n{text}"
    );
    let text = combined(&maw_raw(root, &["ws", "sync", "s"], None));
    assert!(
        std::fs::symlink_metadata(s.join("ee")).is_ok_and(|m| m.is_dir()),
        "sibling's empty directory ee was replaced:\n{text}"
    );
    assert_eq!(read(&s, "ff"), "user f\n", "{text}");
    assert!(text.contains("    ee\n"), "ee not reported:\n{text}");
    assert!(text.contains("    ff\n"), "ff not reported:\n{text}");
    let aside = assert_take_command(&text, "ee", &s);
    assert_eq!(read(&s, "ee"), "upstream e\n");
    assert!(aside.is_dir());
}
