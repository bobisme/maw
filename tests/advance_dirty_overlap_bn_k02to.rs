//! Regression tests for bn-k02to: `maw ws advance` on a workspace with
//! uncommitted changes replaced every file the new epoch had also changed with
//! the workspace's whole old copy, reported success, and the next merge of
//! that workspace reverted main.
//!
//! Now each such file is merged (base = the commit the edits were made on).
//! What cannot be merged is a conflict: non-zero exit, `success: false` and
//! the paths in JSON, the snapshot ref kept, and both sides recoverable.

mod manifold_common;

use std::process::Output;

use manifold_common::TestRepo;

const SNAPSHOT_REF: &str = "refs/manifold/snapshot/w1";

fn lines(edits: &[(usize, &str)]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for n in 1..=40 {
        let suffix = edits
            .iter()
            .find(|(line, _)| *line == n)
            .map_or(String::new(), |(_, s)| format!(" {s}"));
        writeln!(out, "line {n}{suffix}").expect("write to string");
    }
    out
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `a.txt` seeded with 40 lines, plus persistent workspaces `w1` and `w2`.
fn setup() -> TestRepo {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", &lines(&[])), ("other.txt", "other\n")]);
    repo.maw_ok(&["ws", "create", "w1", "--from", "main", "--persistent"]);
    repo.maw_ok(&["ws", "create", "w2", "--from", "main", "--persistent"]);
    repo
}

fn merge(repo: &TestRepo, ws: &str) -> Output {
    repo.maw_raw_exact(&[
        "ws",
        "merge",
        ws,
        "--into",
        "default",
        "--message",
        "test merge",
    ])
}

/// Commit everything in `w2` and merge it: this is main's side.
fn land_w2(repo: &TestRepo) {
    repo.git_in_workspace("w2", &["add", "-A"]);
    repo.git_in_workspace("w2", &["commit", "-qm", "w2 work"]);
    let out = merge(repo, "w2");
    assert!(out.status.success(), "merge w2 failed:\n{}", text(&out));
}

fn main_file(repo: &TestRepo, path: &str) -> String {
    repo.git(&["show", &format!("refs/heads/main:{path}")])
}

fn ref_exists(repo: &TestRepo, name: &str) -> bool {
    !repo.git(&["for-each-ref", name]).trim().is_empty()
}

/// `w1` cannot be merged, and every view of it says so.
fn assert_held_back(repo: &TestRepo) {
    let main = repo.git(&["rev-parse", "refs/heads/main"]);
    let check = repo.maw_raw_exact(&["ws", "merge", "w1", "--into", "default", "--check"]);
    assert!(!check.status.success(), "--check passed:\n{}", text(&check));
    let out = merge(repo, "w1");
    assert!(!out.status.success(), "merged:\n{}", text(&out));
    assert!(text(&out).contains("unresolved conflict"), "{}", text(&out));
    assert_eq!(repo.git(&["rev-parse", "refs/heads/main"]), main);
    let status = repo.maw_ok(&["ws", "status"]);
    assert!(status.contains("conflicted: "), "{status}");
    let again = repo.maw_raw_exact(&["ws", "resolve", "w1", "--list", "--format", "json"]);
    let list: serde_json::Value = serde_json::from_slice(&again.stdout)
        .unwrap_or_else(|e| panic!("bad JSON ({e}):\n{}", text(&again)));
    assert_ne!(list["conflict_count"], 0, "{list}");
}

fn accept(repo: &TestRepo, paths: &[&str]) -> Output {
    let mut args = vec!["ws", "resolve", "w1", "--accept-current", "--"];
    args.extend(paths);
    repo.maw_raw_exact(&args)
}

/// Advance `w1` expecting exactly these conflicts, and check the contract
/// every conflict has: failure exit, JSON, kept snapshot, recoverable copy,
/// and no merge until it is resolved. Returns the JSON and stderr.
fn advance_conflicts(repo: &TestRepo, want: &[(&str, &str)]) -> (serde_json::Value, String) {
    let result = advance_reports(repo, want);
    assert_held_back(repo);
    result
}

/// [`advance_conflicts`] without the check that a merge is refused.
fn advance_reports(repo: &TestRepo, want: &[(&str, &str)]) -> (serde_json::Value, String) {
    let out = repo.maw_raw_exact(&["ws", "advance", "w1", "--format", "json"]);
    let all = text(&out);
    assert!(!out.status.success(), "conflict must exit non-zero:\n{all}");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}):\n{all}"));
    assert_eq!(json["success"], false, "{json}");
    let mut got: Vec<(String, String)> = json["conflicts"]
        .as_array()
        .expect("conflicts array")
        .iter()
        .map(|c| {
            (
                c["path"].as_str().expect("path").to_owned(),
                c["conflict_type"].as_str().expect("type").to_owned(),
            )
        })
        .collect();
    got.sort();
    let mut want: Vec<(String, String)> = want
        .iter()
        .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
        .collect();
    want.sort();
    assert_eq!(got, want, "{all}");
    assert!(ref_exists(repo, SNAPSHOT_REF), "snapshot ref dropped");
    let pin = json["recovery_ref"].as_str().expect("recovery_ref");
    assert!(ref_exists(repo, pin), "recovery pin {pin} missing");
    (json, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// The user's pre-advance version, read with the command maw prints.
fn recovered(repo: &TestRepo, json: &serde_json::Value, path: &str) -> String {
    let pin = json["recovery_ref"].as_str().expect("recovery_ref");
    repo.maw_ok(&["ws", "recover", "--ref", pin, "--show", path])
}

/// The bone's script: edits to different lines both survive the advance, and
/// main keeps its line after `w1` is merged.
#[test]
fn different_lines_merge_and_main_is_not_reverted() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w2", "a.txt", &lines(&[(30, "MAIN")]));
    land_w2(&repo);

    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    assert!(out.status.success(), "{}", text(&out));
    let both = lines(&[(5, "WORKSPACE"), (30, "MAIN")]);
    assert_eq!(
        repo.read_file("w1", "a.txt").as_deref(),
        Some(both.as_str())
    );
    assert!(
        !ref_exists(&repo, SNAPSHOT_REF),
        "clean replay leaves a ref"
    );

    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(main_file(&repo, "a.txt").trim_end(), both.trim_end());
}

#[test]
fn same_line_is_a_conflict_and_cannot_be_merged_unresolved() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.add_file("w1", "other.txt", "other\nmine\n");
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    land_w2(&repo);

    let (json, _) = advance_conflicts(&repo, &[("a.txt", "content")]);
    let disk = repo.read_file("w1", "a.txt").expect("a.txt");
    for part in [
        "<<<<<<< main (current)",
        "line 5 MAIN",
        "line 5 WORKSPACE",
        ">>>>>>> w1",
    ] {
        assert!(disk.contains(part), "missing {part:?}:\n{disk}");
    }
    assert_eq!(
        repo.read_file("w1", "other.txt").as_deref(),
        Some("other\nmine\n"),
        "non-conflicting edit must be replayed"
    );
    assert!(recovered(&repo, &json, "a.txt").contains("line 5 WORKSPACE"));

    // Unresolved markers never reach main, and the workspace shows as conflicted.
    let out = merge(&repo, "w1");
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("unresolved conflict"), "{}", text(&out));
    assert!(main_file(&repo, "a.txt").contains("line 5 MAIN\n"));
    assert!(repo.maw_ok(&["ws", "status"]).contains("conflicted: 1"));

    // Editing the markers away by hand is enough to merge.
    let resolved = lines(&[(5, "BOTH")]);
    repo.modify_file("w1", "a.txt", &resolved);
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(main_file(&repo, "a.txt").trim_end(), resolved.trim_end());
}

/// The resolve commands printed by the conflict report work as written.
#[test]
fn printed_resolve_commands_pick_either_side() {
    for (keep, want) in [("main", "MAIN"), ("w1", "WORKSPACE")] {
        let repo = setup();
        repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
        repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN"), (30, "MAIN")]));
        land_w2(&repo);
        let (_, stderr) = advance_conflicts(&repo, &[("a.txt", "content")]);
        assert!(
            stderr.contains(&format!("maw ws resolve w1 --keep {keep}"))
                && !stderr.contains("cannot be merged as text"),
            "{stderr}"
        );
        repo.maw_ok(&["ws", "resolve", "w1", "--keep", keep]);
        assert_eq!(
            repo.read_file("w1", "a.txt").as_deref(),
            Some(lines(&[(5, want), (30, "MAIN")]).as_str())
        );
    }
}

#[test]
fn untracked_file_at_a_path_main_added_is_a_conflict() {
    let repo = setup();
    // A non-ASCII name: git quotes it in porcelain output.
    for path in ["new.txt", "n\u{e9}w.txt"] {
        repo.add_file("w1", path, "from workspace\n");
        repo.add_file("w2", path, "from main\n");
    }
    land_w2(&repo);
    let (json, _) = advance_conflicts(
        &repo,
        &[("new.txt", "content"), ("n\u{e9}w.txt", "content")],
    );
    for path in ["new.txt", "n\u{e9}w.txt"] {
        let disk = repo.read_file("w1", path).expect("file");
        assert!(disk.contains("from main\n"), "{disk}");
        assert!(disk.contains("from workspace\n"), "{disk}");
        assert_eq!(recovered(&repo, &json, path).trim_end(), "from workspace");
    }
    // Both are held back from main, the quoted name too.
    repo.modify_file("w1", "new.txt", "resolved\n");
    let out = merge(&repo, "w1");
    assert!(!out.status.success(), "{}", text(&out));
    assert_eq!(main_file(&repo, "n\u{e9}w.txt").trim_end(), "from main");
}

#[test]
fn identical_additions_are_not_a_conflict() {
    let repo = setup();
    repo.add_file("w1", "new.txt", "same\n");
    repo.add_file("w2", "new.txt", "same\n");
    land_w2(&repo);
    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(repo.dirty_files("w1").is_empty());
}

#[test]
fn deleted_here_changed_on_main_is_a_conflict() {
    let repo = setup();
    repo.delete_file("w1", "a.txt");
    repo.modify_file("w2", "a.txt", &lines(&[(30, "MAIN")]));
    land_w2(&repo);
    let (_, stderr) = advance_conflicts(&repo, &[("a.txt", "delete_mod_conflict")]);
    let disk = repo.read_file("w1", "a.txt").expect("a.txt back on disk");
    assert!(disk.contains("line 30 MAIN"), "{disk}");
    assert!(stderr.contains("you deleted this file"), "{stderr}");
}

/// A rename is a deletion plus an addition: the deleted name must conflict.
#[test]
fn renamed_here_changed_on_main_is_a_conflict() {
    let repo = setup();
    repo.delete_file("w1", "a.txt");
    repo.add_file("w1", "renamed.txt", &lines(&[]));
    repo.modify_file("w2", "a.txt", &lines(&[(30, "MAIN")]));
    land_w2(&repo);
    advance_conflicts(&repo, &[("a.txt", "delete_mod_conflict")]);
    assert!(repo.file_exists("w1", "renamed.txt"));
}

#[test]
fn changed_here_deleted_on_main_is_a_conflict() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.delete_file("w2", "a.txt");
    land_w2(&repo);
    let (_, stderr) = advance_conflicts(&repo, &[("a.txt", "delete_mod_conflict")]);
    assert_eq!(
        repo.read_file("w1", "a.txt").as_deref(),
        Some(lines(&[(5, "WORKSPACE")]).as_str())
    );
    assert!(stderr.contains("main deleted this file"), "{stderr}");

    // Editing or committing the file is not a decision; accepting it is.
    repo.modify_file("w1", "a.txt", "kept on purpose\n");
    assert_held_back(&repo);
    repo.git_in_workspace("w1", &["add", "-A"]);
    repo.git_in_workspace("w1", &["commit", "-qm", "keep it"]);
    assert_held_back(&repo);
    let out = accept(&repo, &["a.txt"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(main_file(&repo, "a.txt").trim_end(), "kept on purpose");
}

/// Taking main's deletion instead: remove the file, accept, merge.
#[test]
fn accepting_the_epochs_deletion() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.add_file("w1", "mine.txt", "mine\n");
    repo.delete_file("w2", "a.txt");
    land_w2(&repo);
    advance_conflicts(&repo, &[("a.txt", "delete_mod_conflict")]);
    repo.delete_file("w1", "a.txt");
    let out = accept(&repo, &["a.txt"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
    let files = repo.git(&["ls-tree", "--name-only", "refs/heads/main"]);
    assert!(!files.lines().any(|f| f == "a.txt"), "{files}");
    assert!(files.lines().any(|f| f == "mine.txt"), "{files}");
}

/// Conflicts with and without markers in one advance: settling one kind does
/// not release the other.
#[test]
fn both_kinds_of_conflict_must_be_resolved() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w1", "other.txt", "mine\n");
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    repo.delete_file("w2", "other.txt");
    land_w2(&repo);
    advance_conflicts(
        &repo,
        &[("a.txt", "content"), ("other.txt", "delete_mod_conflict")],
    );
    let out = accept(&repo, &["other.txt"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_held_back(&repo);
    repo.maw_ok(&["ws", "resolve", "w1", "--keep", "epoch"]);
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

/// The reverse order: markers first.
#[test]
fn resolving_markers_leaves_the_markerless_conflict() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w1", "other.txt", "mine\n");
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    repo.delete_file("w2", "other.txt");
    land_w2(&repo);
    advance_conflicts(
        &repo,
        &[("a.txt", "content"), ("other.txt", "delete_mod_conflict")],
    );
    repo.maw_ok(&["ws", "resolve", "w1", "--keep", "w1"]);
    assert_held_back(&repo);
    let out = accept(&repo, &["other.txt"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

/// An ignored file keeps a directory where the epoch has a file: found after
/// the replay, but reported and pinned like any other conflict. A merge goes
/// ahead and leaves the epoch's file alone (bn-k8848).
#[test]
fn kept_directory_is_pinned_and_never_deletes_the_epochs_file() {
    let repo = TestRepo::new();
    repo.seed_files(&[
        (".gitignore", "*.ign\n"),
        ("a.txt", "a\n"),
        ("p/x.txt", "x\n"),
    ]);
    repo.maw_ok(&["ws", "create", "w1", "--from", "main", "--persistent"]);
    repo.maw_ok(&["ws", "create", "w2", "--from", "main", "--persistent"]);
    repo.modify_file("w1", "a.txt", "mine\n");
    repo.add_file("w1", "p/keep.ign", "ignored\n");
    repo.delete_file("w2", "p/x.txt");
    let _ = std::fs::remove_dir(repo.workspace_path("w2").join("p"));
    repo.add_file("w2", "p", "a file now\n");
    land_w2(&repo);
    let (json, _) = advance_reports(&repo, &[("p", "directory_change")]);
    assert_eq!(recovered(&repo, &json, "a.txt").trim_end(), "mine");
    assert_eq!(
        repo.read_file("w1", "p/keep.ign").as_deref(),
        Some("ignored\n")
    );
    assert!(repo.maw_ok(&["ws", "status"]).contains("kept conflict p"));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(main_file(&repo, "p").trim_end(), "a file now");
    assert_eq!(main_file(&repo, "a.txt").trim_end(), "mine");
}

/// If the conflicts cannot be recorded, the write-ahead record still holds
/// the workspace back, and accepting it checks for leftover markers.
#[cfg(unix)]
#[test]
fn failed_conflict_metadata_write_fails_closed() {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    land_w2(&repo);
    let manifold = [".maw/manifold", ".manifold"]
        .map(|d| repo.root().join(d))
        .into_iter()
        .find(|d| d.is_dir())
        .expect("manifold dir");
    let dir = manifold.join("artifacts/ws/w1");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m));
    mode(0o555).expect("chmod");
    if std::fs::write(dir.join("probe"), "").is_ok() {
        mode(0o755).expect("chmod");
        return; // running as root: permissions do not apply
    }
    let (_, stderr) = advance_conflicts(&repo, &[("a.txt", "content")]);
    mode(0o755).expect("chmod");
    assert!(stderr.contains("could not record the outcome"), "{stderr}");
    assert_held_back(&repo);

    let out = accept(&repo, &["."]);
    assert!(!out.status.success(), "accepted markers:\n{}", text(&out));
    assert_held_back(&repo);
    repo.modify_file("w1", "a.txt", &lines(&[(5, "BOTH")]));
    let out = accept(&repo, &["."]);
    assert!(out.status.success(), "{}", text(&out));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

/// If even the write-ahead record cannot be written, nothing is changed.
#[cfg(unix)]
#[test]
fn advance_refuses_when_it_cannot_record_that_it_started() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    land_w2(&repo);
    let head = repo.workspace_head("w1");
    let git_dir = repo.git_in_workspace("w1", &["rev-parse", "--absolute-git-dir"]);
    // A directory in the way makes both reading and replacing the record fail.
    let record = std::path::Path::new(git_dir.trim()).join("maw-advance-conflicts.json");
    std::fs::create_dir(&record).expect("mkdir");

    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert_eq!(repo.workspace_head("w1"), head);
    assert_eq!(
        repo.read_file("w1", "a.txt").as_deref(),
        Some(lines(&[(5, "WORKSPACE")]).as_str())
    );
    // An unreadable record is never taken for "no conflicts".
    let out = merge(&repo, "w1");
    assert!(!out.status.success(), "{}", text(&out));

    std::fs::remove_dir(&record).expect("rmdir");
    advance_conflicts(&repo, &[("a.txt", "content")]);
}

/// Another advance on top of unresolved conflicts would nest them.
#[test]
fn advance_refuses_while_conflicts_are_unresolved() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.delete_file("w2", "a.txt");
    land_w2(&repo);
    advance_conflicts(&repo, &[("a.txt", "delete_mod_conflict")]);
    repo.maw_ok(&["ws", "create", "w3", "--from", "main"]);
    repo.add_file("w3", "w3.txt", "w3\n");
    repo.git_in_workspace("w3", &["add", "-A"]);
    repo.git_in_workspace("w3", &["commit", "-qm", "w3"]);
    let out = merge(&repo, "w3");
    assert!(out.status.success(), "{}", text(&out));

    let head = repo.workspace_head("w1");
    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("nothing was changed"), "{}", text(&out));
    assert_eq!(repo.workspace_head("w1"), head);

    let out = accept(&repo, &["a.txt"]);
    assert!(out.status.success(), "{}", text(&out));
    repo.maw_ok(&["ws", "advance", "w1"]);
    assert_eq!(
        repo.read_file("w1", "a.txt").as_deref(),
        Some(lines(&[(5, "WORKSPACE")]).as_str())
    );
}

/// Run `advance w1 --format json`; stdout must be one JSON document.
fn advance_json(repo: &TestRepo) -> (bool, serde_json::Value) {
    let out = repo.maw_raw_exact(&["ws", "advance", "w1", "--format", "json"]);
    let json = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}):\n{}", text(&out)));
    (out.status.success(), json)
}

fn commit_w1(repo: &TestRepo) {
    repo.git_in_workspace("w1", &["add", "-A"]);
    repo.git_in_workspace("w1", &["commit", "-qm", "w1 work"]);
}

/// bn-1c98f: a commit that conflicts with the epoch is reported as such.
#[test]
fn conflicted_rebase_of_commits_is_not_a_success() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.delete_file("w1", "other.txt");
    commit_w1(&repo);
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    repo.modify_file("w2", "other.txt", "changed on main\n");
    land_w2(&repo);

    // The second run has nothing to advance, but is not a success either.
    for run in ["advance", "already current"] {
        let (ok, json) = advance_json(&repo);
        assert!(!ok, "{run}: {json}");
        assert_eq!(json["success"], false, "{run}: {json}");
        let got: Vec<_> = json["conflicts"]
            .as_array()
            .expect("conflicts")
            .iter()
            .map(|c| (c["path"].as_str(), c["conflict_type"].as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (Some("a.txt"), Some("content")),
                (Some("other.txt"), Some("delete_mod_conflict"))
            ],
            "{run}"
        );
        assert_held_back(&repo);
    }
    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains("Nothing to do"), "{}", text(&out));

    repo.maw_ok(&["ws", "resolve", "w1", "--keep", "w1"]);
    let (ok, json) = advance_json(&repo);
    assert!(ok && json["success"] == true, "{json}");
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

/// A clean rebase of commits stays a success, with only JSON on stdout.
#[test]
fn clean_rebase_of_commits_is_a_success() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    commit_w1(&repo);
    repo.modify_file("w2", "a.txt", &lines(&[(30, "MAIN")]));
    land_w2(&repo);
    let (ok, json) = advance_json(&repo);
    assert!(ok && json["success"] == true, "{json}");
    assert_eq!(json["conflicts"], serde_json::json!([]));
    assert_eq!(
        repo.read_file("w1", "a.txt").as_deref(),
        Some(lines(&[(5, "WORKSPACE"), (30, "MAIN")]).as_str())
    );
}

/// bn-ss681: committing the file of a markerless conflict does not settle it,
/// neither at the current epoch nor when there is a new one.
#[test]
fn committed_but_unaccepted_conflict_stops_the_next_advance() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.delete_file("w2", "a.txt");
    land_w2(&repo);
    let (first, _) = advance_conflicts(&repo, &[("a.txt", "delete_mod_conflict")]);

    let (ok, json) = advance_json(&repo);
    assert!(!ok && json["success"] == false, "{json}");
    assert_eq!(json["conflicts"], first["conflicts"]);
    assert_eq!(json["recovery_ref"], first["recovery_ref"]);

    repo.maw_ok(&["ws", "create", "w3", "--from", "main"]);
    repo.add_file("w3", "w3.txt", "w3\n");
    repo.git_in_workspace("w3", &["add", "-A"]);
    repo.git_in_workspace("w3", &["commit", "-qm", "w3"]);
    let out = merge(&repo, "w3");
    assert!(out.status.success(), "{}", text(&out));
    // Committed only now: the auto-rebase after w3's merge skips a dirty w1.
    commit_w1(&repo);
    let head = repo.workspace_head("w1");
    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("nothing was changed"), "{}", text(&out));
    assert!(
        text(&out).contains("--accept-current -- a.txt"),
        "{}",
        text(&out)
    );
    assert_eq!(repo.workspace_head("w1"), head);

    let out = accept(&repo, &["a.txt"]);
    assert!(out.status.success(), "{}", text(&out));
    let (ok, json) = advance_json(&repo);
    assert!(ok && json["success"] == true, "{json}");
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

/// A second conflicted advance must not drop the first one's pinned files:
/// the snapshot ref has a fixed name and is overwritten.
#[test]
fn a_second_advance_keeps_the_first_recovery_pin() {
    let repo = setup();
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w2", "a.txt", &lines(&[(5, "MAIN")]));
    land_w2(&repo);
    let (first, _) = advance_conflicts(&repo, &[("a.txt", "content")]);

    repo.maw_ok(&["ws", "create", "w3", "--from", "main"]);
    repo.modify_file("w3", "a.txt", &lines(&[(5, "MAIN AGAIN")]));
    repo.git_in_workspace("w3", &["commit", "-qam", "w3"]);
    let out = merge(&repo, "w3");
    assert!(out.status.success(), "{}", text(&out));
    repo.modify_file("w1", "a.txt", &lines(&[(5, "RESOLVED")]));
    let (second, _) = advance_conflicts(&repo, &[("a.txt", "content")]);
    assert_ne!(first["recovery_ref"], second["recovery_ref"]);

    assert_eq!(
        recovered(&repo, &first, "a.txt").trim_end(),
        lines(&[(5, "WORKSPACE")]).trim_end()
    );
}

/// Merge drivers from `.gitattributes` apply as they do for a dirty target.
#[test]
fn merge_drivers_are_honoured() {
    let repo = TestRepo::new();
    repo.seed_files(&[
        (".gitattributes", "*.log merge=union\n*.bin merge=binary\n"),
        ("j.log", "start\n"),
        ("d.bin", "base\n"),
    ]);
    repo.maw_ok(&["ws", "create", "w1", "--from", "main", "--persistent"]);
    repo.maw_ok(&["ws", "create", "w2", "--from", "main", "--persistent"]);
    repo.modify_file("w1", "j.log", "start\nworkspace\n");
    repo.modify_file("w1", "d.bin", "workspace\n");
    repo.modify_file("w2", "j.log", "start\nmain\n");
    repo.modify_file("w2", "d.bin", "main\n");
    land_w2(&repo);

    let (json, _) = advance_conflicts(&repo, &[("d.bin", "content")]);
    let log = repo.read_file("w1", "j.log").expect("j.log");
    assert!(
        log.contains("main\n") && log.contains("workspace\n"),
        "{log}"
    );
    assert_eq!(repo.read_file("w1", "d.bin").as_deref(), Some("main\n"));
    assert_eq!(recovered(&repo, &json, "d.bin").trim_end(), "workspace");
    let out = accept(&repo, &["d.bin"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

#[cfg(unix)]
#[test]
fn modes_symlinks_and_directory_swaps() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let repo = TestRepo::new();
    repo.seed_files(&[
        ("run.sh", &lines(&[])),
        ("link", "a regular file\n"),
        ("swap", "a file\n"),
    ]);
    repo.maw_ok(&["ws", "create", "w1", "--from", "main", "--persistent"]);
    repo.maw_ok(&["ws", "create", "w2", "--from", "main", "--persistent"]);
    let (w1, w2) = (repo.workspace_path("w1"), repo.workspace_path("w2"));

    // Main: chmod +x and an edit; file edits.
    repo.modify_file("w2", "run.sh", &lines(&[(30, "MAIN")]));
    std::fs::set_permissions(w2.join("run.sh"), std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    repo.modify_file("w2", "link", "edited on main\n");
    repo.modify_file("w2", "swap", "edited on main\n");
    // Workspace: another edit; file -> symlink; file -> directory.
    repo.modify_file("w1", "run.sh", &lines(&[(5, "WORKSPACE")]));
    std::fs::remove_file(w1.join("link")).expect("rm");
    symlink("run.sh", w1.join("link")).expect("symlink");
    std::fs::remove_file(w1.join("swap")).expect("rm");
    repo.add_file("w1", "swap/inner.txt", "inner\n");
    land_w2(&repo);

    let (json, _) = advance_conflicts(
        &repo,
        &[
            ("link", "type_change"),
            ("swap", "directory_change"),
            ("swap/inner.txt", "directory_change"),
        ],
    );
    assert_eq!(
        repo.read_file("w1", "run.sh").as_deref(),
        Some(lines(&[(5, "WORKSPACE"), (30, "MAIN")]).as_str())
    );
    let mode = std::fs::metadata(w1.join("run.sh"))
        .expect("stat")
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "main's chmod +x was reverted");
    assert_eq!(
        repo.read_file("w1", "swap").as_deref(),
        Some("edited on main\n")
    );
    assert_eq!(
        recovered(&repo, &json, "swap/inner.txt").trim_end(),
        "inner"
    );
    // One at a time; a directory covers what is recorded under it.
    let out = accept(&repo, &["link"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_held_back(&repo);
    let out = accept(&repo, &["swap"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = merge(&repo, "w1");
    assert!(out.status.success(), "{}", text(&out));
}

/// Commits plus uncommitted files: refused, nothing touched, files named.
#[test]
fn commits_plus_dirty_files_are_refused_with_the_paths() {
    let repo = setup();
    repo.add_file("w1", "committed.txt", "c\n");
    repo.git_in_workspace("w1", &["add", "-A"]);
    repo.git_in_workspace("w1", &["commit", "-qm", "w1 commit"]);
    let head = repo.workspace_head("w1");
    repo.modify_file("w1", "a.txt", &lines(&[(5, "WORKSPACE")]));
    repo.modify_file("w2", "a.txt", &lines(&[(30, "MAIN")]));
    land_w2(&repo);

    let out = repo.maw_raw_exact(&["ws", "advance", "w1"]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("M a.txt"), "dirty file not named:\n{all}");
    assert!(all.contains("Commit or stash first"), "{all}");
    assert_eq!(repo.workspace_head("w1"), head);
    assert_eq!(
        repo.read_file("w1", "a.txt").as_deref(),
        Some(lines(&[(5, "WORKSPACE")]).as_str())
    );
}

/// The dirty target of a merge shares the replay: a file renamed there, or
/// one whose name git quotes, must not silently revert the merged change.
#[test]
fn dirty_merge_target_with_renamed_and_non_ascii_files() {
    let repo = TestRepo::new();
    repo.seed_files(&[("a.txt", &lines(&[])), ("n\u{e9}w.txt", &lines(&[]))]);
    repo.maw_ok(&["ws", "create", "w2", "--from", "main"]);
    repo.modify_file("w2", "a.txt", &lines(&[(30, "MAIN")]));
    repo.modify_file("w2", "n\u{e9}w.txt", &lines(&[(30, "MAIN")]));
    repo.delete_file("default", "a.txt");
    repo.add_file("default", "renamed.txt", &lines(&[]));
    repo.modify_file("default", "n\u{e9}w.txt", &lines(&[(5, "LOCAL")]));
    repo.git_in_workspace("w2", &["commit", "-qam", "w2 work"]);
    let out = merge(&repo, "w2");
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert_eq!(
        repo.read_file("default", "n\u{e9}w.txt").as_deref(),
        Some(lines(&[(5, "LOCAL"), (30, "MAIN")]).as_str()),
        "{all}"
    );
    assert!(all.contains("delete_mod_conflict"), "{all}");
    assert!(repo.file_exists("default", "renamed.txt"));
}
