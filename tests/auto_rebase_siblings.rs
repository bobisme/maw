//! Integration tests for what `maw ws merge` does about the workspaces that are
//! not part of it (bn-3vf5). It used to rebase them; since bn-1gy5s it only
//! says how they stand, and they take main's changes with their own next
//! command.
//!
//! Each test spins up a `TestRepo`, populates a few workspaces, runs a
//! merge that advances the epoch, and asserts what it says of the non-merged
//! workspaces, and that they get the changes without losing work.

mod manifold_common;

use manifold_common::TestRepo;

/// Read a manifold ref from the bare repo. Returns the OID, or None.
fn read_ref(repo: &TestRepo, refname: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", refname])
        .current_dir(repo.root())
        .output()
        .expect("failed to run git");
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn workspace_epoch_ref(repo: &TestRepo, name: &str) -> Option<String> {
    read_ref(repo, &format!("refs/manifold/epoch/ws/{name}"))
}

/// The merge's line about a workspace.
fn line_of<'a>(stdout: &'a str, ws: &str) -> &'a str {
    stdout
        .lines()
        .find(|line| line.starts_with(&format!("  {ws} \u{2014} ")))
        .unwrap_or_else(|| panic!("no line about '{ws}':\n{stdout}"))
}

fn epoch_current(repo: &TestRepo) -> String {
    read_ref(repo, "refs/manifold/epoch/current").expect("epoch ref")
}

fn make_commit(repo: &TestRepo, ws: &str, file: &str, content: &str, msg: &str) {
    repo.add_file(ws, file, content);
    repo.git_in_workspace(ws, &["add", "-A"]);
    repo.git_in_workspace(ws, &["commit", "-m", msg]);
}

// ---------------------------------------------------------------------------
// Test 1: 3-workspace batch — clean / conflict / dirty
// ---------------------------------------------------------------------------

/// Three siblings: one replays cleanly, one has a textual conflict on a
/// path the merge also touched, one is dirty.
#[test]
fn merge_reports_three_siblings_mixed_outcomes() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);

    // Source workspace whose merge advances the epoch.
    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(
        &repo,
        "merger",
        "shared.txt",
        "merger update\n",
        "merger: edit shared",
    );
    // Sibling 1 — clean replay: edits a different file.
    repo.maw_ok(&["ws", "create", "sib-clean"]);
    make_commit(
        &repo,
        "sib-clean",
        "clean_file.txt",
        "clean change\n",
        "sib-clean: add file",
    );
    // Sibling 2 — should conflict: edits the same `shared.txt`.
    repo.maw_ok(&["ws", "create", "sib-conflict"]);
    make_commit(
        &repo,
        "sib-conflict",
        "shared.txt",
        "sib-conflict update\n",
        "sib-conflict: edit shared",
    );
    // Sibling 3 — dirty: uncommitted change.
    repo.maw_ok(&["ws", "create", "sib-dirty"]);
    repo.add_file("sib-dirty", "dirty.txt", "uncommitted\n");

    let epoch_before = epoch_current(&repo);
    let stdout = repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge merger"]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(
        epoch_before, epoch_after,
        "epoch must advance for the merger merge"
    );

    // Each sibling should appear in the summary.
    assert!(
        stdout.contains("OTHER WORKSPACES: none was changed"),
        "header missing from output:\n{stdout}"
    );
    assert!(
        line_of(&stdout, "sib-clean")
            .contains("behind, takes main's changes cleanly (1 commit(s))"),
        "{stdout}"
    );
    let conflict = line_of(&stdout, "sib-conflict");
    assert!(
        conflict.contains("CONFLICT: 1 file(s) conflict with main")
            && conflict.contains("shared.txt"),
        "{stdout}"
    );
    assert!(
        line_of(&stdout, "sib-dirty").contains("behind, nothing to merge"),
        "{stdout}"
    );

    // None was moved.
    for name in ["sib-clean", "sib-conflict", "sib-dirty"] {
        assert_eq!(
            workspace_epoch_ref(&repo, name).expect("ref should exist"),
            epoch_before,
            "{name} must stay at the old epoch"
        );
    }

    // bn-103k: once the clean sibling took the changes, its worktree must be
    // CLEAN — no phantom 'M' lines from blobs that the rebase touched but the
    // worktree never saw.
    repo.maw_ok(&["exec", "sib-clean", "--", "git", "status"]);
    assert_eq!(
        workspace_epoch_ref(&repo, "sib-clean").expect("ref"),
        epoch_after
    );
    assert!(
        repo.dirty_files("sib-clean").is_empty(),
        "sib-clean worktree must be clean after its replay, got: {:?}",
        repo.dirty_files("sib-clean")
    );
    // The dirty sibling's worktree still has its uncommitted file, also after
    // its next git command.
    repo.maw_ok(&["exec", "sib-dirty", "--", "git", "status"]);
    assert_eq!(
        repo.read_file("sib-dirty", "dirty.txt").as_deref(),
        Some("uncommitted\n"),
        "sib-dirty's uncommitted file must survive"
    );
}

// ---------------------------------------------------------------------------
// Test 2: opt-out via --no-auto-rebase
// ---------------------------------------------------------------------------

/// Without the check, the merge says nothing about the others; `maw exec` finds
/// a conflict by itself.
#[test]
fn opt_out_via_flag_does_not_hide_a_conflict() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(
        &repo,
        "merger",
        "shared.txt",
        "merger update\n",
        "merger: edit",
    );
    repo.maw_ok(&["ws", "create", "stale-sib"]);
    make_commit(
        &repo,
        "stale-sib",
        "shared.txt",
        "stale-sib content\n",
        "stale-sib: edit",
    );

    let epoch_before = epoch_current(&repo);
    let stdout = repo.maw_ok(&[
        "ws",
        "merge",
        "merger",
        "--no-auto-rebase",
        "--message",
        "feat: merge merger no auto",
    ]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(epoch_before, epoch_after);

    assert!(
        !stdout.contains("OTHER WORKSPACES") && !stdout.contains("stale-sib"),
        "nothing about the others with --no-auto-rebase:\n{stdout}"
    );
    // The sibling's epoch ref is unchanged.
    assert_eq!(
        workspace_epoch_ref(&repo, "stale-sib").expect("ref"),
        epoch_before,
        "stale-sib must remain at old epoch when --no-auto-rebase is set"
    );
    let out = repo.maw_raw_exact(&["exec", "stale-sib", "--", "true"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("CONFLICT: 1 file(s) conflict with main since 1 merge ago: shared.txt"),
        "{stderr}"
    );
}

// ---------------------------------------------------------------------------
// Test 3: opt-out via config
// ---------------------------------------------------------------------------

#[test]
fn opt_out_via_config_leaves_siblings_stale() {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", "base\n")]);

    // Write the manifold config setting auto_rebase_siblings = false.
    let config_path = repo.root().join(".manifold").join("config.toml");
    std::fs::write(
        &config_path,
        "[repo]\nbranch = \"main\"\n\n[merge]\nauto_rebase_siblings = false\n",
    )
    .expect("write config.toml");

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(&repo, "merger", "a.txt", "merger update\n", "merger: edit");
    repo.maw_ok(&["ws", "create", "cfg-sib"]);
    make_commit(
        &repo,
        "cfg-sib",
        "side.txt",
        "cfg-sib content\n",
        "cfg-sib: add",
    );

    let epoch_before = epoch_current(&repo);
    let stdout = repo.maw_ok(&[
        "ws",
        "merge",
        "merger",
        "--message",
        "feat: merge merger config off",
    ]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(epoch_before, epoch_after);

    assert!(
        !stdout.contains("OTHER WORKSPACES") && !stdout.contains("cfg-sib"),
        "nothing about the others when merge.auto_rebase_siblings = false:\n{stdout}"
    );
    assert_eq!(
        workspace_epoch_ref(&repo, "cfg-sib").expect("ref"),
        epoch_before,
        "cfg-sib must remain at old epoch"
    );
}

// ---------------------------------------------------------------------------
// Test 4: a sibling advances with its own next git command.
// ---------------------------------------------------------------------------

#[test]
fn next_git_command_advances_clean_sibling_refs() {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(&repo, "merger", "a.txt", "v1\n", "merger: v1");

    repo.maw_ok(&["ws", "create", "sibling"]);
    make_commit(
        &repo,
        "sibling",
        "side.txt",
        "side content\n",
        "sibling: add side",
    );

    let epoch_before = epoch_current(&repo);
    let _ = repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge"]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(epoch_before, epoch_after);
    assert_eq!(
        workspace_epoch_ref(&repo, "sibling").expect("ref"),
        epoch_before,
        "not the merge's to move"
    );

    // sibling's epoch ref should advance to the new epoch, and as of bn-103k
    // `git status` shows no phantom 'M' files.
    repo.maw_ok(&["exec", "sibling", "--", "git", "status"]);
    assert_eq!(
        workspace_epoch_ref(&repo, "sibling").expect("ref"),
        epoch_after,
        "sibling ref must advance"
    );
    assert!(
        repo.dirty_files("sibling").is_empty(),
        "sibling worktree must be clean after its replay, got: {:?}",
        repo.dirty_files("sibling")
    );
}

// ---------------------------------------------------------------------------
// Test 5a: sibling lock held by another process. A merge that does not write
// to the sibling does not need it; one that has to move it refuses.
// ---------------------------------------------------------------------------

#[test]
fn a_locked_sibling_is_reported_and_not_merged() {
    use fs4::fs_std::FileExt;
    use std::fs::OpenOptions;

    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(&repo, "merger", "a.txt", "v1\n", "merger: v1");

    repo.maw_ok(&["ws", "create", "locked-sib"]);
    make_commit(&repo, "locked-sib", "side.txt", "side\n", "locked-sib: add");

    // Manually grab the rebase lock for "locked-sib".
    let lock_dir = repo.root().join(".manifold").join("locks").join("rebase");
    std::fs::create_dir_all(&lock_dir).expect("create lock dir");
    let lock_path = lock_dir.join("locked-sib.lock");
    let lock_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock file");
    lock_file
        .try_lock_exclusive()
        .expect("acquire lock for test");

    let epoch_before = epoch_current(&repo);
    let stdout = repo.maw_ok(&[
        "ws",
        "merge",
        "merger",
        "--message",
        "feat: merge with locked sib",
    ]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(epoch_before, epoch_after);

    assert!(
        line_of(&stdout, "locked-sib").contains("behind, takes main's changes cleanly"),
        "{stdout}"
    );
    let head = repo.workspace_head("locked-sib");
    let refused = repo.maw_fails(&["ws", "merge", "locked-sib", "--message", "feat: locked"]);
    assert!(
        refused.contains("Another rebase is in progress for workspace 'locked-sib'"),
        "{refused}"
    );
    assert_eq!(
        (
            workspace_epoch_ref(&repo, "locked-sib").expect("ref"),
            repo.workspace_head("locked-sib"),
            epoch_current(&repo),
        ),
        (epoch_before, head, epoch_after),
        "nothing may move while the lock is held"
    );

    drop(lock_file);
    repo.maw_ok(&["ws", "merge", "locked-sib", "--message", "feat: locked"]);
    assert_eq!(
        repo.read_file("default", "side.txt").as_deref(),
        Some("side\n")
    );
}

// ---------------------------------------------------------------------------
// Test 5: a sibling without commits, whose base epoch matched before the merge.
// ---------------------------------------------------------------------------

#[test]
fn a_sibling_without_commits_is_behind_until_it_syncs() {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", "base\n")]);

    // First merge — advances the epoch.
    repo.maw_ok(&["ws", "create", "first"]);
    make_commit(&repo, "first", "a.txt", "v1\n", "first: v1");
    repo.maw_ok(&["ws", "merge", "first", "--message", "feat: first"]);

    // Now create a sibling at the new epoch and a separate merger.
    repo.maw_ok(&["ws", "create", "uptodate"]);
    repo.maw_ok(&["ws", "create", "merger2"]);
    make_commit(&repo, "merger2", "b.txt", "merger2 content\n", "merger2: b");

    let epoch_before = epoch_current(&repo);
    let stdout = repo.maw_ok(&["ws", "merge", "merger2", "--message", "feat: merge merger2"]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(epoch_before, epoch_after);

    // `uptodate` was created at epoch_before, so before the merger2 merge it
    // matched the current epoch. Now it is behind, and nothing of it is lost
    // or left to merge.
    assert!(
        line_of(&stdout, "uptodate").contains("behind, nothing to merge"),
        "{stdout}"
    );
    repo.maw_ok(&["ws", "sync", "uptodate"]);
    assert_eq!(
        workspace_epoch_ref(&repo, "uptodate").expect("ref"),
        epoch_after,
        "uptodate sibling should advance to new epoch"
    );
    assert_eq!(
        repo.read_file("uptodate", "b.txt").as_deref(),
        Some("merger2 content\n")
    );
}

// ---------------------------------------------------------------------------
// Test 6 (bn-103k): conflict markers from a sibling's sync land on disk so
// `maw ws resolve --list` finds them.
// ---------------------------------------------------------------------------

#[test]
fn sync_writes_conflict_markers_to_sibling_worktree() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(
        &repo,
        "merger",
        "shared.txt",
        "merger update\n",
        "merger: edit shared",
    );
    // Sibling edits the SAME path — its sync will produce conflicts.
    repo.maw_ok(&["ws", "create", "sib-conflict"]);
    make_commit(
        &repo,
        "sib-conflict",
        "shared.txt",
        "sib-conflict update\n",
        "sib-conflict: edit shared",
    );

    let _ = repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge"]);
    repo.maw_ok(&["ws", "sync", "sib-conflict"]);

    // The rebased HEAD's tree contains conflict markers; the sibling's
    // worktree must also contain them now (bn-103k).
    let body = repo
        .read_file("sib-conflict", "shared.txt")
        .expect("shared.txt should exist in sib-conflict worktree");
    assert!(
        body.contains("<<<<<<<") && body.contains(">>>>>>>"),
        "conflict markers should be visible on disk:\n{body}"
    );

    // `maw ws resolve --list` should see those conflicts.
    let listing = repo.maw_ok(&["ws", "resolve", "sib-conflict", "--list"]);
    assert!(
        listing.contains("shared.txt"),
        "resolve --list must find the conflicted file:\n{listing}"
    );
}

// ---------------------------------------------------------------------------
// Test 7 (bn-103k): a dirty sibling does not abort the parent merge, also if it
// is dirty where the merge changed something.
// ---------------------------------------------------------------------------

#[test]
fn dirty_sibling_does_not_abort_parent_merge() {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(&repo, "merger", "a.txt", "merger v1\n", "merger: v1");

    repo.maw_ok(&["ws", "create", "sib-dirty"]);
    repo.add_file("sib-dirty", "draft.txt", "in progress\n");
    repo.modify_file("sib-dirty", "a.txt", "my draft\n");
    // No commit — workspace is dirty.

    let epoch_before = epoch_current(&repo);
    let stdout = repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge"]);
    let epoch_after = epoch_current(&repo);
    assert_ne!(epoch_before, epoch_after, "parent merge must succeed");
    assert!(line_of(&stdout, "sib-dirty").contains("behind"), "{stdout}");

    // Neither the merge nor the next git command touches the drafts.
    repo.maw_ok(&["exec", "sib-dirty", "--", "git", "status"]);
    assert_eq!(
        workspace_epoch_ref(&repo, "sib-dirty").expect("ref"),
        epoch_before,
        "dirty sibling refs must NOT advance"
    );
    for (file, content) in [("draft.txt", "in progress\n"), ("a.txt", "my draft\n")] {
        assert_eq!(
            repo.read_file("sib-dirty", file).as_deref(),
            Some(content),
            "dirty sibling's uncommitted edit must be untouched"
        );
    }
}

// ---------------------------------------------------------------------------
// Test 8 (bn-103k): subsequent `maw ws sync` succeeds without manual
// `git stash` ceremony — the regression that motivated bn-103k.
// ---------------------------------------------------------------------------

#[test]
fn sibling_can_run_ws_sync_immediately_after_a_merge() {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(&repo, "merger", "a.txt", "merger v1\n", "merger: v1");

    repo.maw_ok(&["ws", "create", "sib"]);
    make_commit(&repo, "sib", "side.txt", "side\n", "sib: side");

    let _ = repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge"]);

    // Pre bn-103k this would fail with "uncommitted changes" because
    // post-merge sib's worktree showed phantom 'M' lines.
    let out = repo.maw_raw(&["ws", "sync", "sib"]);
    assert!(
        out.status.success(),
        "ws sync after a merge must succeed without stash ceremony.\n\
         stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// bn-1abp: whoever works in a workspace is told when its files change
// ---------------------------------------------------------------------------

/// The git command that brings main's changes says so and names the files, ONCE.
#[test]
fn exec_names_the_files_a_replay_changed_once() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(
        &repo,
        "merger",
        "shared.txt",
        "merger update\n",
        "merger: edit shared",
    );
    repo.maw_ok(&["ws", "create", "sib"]);
    make_commit(
        &repo,
        "sib",
        "sib_file.txt",
        "sib change\n",
        "sib: add file",
    );
    repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge merger"]);

    let out = repo.maw_raw_exact(&["exec", "sib", "--", "git", "status", "--short"]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("replaying its 1 commit(s)")
            && stderr.contains("1 file(s) changed, re-read them before editing: shared.txt"),
        "the replay must name the files it changed, stderr: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "stdout belongs to the command: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    let out2 = repo.maw_raw_exact(&["exec", "sib", "--", "git", "status", "--short"]);
    assert!(out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.is_empty(), "nothing to say again: {stderr2}");
}

/// A dirty sibling is not touched, so it is not told that files changed.
#[test]
fn exec_in_a_dirty_sibling_does_not_claim_a_change() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);

    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(
        &repo,
        "merger",
        "shared.txt",
        "merger update\n",
        "merger: edit shared",
    );
    repo.maw_ok(&["ws", "create", "sib-dirty"]);
    repo.add_file("sib-dirty", "dirty.txt", "uncommitted\n");
    repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge merger"]);

    let out = repo.maw_raw_exact(&["exec", "sib-dirty", "--", "git", "status", "--short"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("has uncommitted changes") && !stderr.contains("re-read"),
        "{stderr}"
    );
    assert_eq!(
        repo.read_file("sib-dirty", "shared.txt").as_deref(),
        Some("base\n")
    );
}

/// While git is in the middle of an operation of its own, a git command does
/// not move HEAD under it, although the worktree may be clean.
#[test]
fn exec_does_not_replay_during_a_git_operation() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);
    repo.maw_ok(&["ws", "create", "merger"]);
    make_commit(&repo, "merger", "shared.txt", "v1\n", "merger: edit");
    repo.maw_ok(&["ws", "create", "sib"]);
    make_commit(&repo, "sib", "one.txt", "1\n", "sib: one");
    make_commit(&repo, "sib", "two.txt", "2\n", "sib: two");
    repo.maw_ok(&["ws", "merge", "merger", "--message", "feat: merge merger"]);

    repo.git_in_workspace("sib", &["bisect", "start", "HEAD", "HEAD~2"]);
    let head = repo.workspace_head("sib");
    let out = repo.maw_raw_exact(&["exec", "sib", "--", "git", "log", "--oneline"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not synced during a git"), "{stderr}");
    assert_eq!(repo.workspace_head("sib"), head);
}
