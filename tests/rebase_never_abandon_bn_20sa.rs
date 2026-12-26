//! Integration tests for bn-20sa: rebase `set_head` never-abandon guard,
//! reflog trail, and oplog visibility.
//!
//! # What bn-20sa protects against
//!
//! The live incidents (sigil bn-3d4a, maw bn-1qtj) showed the following failure
//! mode:
//!
//!   1. Workspace owner commits (HEAD → C1, parent = `old_epoch`).
//!   2. A concurrent agent merges an unrelated workspace → epoch advances to
//!      `new_epoch`.
//!   3. The sibling auto-rebase of that time (gone since bn-1gy5s, but `maw ws
//!      sync` and `maw exec` run the same rebase) opens the workspace:
//!      - Locks it (OK).
//!      - Re-checks dirty state (OK, clean).
//!      - Calls the rebase with `old_epoch`, `new_epoch`.
//!      - Inside: `commits = walk_commits(old_epoch, HEAD)` — the walk somehow
//!        returns an empty list despite HEAD being 1 commit ahead.
//!      - Since `commits.is_empty()`, the code falls into the fast-forward path
//!        and calls `set_head(new_epoch)` — abandoning C1 silently.
//!
//! The guard (bn-20sa Part 1) refuses step 3 when HEAD carries exclusive work
//! (`head_git != old_git`) but `replayed == 0`.
//!
//! # Tests
//!
//! 1. Guard integration: `maw ws sync --rebase` on a workspace 1-commit ahead
//!    succeeds (the normal-replay path).  The workspace had its content preserved
//!    after rebase.
//!
//! 2. Guard unit: directly test that `check_never_abandon_invariant` (if
//!    exposed) or via integration that the error fires when expected.
//!    We achieve this via an integration test that uses failpoints to make the
//!    walk return 0 commits while the workspace is 1 ahead.
//!
//! 3. Reflog trail: after a `maw ws sync --rebase`, `git -C ws reflog` shows
//!    the maw `set_head` entry.
//!
//! 4. Oplog visibility: after the replay before a git command, `maw ws history
//!    <ws>` shows a `rebase` entry.

mod manifold_common;

use manifold_common::TestRepo;

// ---------------------------------------------------------------------------
// Helper utilities
// ---------------------------------------------------------------------------

/// Commit all staged + unstaged changes in the workspace.
fn commit_all(repo: &TestRepo, workspace: &str, message: &str) {
    repo.git_in_workspace(workspace, &["add", "-A"]);
    repo.git_in_workspace(workspace, &["commit", "-m", message]);
}

/// Read HEAD of workspace via git.
fn workspace_head(repo: &TestRepo, workspace: &str) -> String {
    repo.workspace_head(workspace)
}

/// Read `maw ws history <ws>` output.
fn ws_history(repo: &TestRepo, workspace: &str) -> String {
    repo.maw_ok(&["ws", "history", workspace])
}

// ---------------------------------------------------------------------------
// Test 1: normal replay still passes (regression guard)
// ---------------------------------------------------------------------------

/// A workspace 1 commit ahead of epoch is rebased cleanly onto the new epoch.
/// The commit content is preserved and the workspace head advances.
///
/// This is the NORMAL path — the never-abandon guard must NOT fire here.
#[test]
fn rebase_preserves_single_commit_normal_path() {
    let repo = TestRepo::new();
    repo.seed_files(&[("base.txt", "base\n")]);

    // Create workspace, add 1 commit.
    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("alice", "alice.txt", "alice work\n");
    commit_all(&repo, "alice", "feat: alice work");
    let alice_head_before = workspace_head(&repo, "alice");

    // Advance epoch via another workspace.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "unrelated.txt", "advance\n");
    commit_all(&repo, "advancer", "chore: advance epoch");
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    // Alice should now be stale with 1 commit ahead.
    let new_epoch = repo.current_epoch();

    // Sync alice with rebase — the guard must not fire.
    repo.maw_ok(&["ws", "sync", "alice"]);

    let alice_head_after = workspace_head(&repo, "alice");
    // HEAD must have advanced (not be the same — it was rebased).
    assert_ne!(
        alice_head_before, alice_head_after,
        "HEAD should advance after rebase"
    );
    // alice.txt must still be present in the workspace.
    assert!(
        repo.file_exists("alice", "alice.txt"),
        "alice.txt must survive the rebase"
    );
    // The new head should be downstream of the new epoch.
    let is_ancestor_ok = std::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", &new_epoch, &alice_head_after])
        .current_dir(repo.root())
        .status()
        .expect("git merge-base")
        .success();
    assert!(
        is_ancestor_ok,
        "alice's rebased HEAD must be downstream of the new epoch"
    );
}

// ---------------------------------------------------------------------------
// Test 2: neither a merge nor the next git command abandons a
// 1-commit-ahead workspace
// ---------------------------------------------------------------------------

/// Regression test for the bn-1qtj/bn-3d4a incident shape:
///   - alice commits 1 commit (ahead of old epoch)
///   - another workspace merges, advancing the epoch
///   - the merge leaves alice alone (bn-1gy5s); alice's next git command
///     rebases it
///
/// The commit MUST survive as a replayed twin: alice's HEAD is then 1 commit
/// ahead of the new epoch.
#[test]
fn exec_replay_does_not_abandon_committed_workspace() {
    let repo = TestRepo::new();
    repo.seed_files(&[("shared.txt", "base\n")]);

    // Create alice workspace.
    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("alice", "alice_work.txt", "precious work\n");
    commit_all(&repo, "alice", "feat: alice precious work");
    let alice_commit_before = workspace_head(&repo, "alice");

    // A peer merges an unrelated workspace.
    repo.maw_ok(&["ws", "create", "peer"]);
    repo.add_file("peer", "peer.txt", "peer change\n");
    commit_all(&repo, "peer", "chore: peer");
    let new_epoch_before_merge = repo.current_epoch();

    let merge_output = repo.maw_ok(&[
        "ws",
        "merge",
        "peer",
        "--destroy",
        "--message",
        "merge peer",
    ]);
    let new_epoch = repo.current_epoch();
    assert_ne!(
        new_epoch_before_merge, new_epoch,
        "epoch must advance after merge"
    );

    assert_eq!(
        workspace_head(&repo, "alice"),
        alice_commit_before,
        "the merge must not move alice"
    );
    assert!(
        merge_output.contains("alice"),
        "merge output should say how alice stands:\n{merge_output}"
    );

    // The next git command must produce a REPLAYED twin on the new epoch, not
    // abandon alice_commit_before.
    repo.maw_ok(&["exec", "alice", "--", "git", "status"]);
    assert_eq!(
        repo.git_in_workspace("alice", &["log", "--format=%P %s", "-1"])
            .trim(),
        format!("{new_epoch} feat: alice precious work"),
        "alice's HEAD must be its commit, replayed onto the new epoch"
    );
    assert_eq!(
        repo.read_file("alice", "alice_work.txt").as_deref(),
        Some("precious work\n"),
        "alice_work.txt must survive"
    );
}

// ---------------------------------------------------------------------------
// Test 3: reflog trail — set_head writes a reflog entry
// ---------------------------------------------------------------------------

/// After a `maw ws sync --rebase`, the workspace's git reflog for HEAD must
/// contain at least one entry written by maw (format: `"maw: set_head (rebase)"`).
#[test]
fn sync_rebase_writes_reflog_entry() {
    let repo = TestRepo::new();
    repo.seed_files(&[("base.txt", "base\n")]);

    // Create workspace with 1 commit.
    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("alice", "work.txt", "work\n");
    commit_all(&repo, "alice", "feat: add work");

    // Advance epoch.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "other.txt", "other\n");
    commit_all(&repo, "advancer", "chore: advance");
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    // Sync alice — this triggers set_head which now writes a reflog entry.
    repo.maw_ok(&["ws", "sync", "alice"]);

    // Check the reflog.
    let ws_path = repo.workspace_path("alice");
    let reflog_out = std::process::Command::new("git")
        .args(["reflog", "HEAD"])
        .current_dir(&ws_path)
        .output()
        .expect("git reflog");
    let reflog_text = String::from_utf8_lossy(&reflog_out.stdout).to_string();

    // git reflog output may be empty for a new worktree that only has our
    // custom entry (git itself doesn't write entries for operations that bypass
    // its own reflog machinery). Check the raw log file instead.
    let git_dir_path = {
        // For a linked worktree, the .git file contains the gitdir path.
        let git_file = ws_path.join(".git");
        let content = std::fs::read_to_string(&git_file).expect("read .git");
        let gitdir = content.trim().trim_start_matches("gitdir: ");
        ws_path.join(gitdir)
    };
    let log_path = git_dir_path.join("logs").join("HEAD");

    assert!(
        log_path.exists(),
        "logs/HEAD must exist after set_head (bn-20sa reflog trail): {}",
        log_path.display()
    );

    let log_content = std::fs::read_to_string(&log_path).expect("read logs/HEAD");
    assert!(
        log_content.contains("maw: set_head"),
        "logs/HEAD must contain the maw: set_head entry (bn-20sa):\n{log_content}"
    );

    let _ = reflog_text; // also captured for debugging if needed
}

// ---------------------------------------------------------------------------
// Test 4: oplog visibility — the replay before a git command appears in
// `maw ws history`
// ---------------------------------------------------------------------------

/// After the replay before a git command, `maw ws history <ws>` must show a
/// `rebase` entry with the correct operation type.
///
/// Before bn-20sa, `maw ws history` showed only `[create]` even after multiple
/// automatic rebases.
#[test]
fn exec_replay_visible_in_oplog() {
    let repo = TestRepo::new();
    repo.seed_files(&[("base.txt", "base\n")]);

    // Create alice (will be behind).
    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("alice", "alice.txt", "alice\n");
    commit_all(&repo, "alice", "feat: alice");

    // Create peer, merge it.
    repo.maw_ok(&["ws", "create", "peer"]);
    repo.add_file("peer", "peer.txt", "peer\n");
    commit_all(&repo, "peer", "chore: peer");
    repo.maw_ok(&[
        "ws",
        "merge",
        "peer",
        "--destroy",
        "--message",
        "merge peer",
    ]);

    repo.maw_ok(&["exec", "alice", "--", "git", "status"]);

    // Now check alice's oplog history.
    let history = ws_history(&repo, "alice");

    // The history must contain a "rebase" entry.
    assert!(
        history.contains("rebase"),
        "maw ws history alice must contain a 'rebase' entry after the exec replay \
         (bn-20sa oplog visibility):\n{history}"
    );
}

// ---------------------------------------------------------------------------
// Test 5: oplog visibility — explicit sync rebase appears in `maw ws history`
// ---------------------------------------------------------------------------

/// After an explicit `maw ws sync alice`, `maw ws history` must show a rebase
/// entry for the sync operation.
#[test]
fn explicit_sync_rebase_visible_in_oplog() {
    let repo = TestRepo::new();
    repo.seed_files(&[("base.txt", "base\n")]);

    // Create alice with 1 commit.
    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("alice", "alice.txt", "alice\n");
    commit_all(&repo, "alice", "feat: alice");

    // Advance epoch without auto-rebase.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "other.txt", "other\n");
    commit_all(&repo, "advancer", "chore: advance");
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    // Explicit sync.
    repo.maw_ok(&["ws", "sync", "alice"]);

    // Check oplog.
    let history = ws_history(&repo, "alice");
    assert!(
        history.contains("rebase"),
        "maw ws history alice must contain a 'rebase' entry after explicit sync \
         (bn-20sa oplog visibility):\n{history}"
    );
}
