//! Integration tests for workspace staleness and sync behavior.

mod manifold_common;

use manifold_common::TestRepo;

fn workspace_state(repo: &TestRepo, name: &str) -> String {
    let status = repo.maw_ok(&["ws", "status", "--format", "json"]);
    let status_json: serde_json::Value =
        serde_json::from_str(&status).expect("ws status --format json should be valid JSON");
    status_json["workspaces"]
        .as_array()
        .expect("workspaces should be an array")
        .iter()
        .find(|w| w["name"].as_str() == Some(name))
        .and_then(|w| w["state"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[test]
fn stale_workspace_detected_and_sync_clears_it() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    assert!(workspace_state(&repo, "alice").contains("stale"));

    let out = repo.maw_ok(&["ws", "sync", "alice"]);
    assert!(
        out.contains("Workspace synced successfully."),
        "expected synced confirmation, got stdout: {out}"
    );

    assert!(!workspace_state(&repo, "alice").contains("stale"));
}

#[test]
fn exec_auto_syncs_stale_workspace_before_running_command() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    let old_head = repo.workspace_head("alice");
    assert_ne!(old_head, repo.current_epoch());

    repo.maw_ok(&["exec", "alice", "--", "git", "rev-parse", "HEAD"]);

    let new_head = repo.workspace_head("alice");
    assert_eq!(new_head, repo.current_epoch());
}

#[test]
fn exec_git_diff_runs_in_stale_dirty_workspace_without_auto_sync() {
    let repo = TestRepo::new();

    repo.seed_files(&[("tracked.txt", "base\n")]);
    repo.maw_ok(&["ws", "create", "alice"]);

    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    let old_head = repo.workspace_head("alice");
    assert_ne!(old_head, repo.current_epoch());

    repo.modify_file("alice", "tracked.txt", "workspace edit\n");
    repo.add_file("alice", "scratch.txt", "untracked\n");

    let out = repo.maw_raw(&[
        "exec",
        "alice",
        "--",
        "git",
        "diff",
        "--",
        "tracked.txt",
        "scratch.txt",
    ]);
    assert!(
        out.status.success(),
        "exec git diff should run in stale dirty workspace\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("-base") && stdout.contains("+workspace edit"),
        "expected tracked diff output, got: {stdout}"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Skipping auto-sync to preserve uncommitted work"),
        "expected dirty auto-sync skip warning, got: {stderr}"
    );

    let new_head = repo.workspace_head("alice");
    assert_eq!(
        new_head, old_head,
        "stale dirty git diff must not auto-sync workspace HEAD"
    );
    assert_eq!(
        repo.read_file("alice", "tracked.txt").as_deref(),
        Some("workspace edit\n"),
        "tracked dirty work should remain"
    );
    assert_eq!(
        repo.read_file("alice", "scratch.txt").as_deref(),
        Some("untracked\n"),
        "untracked dirty work should remain"
    );
}

#[test]
fn exec_skips_auto_sync_for_non_git_commands() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    let old_head = repo.workspace_head("alice");
    assert_ne!(old_head, repo.current_epoch());

    let out = repo.maw_raw(&["exec", "alice", "--", "cargo", "--version"]);
    assert!(
        out.status.success(),
        "exec should still run non-git command\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let new_head = repo.workspace_head("alice");
    assert_eq!(new_head, old_head);
}

#[test]
fn sync_all_updates_multiple_stale_workspaces() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "alice"]);
    repo.maw_ok(&["ws", "create", "bob"]);

    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    repo.maw_ok(&["ws", "sync", "--all"]);

    assert!(!workspace_state(&repo, "alice").contains("stale"));
    assert!(!workspace_state(&repo, "bob").contains("stale"));
}

#[test]
fn sync_refuses_stale_workspace_with_untracked_changes() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "alice"]);
    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    repo.add_file("alice", "scratch.txt", "untracked\n");

    let out = repo.maw_raw(&["ws", "sync", "alice"]);
    assert!(
        !out.status.success(),
        "sync should fail when stale workspace has untracked changes\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("has uncommitted changes that would be lost by sync")
            && stderr.contains("git -C")
            && stderr.contains("status"),
        "expected actionable dirty-sync refusal, got: {stderr}"
    );

    assert!(
        workspace_state(&repo, "alice").contains("stale"),
        "workspace should remain stale after refused sync"
    );
}

#[test]
fn sync_all_returns_non_zero_when_any_workspace_fails_sync() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "clean"]);
    repo.maw_ok(&["ws", "create", "dirty"]);
    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    repo.add_file("dirty", "scratch.txt", "untracked\n");

    let out = repo.maw_raw(&["ws", "sync", "--all"]);
    assert!(
        !out.status.success(),
        "sync --all should fail when any workspace fails\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Results:")
            && stdout.contains("Errors:")
            && stderr.contains("sync --all failed"),
        "expected summary + non-zero error reason\nstdout: {stdout}\nstderr: {stderr}"
    );

    assert!(
        !workspace_state(&repo, "clean").contains("stale"),
        "clean stale workspace should still sync"
    );
    assert!(
        workspace_state(&repo, "dirty").contains("stale"),
        "dirty stale workspace should remain stale"
    );
}

#[test]
fn sync_all_no_rebase_returns_non_zero_when_stale_workspace_is_skipped_for_commits_ahead() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "ahead"]);
    repo.maw_ok(&["ws", "create", "advancer"]);

    repo.add_file("ahead", "ahead.txt", "keep me\n");
    repo.git_in_workspace("ahead", &["add", "ahead.txt"]);
    repo.git_in_workspace("ahead", &["commit", "-m", "feat: ahead work"]);

    repo.add_file("advancer", "epoch.txt", "epoch advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "feat: advance epoch"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    let out = repo.maw_raw(&["ws", "sync", "--all", "--no-rebase"]);
    assert!(
        !out.status.success(),
        "sync --all --no-rebase should fail when stale workspace is skipped\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Skipped (committed work not yet merged")
            && stdout.contains("ahead (1 commit(s) ahead")
            && stdout.contains("Results:")
            && stdout.contains("1 skipped")
            && stdout.contains("Result: INCOMPLETE")
            && stderr.contains("sync --all incomplete"),
        "expected skipped-work summary + incomplete failure\nstdout: {stdout}\nstderr: {stderr}"
    );

    assert!(
        workspace_state(&repo, "ahead").contains("stale"),
        "ahead workspace should remain stale after skipped sync"
    );
}

#[test]
fn sync_rebase_replays_commits_ahead_of_workspace_epoch() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "kept.txt", "workspace change\n");
    repo.git_in_workspace("feature", &["add", "kept.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: workspace commit"]);
    let original_commit = repo.workspace_head("feature");

    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "epoch advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "feat: advance epoch"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    let new_epoch = repo.current_epoch();
    assert_ne!(original_commit, new_epoch, "epoch should have advanced");

    let out = repo.maw_raw(&["ws", "sync", "feature", "--rebase"]);
    assert!(
        out.status.success(),
        "sync --rebase should succeed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Rebasing workspace 'feature' (1 commit(s)) onto epoch")
            && !stdout.contains("No commits to replay")
            && stdout.contains("Replayed")
            && stdout.contains("Rebase complete: 1 commit(s) replayed cleanly."),
        "expected rebase replay output, got stdout: {stdout}"
    );

    let rebased_head = repo.workspace_head("feature");
    assert_ne!(
        rebased_head, new_epoch,
        "rebased workspace head should stay ahead of epoch with replayed commit"
    );
    assert_eq!(
        repo.read_file("feature", "kept.txt").as_deref(),
        Some("workspace change\n"),
        "workspace file should still be present after rebase"
    );
    assert_eq!(
        repo.git_in_workspace(
            "feature",
            &["rev-list", "--count", &format!("{new_epoch}..HEAD")]
        )
        .trim(),
        "1",
        "rebased workspace should still have one commit ahead of the new epoch"
    );
    assert_eq!(
        repo.git_in_workspace("feature", &["log", "-1", "--format=%s"])
            .trim(),
        "feat: workspace commit",
        "rebased commit should preserve the original message"
    );
    assert!(
        !workspace_state(&repo, "feature").contains("stale"),
        "rebased workspace should no longer be stale"
    );
}

// ---------------------------------------------------------------------------
// Regression tests for bn-18dj: committed_ahead_of_epoch must compare against
// the workspace's *base* epoch, not the current epoch. Otherwise stale
// workspaces with local commits silently fast-forward (dropping commits).
// ---------------------------------------------------------------------------

#[test]
fn sync_no_rebase_refuses_stale_workspace_with_commits_and_preserves_head() {
    // bn-18dj regression (now via --no-rebase): when a workspace is stale
    // AND has local commits, `sync --no-rebase` must refuse, not silently
    // fast-forward and drop the commits. The default sync (without --no-rebase)
    // now rebases instead of refusing — see bn-3az5.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "work.txt", "precious work\n");
    repo.git_in_workspace("feature", &["add", "work.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: precious work"]);
    let original_head = repo.workspace_head("feature");

    // Advance epoch via another workspace.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    // sync --no-rebase should refuse with a non-zero exit and a clear message.
    let out = repo.maw_raw(&["ws", "sync", "feature", "--no-rebase"]);
    assert!(
        !out.status.success(),
        "sync --no-rebase must fail when there are commits ahead\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--no-rebase would discard committed work"),
        "expected clear --no-rebase error, got stderr: {stderr}"
    );

    // HEAD must not have changed (no destructive reset).
    let head_after = repo.workspace_head("feature");
    assert_eq!(
        head_after, original_head,
        "sync --no-rebase must not change workspace HEAD"
    );

    // File must still exist.
    assert_eq!(
        repo.read_file("feature", "work.txt").as_deref(),
        Some("precious work\n"),
        "local file must survive refused sync"
    );
}

#[test]
fn default_sync_rebases_stale_workspace_with_commits_ahead() {
    // bn-3az5: default `maw ws sync <ws>` now replays committed work onto the
    // new epoch (formerly gated behind --rebase, which was a warn-and-bail).
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "work.txt", "precious work\n");
    repo.git_in_workspace("feature", &["add", "work.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: precious work"]);

    // Advance epoch via another workspace.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    let new_epoch = repo.current_epoch();

    // Default sync: must rebase, must succeed.
    let out = repo.maw_raw(&["ws", "sync", "feature"]);
    assert!(
        out.status.success(),
        "default sync should rebase committed work\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Local file survived, epoch file is present, exactly one commit ahead.
    assert_eq!(
        repo.read_file("feature", "work.txt").as_deref(),
        Some("precious work\n"),
        "workspace file must survive default-rebase sync"
    );
    assert_eq!(
        repo.read_file("feature", "epoch.txt").as_deref(),
        Some("advance\n"),
        "epoch file must be present after default-rebase sync"
    );
    assert_eq!(
        repo.git_in_workspace(
            "feature",
            &["rev-list", "--count", &format!("{new_epoch}..HEAD")]
        )
        .trim(),
        "1",
        "default-rebase sync should leave 1 commit ahead of new epoch"
    );
    assert!(
        !workspace_state(&repo, "feature").contains("stale"),
        "rebased workspace should not be stale"
    );
}

#[test]
fn deprecated_rebase_flag_is_accepted_as_noop() {
    // bn-3az5: --rebase is now the default. The flag is still accepted for
    // backward compat but emits a one-line deprecation note on stderr.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "work.txt", "keep me\n");
    repo.git_in_workspace("feature", &["add", "work.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: work"]);

    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--message",
        "merge advancer",
    ]);

    let out = repo.maw_raw(&["ws", "sync", "feature", "--rebase"]);
    assert!(
        out.status.success(),
        "--rebase (deprecated alias) must still succeed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--rebase is now the default"),
        "expected deprecation note on stderr, got: {stderr}"
    );
}

#[test]
fn sync_rebase_preserves_commits_after_epoch_advance() {
    // bn-18dj regression: sync --rebase on a stale workspace with local
    // commits must rebase them onto the new epoch, not drop them.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "work.txt", "keep me\n");
    repo.git_in_workspace("feature", &["add", "work.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: local work"]);

    // Advance epoch.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    let new_epoch = repo.current_epoch();

    let out = repo.maw_raw(&["ws", "sync", "feature", "--rebase"]);
    assert!(
        out.status.success(),
        "sync --rebase should succeed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Local file must survive.
    assert_eq!(
        repo.read_file("feature", "work.txt").as_deref(),
        Some("keep me\n"),
        "workspace file must survive rebase"
    );

    // Epoch file must be present (from the epoch advance).
    assert_eq!(
        repo.read_file("feature", "epoch.txt").as_deref(),
        Some("advance\n"),
        "epoch file must be present after rebase"
    );

    // Should have 1 commit ahead of new epoch.
    assert_eq!(
        repo.git_in_workspace(
            "feature",
            &["rev-list", "--count", &format!("{new_epoch}..HEAD")]
        )
        .trim(),
        "1",
        "rebased workspace should have 1 commit ahead of new epoch"
    );

    // Should no longer be stale.
    assert!(
        !workspace_state(&repo, "feature").contains("stale"),
        "workspace should not be stale after rebase"
    );
}

#[test]
fn sync_rebase_preserves_multiple_commits_after_multiple_epoch_advances() {
    // bn-18dj extended: multiple local commits survive rebase across
    // multiple epoch advances.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "a.txt", "commit 1\n");
    repo.git_in_workspace("feature", &["add", "a.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: commit 1"]);
    repo.add_file("feature", "b.txt", "commit 2\n");
    repo.git_in_workspace("feature", &["add", "b.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: commit 2"]);

    // Advance epoch twice.
    for i in 1..=2 {
        let name = format!("adv{i}");
        repo.maw_ok(&["ws", "create", &name]);
        repo.add_file(&name, &format!("epoch{i}.txt"), &format!("epoch {i}\n"));
        repo.git_in_workspace(&name, &["add", "-A"]);
        repo.git_in_workspace(&name, &["commit", "-m", &format!("chore: epoch {i}")]);
        repo.maw_ok(&[
            "ws",
            "merge",
            &name,
            "--destroy",
            "--no-auto-rebase",
            "--message",
            &format!("merge adv{i}"),
        ]);
    }

    let new_epoch = repo.current_epoch();

    let out = repo.maw_raw(&["ws", "sync", "feature", "--rebase"]);
    assert!(
        out.status.success(),
        "sync --rebase should succeed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Both local files survive.
    assert_eq!(
        repo.read_file("feature", "a.txt").as_deref(),
        Some("commit 1\n")
    );
    assert_eq!(
        repo.read_file("feature", "b.txt").as_deref(),
        Some("commit 2\n")
    );

    // Both epoch files present.
    assert!(repo.read_file("feature", "epoch1.txt").is_some());
    assert!(repo.read_file("feature", "epoch2.txt").is_some());

    // 2 commits ahead of new epoch.
    assert_eq!(
        repo.git_in_workspace(
            "feature",
            &["rev-list", "--count", &format!("{new_epoch}..HEAD")]
        )
        .trim(),
        "2",
        "rebased workspace should have 2 commits ahead of new epoch"
    );
}

#[test]
fn auto_sync_does_not_drop_commits_on_stale_workspace() {
    // bn-18dj regression: maw exec triggers auto-sync. When a workspace is
    // stale with local commits, auto-sync must replay them (bn-1gy5s), not
    // fast-forward over them.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "work.txt", "auto-sync test\n");
    repo.git_in_workspace("feature", &["add", "work.txt"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feat: work"]);

    // Advance epoch.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    // maw exec triggers auto-sync internally.
    repo.maw_ok(&["exec", "feature", "--", "git", "status"]);

    // The commit must be on top of the new epoch.
    let epoch = repo.current_epoch();
    assert_eq!(
        repo.git_in_workspace(
            "feature",
            &["log", "--format=%s", &format!("{epoch}..HEAD")]
        )
        .trim(),
        "feat: work",
        "auto-sync must keep the workspace's commits"
    );

    // File must still exist.
    assert_eq!(
        repo.read_file("feature", "work.txt").as_deref(),
        Some("auto-sync test\n"),
        "local file must survive auto-sync"
    );
}

#[test]
fn batch_sync_all_no_rebase_does_not_drop_commits_on_stale_workspace() {
    // bn-18dj regression (now via --no-rebase): sync --all --no-rebase must
    // skip workspaces with local commits, not fast-forward them. The default
    // sync --all now rebases such workspaces — see bn-3az5.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "with-commits"]);
    repo.maw_ok(&["ws", "create", "clean"]);

    repo.add_file("with-commits", "work.txt", "keep me\n");
    repo.git_in_workspace("with-commits", &["add", "work.txt"]);
    repo.git_in_workspace("with-commits", &["commit", "-m", "feat: work"]);
    let original_head = repo.workspace_head("with-commits");

    // Advance epoch.
    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge advancer",
    ]);

    repo.maw_raw(&["ws", "sync", "--all", "--no-rebase"]);

    // with-commits must be untouched.
    let head_after = repo.workspace_head("with-commits");
    assert_eq!(
        head_after, original_head,
        "batch sync --no-rebase must not change HEAD of workspace with local commits"
    );
    assert_eq!(
        repo.read_file("with-commits", "work.txt").as_deref(),
        Some("keep me\n"),
        "local file must survive batch sync --no-rebase"
    );

    // clean should have been synced.
    assert!(
        !workspace_state(&repo, "clean").contains("stale"),
        "clean workspace should have been synced"
    );
}

#[test]
fn batch_sync_all_default_rebases_committed_work() {
    // bn-3az5: default `sync --all` rebases stale workspaces with committed
    // work onto the new epoch instead of skipping them.
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "with-commits"]);
    repo.maw_ok(&["ws", "create", "clean"]);

    repo.add_file("with-commits", "work.txt", "keep me\n");
    repo.git_in_workspace("with-commits", &["add", "work.txt"]);
    repo.git_in_workspace("with-commits", &["commit", "-m", "feat: work"]);

    repo.maw_ok(&["ws", "create", "advancer"]);
    repo.add_file("advancer", "epoch.txt", "advance\n");
    repo.git_in_workspace("advancer", &["add", "epoch.txt"]);
    repo.git_in_workspace("advancer", &["commit", "-m", "chore: advance"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "advancer",
        "--destroy",
        "--message",
        "merge advancer",
    ]);

    let new_epoch = repo.current_epoch();

    let out = repo.maw_raw(&["ws", "sync", "--all"]);
    assert!(
        out.status.success(),
        "default sync --all should succeed by rebasing stale workspaces\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Workspace with commits got rebased: file kept, exactly 1 commit ahead.
    assert_eq!(
        repo.read_file("with-commits", "work.txt").as_deref(),
        Some("keep me\n"),
        "local file must survive default rebasing batch sync"
    );
    assert_eq!(
        repo.git_in_workspace(
            "with-commits",
            &["rev-list", "--count", &format!("{new_epoch}..HEAD")]
        )
        .trim(),
        "1",
        "rebased workspace should have 1 commit ahead of new epoch"
    );
    assert!(
        !workspace_state(&repo, "with-commits").contains("stale"),
        "rebased workspace should not be stale after default batch sync"
    );
    assert!(
        !workspace_state(&repo, "clean").contains("stale"),
        "clean workspace should also be synced"
    );
}

#[test]
fn exec_does_not_auto_sync_unbound_workspace_to_active_change_epoch() {
    let repo = TestRepo::new();

    repo.seed_files(&[("README.md", "# app\n")]);

    repo.maw_ok(&[
        "changes",
        "create",
        "Flow",
        "--from",
        "main",
        "--id",
        "ch-sync",
        "--workspace",
        "ch-sync",
    ]);
    repo.maw_ok(&["ws", "create", "--change", "ch-sync", "worker"]);
    repo.add_file("worker", "src/feature.rs", "pub fn feature() {}\n");
    repo.git_in_workspace("worker", &["add", "-A"]);
    repo.git_in_workspace("worker", &["commit", "-m", "feat: worker change"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "worker",
        "--into",
        "change:ch-sync",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge worker",
    ]);

    // Simulate legacy drift shape (epoch tracking active change branch) so the
    // cross-target guard path stays covered even after bn-3092.
    let change_head = repo
        .git(&["rev-parse", "refs/heads/feat/ch-sync-flow"])
        .trim()
        .to_owned();
    repo.git(&["update-ref", "refs/manifold/epoch/current", &change_head]);

    repo.maw_ok(&["ws", "create", "--from", "main", "hotfix"]);
    let old_head = repo.workspace_head("hotfix");
    assert_ne!(old_head, repo.current_epoch());

    let out = repo.maw_raw(&["exec", "hotfix", "--", "git", "rev-parse", "HEAD"]);
    assert!(
        out.status.success(),
        "exec should still run command\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let new_head = repo.workspace_head("hotfix");
    assert_eq!(
        new_head, old_head,
        "auto-sync should be skipped for risky cross-target stale workspace"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Skipping auto-sync for this unbound workspace"),
        "expected explicit cross-target skip warning, got stderr: {stderr}"
    );
}

#[test]
fn sync_refuses_cross_target_update_for_unbound_workspace() {
    let repo = TestRepo::new();

    repo.seed_files(&[("README.md", "# app\n")]);

    repo.maw_ok(&[
        "changes",
        "create",
        "Flow",
        "--from",
        "main",
        "--id",
        "ch-sync2",
        "--workspace",
        "ch-sync2",
    ]);
    repo.maw_ok(&["ws", "create", "--change", "ch-sync2", "worker"]);
    repo.add_file("worker", "src/feature.rs", "pub fn feature() {}\n");
    repo.git_in_workspace("worker", &["add", "-A"]);
    repo.git_in_workspace("worker", &["commit", "-m", "feat: worker change"]);
    repo.maw_ok(&[
        "ws",
        "merge",
        "worker",
        "--into",
        "change:ch-sync2",
        "--destroy",
        "--no-auto-rebase",
        "--message",
        "merge worker",
    ]);

    // Simulate legacy drift shape (epoch tracking active change branch) so the
    // cross-target guard path stays covered even after bn-3092.
    let change_head = repo
        .git(&["rev-parse", "refs/heads/feat/ch-sync2-flow"])
        .trim()
        .to_owned();
    repo.git(&["update-ref", "refs/manifold/epoch/current", &change_head]);

    repo.maw_ok(&["ws", "create", "--from", "main", "hotfix"]);
    let old_head = repo.workspace_head("hotfix");

    let out = repo.maw_raw(&["ws", "sync", "hotfix"]);
    assert!(
        out.status.success(),
        "sync command should return success with safety refusal\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let new_head = repo.workspace_head("hotfix");
    assert_eq!(
        new_head, old_head,
        "cross-target safety should leave workspace base unchanged"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Refusing to sync this unbound workspace"),
        "expected explicit sync refusal message, got stdout: {stdout}"
    );
}

/// bn-1gy5s: the same with commits of its own, which are replayed, for every
/// command that would do that.
#[test]
fn no_command_replays_an_unbound_workspace_onto_an_active_change() {
    let commands: [&[&str]; 6] = [
        &["ws", "sync", "hotfix"],
        &["ws", "sync", "hotfix", "--format", "json"],
        &["ws", "sync", "--all"],
        &["ws", "advance", "hotfix"],
        &["exec", "hotfix", "--", "git", "status"],
        &["ws", "merge", "hotfix", "--message", "hotfix"],
    ];
    for committed in [true, false] {
        for command in commands {
            let repo = TestRepo::new();
            repo.seed_files(&[("README.md", "# app\n")]);
            repo.maw_ok(&[
                "changes",
                "create",
                "Flow",
                "--from",
                "main",
                "--id",
                "ch-x",
                "--workspace",
                "ch-x",
            ]);
            repo.maw_ok(&["ws", "create", "--change", "ch-x", "worker"]);
            repo.add_file("worker", "src/feature.rs", "pub fn feature() {}\n");
            repo.git_in_workspace("worker", &["add", "-A"]);
            repo.git_in_workspace("worker", &["commit", "-m", "feat: worker change"]);
            repo.maw_ok(&[
                "ws",
                "merge",
                "worker",
                "--into",
                "change:ch-x",
                "--destroy",
                "--message",
                "merge worker",
            ]);
            let change_head = repo.git(&["rev-parse", "refs/heads/feat/ch-x-flow"]);
            repo.git(&[
                "update-ref",
                "refs/manifold/epoch/current",
                change_head.trim(),
            ]);
            repo.maw_ok(&["ws", "create", "--persistent", "--from", "main", "hotfix"]);
            if committed {
                repo.add_file("hotfix", "hotfix.txt", "fix\n");
                repo.git_in_workspace("hotfix", &["add", "-A"]);
                repo.git_in_workspace("hotfix", &["commit", "-m", "fix"]);
            }
            let state = |repo: &TestRepo| {
                (
                    repo.workspace_head("hotfix"),
                    repo.git(&["rev-parse", "refs/manifold/epoch/ws/hotfix"]),
                    repo.git(&["rev-parse", "refs/heads/main"]),
                )
            };
            let before = state(&repo);
            let _ = repo.maw_raw(command);
            assert_eq!(state(&repo), before, "{command:?}, committed: {committed}");
            assert!(!repo.file_exists("hotfix", "src/feature.rs"), "{command:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// bn-1abp: stale-epoch warning prints at most once per maw invocation
// ---------------------------------------------------------------------------

/// A stale workspace with uncommitted work triggers the "behind the current
/// epoch ... Skipping auto-sync" warning. It must appear EXACTLY once per
/// maw invocation — including while running the remediation the warning
/// itself recommends (`git add` / `git commit`).
#[test]
fn stale_warning_prints_at_most_once_per_invocation() {
    let repo = TestRepo::new();

    repo.maw_ok(&["ws", "create", "feature"]);
    repo.add_file("feature", "work.txt", "committed work\n");
    repo.git_in_workspace("feature", &["add", "-A"]);
    repo.git_in_workspace("feature", &["commit", "-m", "feature: work"]);
    repo.add_file("feature", "more.txt", "uncommitted work\n");

    // Advance the epoch so 'feature' is stale with commits ahead.
    repo.add_file("default", "advance.txt", "epoch advance\n");
    repo.advance_epoch("chore: advance epoch");

    // Run the exact remediation sequence; count warnings per invocation.
    for cmd in [
        vec!["exec", "feature", "--", "git", "status", "--short"],
        vec!["exec", "feature", "--", "git", "add", "-A"],
        vec![
            "exec",
            "feature",
            "--",
            "git",
            "commit",
            "--allow-empty",
            "-m",
            "wip",
        ],
    ] {
        let out = repo.maw_raw_exact(&cmd);
        assert!(
            out.status.success(),
            "maw {cmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let warning_count = stderr
            .matches("WARNING: Workspace 'feature' is behind the current epoch")
            .count();
        assert_eq!(
            warning_count, 1,
            "stale warning must print once per invocation, got {warning_count} in:\n{stderr}"
        );
    }

    // Once everything is committed, the next one syncs and has nothing to warn
    // of (bn-1gy5s).
    let out = repo.maw_raw_exact(&["exec", "feature", "--", "git", "status", "--short"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("WARNING") && stderr.contains("advance.txt"),
        "the commits should have been replayed:\n{stderr}"
    );
    assert_eq!(
        repo.read_file("feature", "more.txt").as_deref(),
        Some("uncommitted work\n")
    );
}

/// bn-1abp: `maw ws create --from <rev>` honors the explicit source, but
/// when that source differs from the current epoch the command must say so
/// LOUDLY — later merges/syncs will rebase the workspace onto the epoch.
#[test]
fn create_from_diverged_source_prints_epoch_note() {
    let repo = TestRepo::new();
    repo.seed_files(&[("base.txt", "base\n")]);

    // Diverge refs/heads/main from the epoch: direct commit in default,
    // advance main only (epoch ref stays behind).
    repo.add_file("default", "direct.txt", "direct commit\n");
    let ws_default = repo.workspace_path("default");
    std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(&ws_default)
        .status()
        .expect("git add");
    std::process::Command::new("git")
        .args(["commit", "-m", "direct: advance main"])
        .current_dir(&ws_default)
        .status()
        .expect("git commit");
    let new_main = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&ws_default)
            .output()
            .expect("rev-parse")
            .stdout,
    )
    .expect("utf8")
    .trim()
    .to_string();
    std::process::Command::new("git")
        .args(["update-ref", "refs/heads/main", &new_main])
        .current_dir(repo.root())
        .status()
        .expect("update-ref");

    let out = repo.maw_raw_exact(&["ws", "create", "gamma", "--from", "main"]);
    assert!(
        out.status.success(),
        "create should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("differs from the current epoch") && stderr.contains("epoch-based"),
        "expected loud epoch-divergence NOTE, stderr: {stderr}"
    );

    // The explicit source is still honored.
    let gamma_head = repo.workspace_head("gamma");
    assert_eq!(gamma_head, new_main, "--from main must be honored");
}
