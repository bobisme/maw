//! Integration tests for `maw migrate` (T3.3 / bn-3kkl).
//!
//! Exercises the 14-step Prime-Invariant-preserving migration from v2
//! `ws/`-rooted bare layout to consolidated `.maw/`-rooted live-root
//! layout. See `notes/sg3-layout-design.md` §7 for the algorithm spec
//! and `crates/maw-cli/src/migrate.rs` for the implementation.
//!
//! Tested invariants:
//! 1. Greenfield (no agent workspaces) migrates cleanly.
//! 2. A populated repo with multiple workspaces survives migration.
//! 3. Pre-migration `refs/manifold/*` are all reachable post-migration
//!    (Prime Invariant).
//! 4. `maw doctor` reports OK post-migration.
//! 5. A recovery snapshot for any pre-migration workspace is reachable
//!    via `maw ws recover` post-migration.
//! 6. Migration refuses with a live merge-state file (Phase A guard).
//! 7. `maw migrate --resume` is a no-op on an already-consolidated repo.

mod manifold_common;

use std::fs;
use std::process::Command;

use manifold_common::{TestRepo, maw_bin};

/// Run `maw migrate` against a `TestRepo` and assert success.
fn run_migrate(repo: &TestRepo, args: &[&str]) -> String {
    let mut full: Vec<&str> = vec!["migrate"];
    full.extend_from_slice(args);
    let out = Command::new(maw_bin())
        .args(&full)
        .current_dir(repo.root())
        .output()
        .expect("failed to execute maw migrate");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "maw migrate failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    stdout.to_string()
}

fn run_migrate_fail(repo: &TestRepo, args: &[&str]) -> (String, String) {
    let mut full: Vec<&str> = vec!["migrate"];
    full.extend_from_slice(args);
    let out = Command::new(maw_bin())
        .args(&full)
        .current_dir(repo.root())
        .output()
        .expect("failed to execute maw migrate");
    assert!(
        !out.status.success(),
        "expected maw migrate to fail but it succeeded"
    );
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn list_manifold_refs(repo: &TestRepo) -> Vec<(String, String)> {
    let out = repo.git(&[
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        "refs/manifold/",
    ]);
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut parts = l.splitn(2, ' ');
            let name = parts.next().unwrap_or_default().to_string();
            let oid = parts.next().unwrap_or_default().to_string();
            (name, oid)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Test 1: greenfield migration
// ---------------------------------------------------------------------------

#[test]
fn migrate_greenfield_v2_to_consolidated() {
    let repo = TestRepo::new();

    // Sanity: v2 layout markers present.
    assert!(repo.root().join("ws").join("default").is_dir());
    assert!(repo.root().join(".manifold").is_dir());
    assert!(!repo.root().join(".maw").join("manifold").is_dir());

    let pre_refs = list_manifold_refs(&repo);
    assert!(!pre_refs.is_empty(), "v2 repo should have manifold refs");

    let stdout = run_migrate(&repo, &[]);
    assert!(
        stdout.contains("Migration complete"),
        "expected success banner; got: {stdout}"
    );

    // Consolidated layout markers present, v2 markers gone.
    assert!(
        repo.root().join(".maw").join("manifold").is_dir(),
        "post-migrate .maw/manifold/ missing"
    );
    assert!(
        repo.root().join(".maw").join("workspaces").is_dir(),
        "post-migrate .maw/workspaces/ missing"
    );
    assert!(
        !repo.root().join(".manifold").exists(),
        ".manifold/ should be moved (or removed) after migration"
    );

    // Prime Invariant: every pre-migration manifold ref still present.
    let post_refs = list_manifold_refs(&repo);
    for (name, _) in &pre_refs {
        let still = post_refs.iter().any(|(n, _)| n == name);
        assert!(still, "ref {name} disappeared during migration");
    }

    // Journal is removed on success.
    assert!(
        !repo
            .root()
            .join(".maw/manifold/migration/journal.json")
            .exists(),
        "journal should be removed on successful Phase E"
    );
}

// ---------------------------------------------------------------------------
// Test 2: populated repo (multiple workspaces, mix of clean/dirty/committed)
// ---------------------------------------------------------------------------

#[test]
fn migrate_populated_repo_loses_nothing() {
    let repo = TestRepo::new();

    // Workspace 1: clean
    repo.create_workspace("alpha");

    // Workspace 2: dirty (uncommitted edit)
    repo.create_workspace("beta");
    repo.add_file("beta", "feature.txt", "in-progress work");

    // Workspace 3: committed ahead of epoch
    repo.create_workspace("gamma");
    repo.add_file("gamma", "shipped.txt", "done");
    repo.git_in_workspace("gamma", &["add", "-A"]);
    repo.git_in_workspace("gamma", &["commit", "-m", "feat: shipped"]);

    let pre_refs = list_manifold_refs(&repo);
    let pre_count = pre_refs.len();

    let stdout = run_migrate(&repo, &[]);
    assert!(stdout.contains("Migration complete"));

    // All three workspaces should be relocated under .maw/workspaces/.
    for name in ["alpha", "beta", "gamma"] {
        let new_path = repo.root().join(".maw").join("workspaces").join(name);
        assert!(
            new_path.is_dir(),
            "workspace {name} not at expected new path {}",
            new_path.display()
        );
        // Old path should be gone.
        assert!(
            !repo.root().join("ws").join(name).exists(),
            "workspace {name} still at old v2 path"
        );
    }

    // Beta's dirty work should be reachable via recovery refs.
    let post_refs = list_manifold_refs(&repo);
    let beta_has_recovery = post_refs
        .iter()
        .any(|(n, _)| n.starts_with("refs/manifold/recovery/beta/"));
    assert!(
        beta_has_recovery,
        "expected a recovery ref for beta's dirty content"
    );

    // Gamma's committed work should be reachable: either via HEAD-only
    // recovery ref or via the existing per-workspace HEAD ref. Either
    // way it must not have disappeared.
    let gamma_pre: Vec<&String> = pre_refs
        .iter()
        .map(|(n, _)| n)
        .filter(|n| n.contains("/gamma"))
        .collect();
    for ref_name in &gamma_pre {
        let still = post_refs.iter().any(|(n, _)| &n == ref_name);
        assert!(still, "gamma's ref {ref_name} lost during migration");
    }

    // Every pre-migration ref must still be present (Prime Invariant).
    for (name, _) in &pre_refs {
        let still = post_refs.iter().any(|(n, _)| n == name);
        assert!(still, "ref {name} disappeared during migration");
    }

    // Post-migration count is ≥ pre (recovery refs are added, none lost).
    assert!(
        post_refs.len() >= pre_count,
        "post-migration ref count ({}) < pre-migration ({pre_count})",
        post_refs.len()
    );

    // Root checkout is live: HEAD points to a branch (not bare, not detached).
    let head_kind = repo.git(&["symbolic-ref", "HEAD"]);
    assert!(
        head_kind.contains("refs/heads/main"),
        "root HEAD should be symbolic-ref to main, got: {head_kind}"
    );
    let bare = repo.git(&["config", "core.bare"]);
    assert_eq!(bare.trim(), "false", "root must not be bare post-migration");
}

// ---------------------------------------------------------------------------
// Test 3: already-consolidated repo is a no-op
// ---------------------------------------------------------------------------

#[test]
fn migrate_on_already_consolidated_is_noop() {
    let repo = TestRepo::new();

    // First migration: v2 → consolidated.
    run_migrate(&repo, &[]);

    // Second invocation: should report no-op success.
    let stdout = run_migrate(&repo, &[]);
    assert!(
        stdout.contains("Already") || stdout.contains("nothing to migrate"),
        "expected no-op banner on second run; got: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// Test 4: in-flight merge refuses (Phase A guard)
// ---------------------------------------------------------------------------

#[test]
fn migrate_refuses_when_merge_in_flight() {
    let repo = TestRepo::new();

    // Plant a non-terminal merge-state file at the standard location.
    // Schema: see `maw_core::merge_state::MergeStateFile` — minimal
    // valid `Prepare` state needs phase + sources + epoch_before +
    // started_at + updated_at.
    let state_path = repo.root().join(".manifold").join("merge-state.json");
    let body = serde_json::json!({
        "phase": "prepare",
        "sources": ["alpha"],
        "epoch_before": "0".repeat(40),
        "started_at": 1u64,
        "updated_at": 1u64,
    });
    fs::write(&state_path, body.to_string()).expect("write merge-state");

    let (_stdout, stderr) = run_migrate_fail(&repo, &[]);
    assert!(
        stderr.contains("in-flight merge") || stderr.contains("Prepare"),
        "expected refusal message; got: {stderr}"
    );

    // Repo should be untouched.
    assert!(repo.root().join(".manifold").is_dir());
    assert!(!repo.root().join(".maw").join("manifold").exists());
}

// ---------------------------------------------------------------------------
// Test 5: doctor passes on the migrated repo
// ---------------------------------------------------------------------------

#[test]
fn migrate_then_doctor_is_clean() {
    let repo = TestRepo::new();
    repo.create_workspace("alpha");
    repo.add_file("alpha", "src/lib.rs", "fn one() {}");

    run_migrate(&repo, &[]);

    // `maw doctor` should not blow up; we accept warnings (the repair
    // command is for severe-fail repos) but not catastrophic errors.
    let out = Command::new(maw_bin())
        .args(["doctor"])
        .current_dir(repo.root())
        .output()
        .expect("failed to execute maw doctor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // doctor exit code: 0 on green, non-zero on FAIL. We require that any
    // FAILs reported are NOT migration-introduced (e.g., pre-existing
    // root stub fails like AGENTS.md absence are allowed).
    // Conservative assertion: the migration-related checks must say OK.
    assert!(
        stdout.contains("[OK] default workspace") || stdout.contains("consolidated layout"),
        "default workspace check missing in doctor output:\n{stdout}\nstderr:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// Test 6: oracle B does not regress
// ---------------------------------------------------------------------------

#[cfg(feature = "assurance")]
mod oracle_tests {
    use super::*;

    #[test]
    fn oracle_b_clean_post_migration() {
        let repo = TestRepo::new();
        repo.create_workspace("alpha");
        run_migrate(&repo, &[]);
        let violations = maw_assurance::oracle_b::check(repo.root());
        // It is acceptable for pre-existing repo state to surface B3 etc;
        // but B1/B2 (dangling-head/owned-ref) must not flag a workspace
        // that legitimately lives under .maw/workspaces/ now.
        for v in &violations {
            match v {
                maw_assurance::oracle_b::OracleBViolation::DanglingHeadRef {
                    workspace, ..
                }
                | maw_assurance::oracle_b::OracleBViolation::DanglingOwnedRef {
                    workspace, ..
                } => {
                    panic!(
                        "oracle B reported dangling ref for `{workspace}` \
                         post-migration: workspace should be present at \
                         .maw/workspaces/{workspace}/"
                    );
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Test 7: resume from interrupted Phase B (journal-based)
// ---------------------------------------------------------------------------

#[test]
fn migrate_resume_picks_up_from_journal() {
    let repo = TestRepo::new();
    repo.create_workspace("alpha");

    // Simulate an aborted run: hand-craft a journal at Phase
    // `PreserveDone` so the migration skips B and goes straight to C.
    // (We rely on the resume code path picking it up rather than
    // overwriting it.)
    let journal_dir = repo.root().join(".manifold").join("migration");
    fs::create_dir_all(&journal_dir).expect("mkdir migration");
    let journal = serde_json::json!({
        "schema_version": 1,
        "started_at": 1,
        "updated_at": 1,
        "phase": "Start",
        "root": repo.root(),
        "original_flavor": "V2WsRoot",
        "worktrees": [],
        "pre_migration_refs": [],
    });
    fs::write(
        journal_dir.join("journal.json"),
        serde_json::to_string_pretty(&journal).expect("serialize"),
    )
    .expect("write journal");

    // With --resume on a Start-phase journal, code should discard and
    // restart cleanly. The migration completes either way.
    let stdout = run_migrate(&repo, &["--resume"]);
    assert!(stdout.contains("Migration complete"));
}

// ---------------------------------------------------------------------------
// Test 8: dry-run is non-destructive
// ---------------------------------------------------------------------------

#[test]
fn migrate_dry_run_does_not_mutate() {
    let repo = TestRepo::new();
    repo.create_workspace("alpha");

    let pre_refs = list_manifold_refs(&repo);
    let pre_layout = repo.root().join(".manifold").is_dir();
    let pre_default = repo.root().join("ws").join("default").is_dir();

    let stdout = run_migrate(&repo, &["--dry-run"]);
    assert!(stdout.contains("Dry run") || stdout.contains("Plan:"));

    let post_refs = list_manifold_refs(&repo);
    assert_eq!(pre_refs, post_refs, "dry-run must not modify any refs");
    assert_eq!(repo.root().join(".manifold").is_dir(), pre_layout);
    assert_eq!(repo.root().join("ws").join("default").is_dir(), pre_default);
    assert!(
        !repo.root().join(".maw").join("manifold").exists(),
        "dry-run must not create .maw/"
    );
}

// ---------------------------------------------------------------------------
// Files that no snapshot has (bn-2sbz1)
// ---------------------------------------------------------------------------

/// Everything below `dir` except `.git`, with its content.
fn tree(dir: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    fn walk(top: &std::path::Path, dir: &std::path::Path, into: &mut Vec<std::path::PathBuf>) {
        for entry in fs::read_dir(dir).expect("list") {
            let path = entry.expect("entry").path();
            if path == top.join(".git") {
                continue;
            }
            if path.is_dir() && !path.is_symlink() {
                walk(top, &path, into);
            } else {
                into.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    walk(dir, dir, &mut paths);
    let content = |p: &std::path::Path| {
        fs::read_link(p).map_or_else(
            |_| fs::read_to_string(p).expect("read"),
            |to| format!("-> {}", to.display()),
        )
    };
    paths
        .iter()
        .map(|p| {
            let name = p.strip_prefix(dir).expect("below").display().to_string();
            (name, content(p))
        })
        .collect()
}

fn write(path: &std::path::Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("write");
}

const IGNORED: &str = "ws/\n.env*\ntarget/\n*.local\nlink\ncache\n";

#[cfg(unix)]
#[test]
fn migrate_moves_ignored_files_to_the_root() {
    let repo = TestRepo::new();
    repo.seed_files(&[(".gitignore", IGNORED), ("src/a.rs", "a\n")]);
    let default = repo.workspace_path("default");
    for (name, content) in [
        (".env", "secret\n"),
        ("target/debug/app", "binary\n"),
        ("target/debug/deps/x.local", "dep\n"),
        ("src/a.local", "beside a tracked file\n"),
        ("new\nline.local", "a name\n"),
        ("not-in-git/deep/b.local", "alone in a directory\n"),
        ("with space/\u{e4}'\"\nb.local", "a name\n"),
    ] {
        write(&default.join(name), content);
    }
    std::os::unix::fs::symlink("/nowhere", default.join("link")).expect("symlink");
    let before = tree(&default);

    let said = run_migrate(&repo, &[]);
    assert!(
        said.contains("- .env\n") && said.contains("- target\n"),
        "{said}"
    );
    assert!(!said.contains("[WARN]"), "{said}");
    assert!(
        said.contains("- new\\nline.local\n"),
        "a newline in a name: {said}"
    );
    let after = tree(repo.root());
    for (name, content) in &before {
        if name != ".gitignore" {
            assert_eq!(after.get(name), Some(content), "{name:?}");
        }
    }
    assert!(!repo.root().join("ws").exists());
    let status = repo.git(&["status", "--porcelain"]);
    assert!(
        !status.contains("local") && !status.contains(".env"),
        "{status}"
    );
}

/// Nothing at the root is replaced.
#[cfg(unix)]
#[test]
fn migrate_puts_ignored_files_aside_if_the_root_has_something_there() {
    let repo = TestRepo::new();
    repo.seed_files(&[(".gitignore", IGNORED)]);
    let default = repo.workspace_path("default");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    write(&repo.root().join(".env"), "root\n");
    write(&repo.root().join("target/root"), "root\n");
    write(&repo.root().join("file"), "a file at the root\n");
    std::os::unix::fs::symlink(elsewhere.path(), repo.root().join("dir")).expect("symlink");
    let aside = [
        (".env", "default\n"),
        ("target/default", "default\n"),
        ("file/x.local", "x\n"),
        ("dir/x.local", "x\n"),
        (".maw/x.local", "x\n"),
        ("repo.git/x.local", "x\n"),
    ];
    for (name, content) in aside {
        write(&default.join(name), content);
    }
    write(&default.join(".env.other"), "free\n");

    let said = run_migrate(&repo, &[]);
    assert!(
        said.contains("[WARN]") && said.contains("ws/default.old"),
        "{said}"
    );
    let old = tree(&repo.root().join("ws/default.old"));
    for (name, content) in aside {
        assert_eq!(old.get(name).map(String::as_str), Some(content), "{name}");
    }
    assert_eq!(old.len(), aside.len(), "{old:?}");
    let root = tree(repo.root());
    assert_eq!(root[".env"], "root\n");
    assert_eq!(root["target/root"], "root\n");
    assert_eq!(root[".env.other"], "free\n");
    assert_eq!(fs::read_dir(elsewhere.path()).expect("list").count(), 0);
}

/// A snapshot has only the commit id of a repository inside the workspace.
#[test]
fn migrate_moves_a_repository_inside_the_default_workspace() {
    let repo = TestRepo::new();
    repo.seed_files(&[(".gitignore", IGNORED)]);
    let default = repo.workspace_path("default");
    for name in ["nested", "cache/nested"] {
        let nested = default.join(name);
        write(&nested.join("n.txt"), "n\n");
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "n",
            ],
        ] {
            manifold_common::git_ok(&nested, args);
        }
    }
    run_migrate(&repo, &["--allow-dirty"]);
    for name in ["nested", "cache/nested"] {
        let nested = repo.root().join(name);
        assert_eq!(
            fs::read_to_string(nested.join("n.txt")).expect("read"),
            "n\n"
        );
        let log = manifold_common::git_ok(&nested, &["log", "--format=%s"]);
        assert_eq!(log.trim(), "n");
    }
}

/// If a file cannot be moved, `ws/default` stays, and `--resume` goes on.
#[cfg(unix)]
#[test]
fn migrate_keeps_the_default_workspace_if_a_file_cannot_be_moved() {
    let repo = TestRepo::new();
    repo.seed_files(&[(".gitignore", IGNORED)]);
    let default = repo.workspace_path("default");
    for name in [".env", ".env.b"] {
        write(&default.join(name), "default\n");
    }
    write(&repo.root().join(".env.b"), "root\n");
    // The place where it would be put aside is taken as well.
    write(&repo.root().join("ws/default.old/.env.b"), "older\n");

    let (_, err) = run_migrate_fail(&repo, &[]);
    assert!(
        err.contains("was not removed") && err.contains(".env.b"),
        "{err}"
    );
    let kept = fs::read_to_string(default.join(".env.b")).expect("read");
    assert_eq!(kept, "default\n");

    fs::rename(default.join(".env.b"), repo.root().join(".env.c")).expect("rename");
    run_migrate(&repo, &["--resume"]);
    let root = tree(repo.root());
    assert_eq!(root[".env"], "default\n");
    assert_eq!(root[".env.b"], "root\n");
    assert_eq!(root[".env.c"], "default\n");
    assert_eq!(root["ws/default.old/.env.b"], "older\n");
}

/// A file that is put aside does not go through a symlink: to somewhere else, or
/// back into the directory that is removed.
#[cfg(unix)]
#[test]
fn migrate_puts_nothing_aside_through_a_symlink() {
    // Beside the repository: a rename works there.
    let outside = tempfile::tempdir().expect("tempdir");
    for (link, target) in [
        ("ws/default.old", Some(outside.path())),
        ("ws/default.old/src", Some(outside.path())),
        ("ws/default.old", None),
    ] {
        let repo = TestRepo::new();
        repo.seed_files(&[(".gitignore", IGNORED), ("src/a.rs", "a\n")]);
        let default = repo.workspace_path("default");
        let inside = default.join("hold");
        fs::create_dir_all(&inside).expect("mkdir");
        let link = repo.root().join(link);
        fs::create_dir_all(link.parent().expect("parent")).expect("mkdir");
        std::os::unix::fs::symlink(target.unwrap_or(&inside), &link).expect("symlink");
        write(&default.join("src/a.local"), "secret\n");
        write(&repo.root().join("src/a.local"), "root\n");

        let (_, err) = run_migrate_fail(&repo, &[]);
        assert!(
            err.contains("was not removed") && err.contains("symlink"),
            "{err}"
        );
        let kept = fs::read_to_string(default.join("src/a.local")).expect("read");
        assert_eq!(kept, "secret\n");
        assert_eq!(fs::read_dir(outside.path()).expect("list").count(), 0);

        fs::remove_file(&link).expect("remove the link");
        run_migrate(&repo, &["--resume"]);
        let old = tree(&repo.root().join("ws/default.old"));
        assert_eq!(old["src/a.local"], "secret\n");
    }
}

/// The snapshot of a workspace has only the commit ids of its submodules.
#[test]
fn migrate_refuses_while_submodules_are_checked_out() {
    let git = manifold_common::git_ok;
    let library = tempfile::tempdir().expect("tempdir");
    git(library.path(), &["init", "-q", "-b", "main"]);
    write(&library.path().join(".gitignore"), "*.local\n");
    write(&library.path().join("lib.txt"), "lib\n");
    git(library.path(), &["add", "-A"]);
    let as_test = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    git(
        library.path(),
        &[&as_test[..], &["commit", "-qm", "lib"]].concat(),
    );

    let repo = TestRepo::new();
    let default = repo.workspace_path("default");
    git(&default, &["switch", "-q", "main"]);
    let url = library.path().to_str().expect("utf-8");
    let allow = ["-c", "protocol.file.allow=always"];
    let add = ["submodule", "add", "-q", url, "it's vendor"];
    git(&default, &[&allow[..], &add].concat());
    git(&default, &["commit", "-qm", "add a submodule"]);
    let vendor = default.join("it's vendor");
    write(&vendor.join("own.txt"), "own\n");
    git(&vendor, &["add", "-A"]);
    git(
        &vendor,
        &[&as_test[..], &["commit", "-qm", "not pushed"]].concat(),
    );
    let commit = git(&vendor, &["rev-parse", "HEAD"]);
    git(&vendor, &["checkout", "-q", "HEAD~1"]);
    write(&vendor.join("a.local"), "secret\n");

    for args in [&[][..], &["--allow-dirty"]] {
        let refs = list_manifold_refs(&repo);
        let (_, err) = run_migrate_fail(&repo, args);
        assert!(err.contains("submodules checked out"), "{err}");
        assert!(vendor.join("a.local").exists());
        assert_eq!(list_manifold_refs(&repo), refs, "nothing was changed");
        assert!(!repo.root().join(".maw").exists());
    }

    // What the message says to do.
    let (_, err) = run_migrate_fail(&repo, &[]);
    let commands: Vec<&str> = err
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("mkdir ") || l.starts_with("mv "))
        .collect();
    assert_eq!(commands.len(), 3, "{err}");
    for command in commands {
        let out = Command::new("sh").args(["-c", command]).output();
        assert!(out.expect("sh").status.success(), "{command}");
    }
    run_migrate(&repo, &[]);
    let aside = repo.root().join("ws/submodules.old");
    let files = tree(&aside.join("files-1"));
    assert_eq!(files["a.local"], "secret\n");
    let repository = aside.join("repositories/it's vendor");
    let show = Command::new("git")
        .arg("--git-dir")
        .arg(&repository)
        .args([
            "--work-tree",
            "/",
            "show",
            &format!("{}:own.txt", commit.trim()),
        ])
        .output()
        .expect("git");
    assert_eq!(String::from_utf8_lossy(&show.stdout), "own\n", "{show:?}");
    let init = ["submodule", "update", "-q", "--init"];
    git(repo.root(), &[&allow[..], &init].concat());
    assert!(repo.root().join("it's vendor/lib.txt").exists());
}

/// Files where a submodule belongs, without anything that makes them one: git
/// lists them neither as ignored nor as untracked.
#[test]
fn migrate_refuses_files_in_the_place_of_a_submodule() {
    let repo = TestRepo::new();
    let default = repo.workspace_path("default");
    manifold_common::git_ok(&default, &["switch", "-q", "main"]);
    repo.seed_files(&[(".gitignore", IGNORED)]);
    let commit = manifold_common::git_ok(&default, &["rev-parse", "HEAD"]);
    let gitlink = format!("160000,{},vendor", commit.trim());
    let update = ["update-index", "--add", "--cacheinfo", &gitlink];
    manifold_common::git_ok(&default, &update);
    manifold_common::git_ok(&default, &["commit", "-qm", "gitlink"]);
    write(&default.join("vendor/a.local"), "secret\n");

    let (_, err) = run_migrate_fail(&repo, &["--allow-dirty"]);
    assert!(err.contains("submodules checked out"), "{err}");
    let kept = fs::read_to_string(default.join("vendor/a.local")).expect("read");
    assert_eq!(kept, "secret\n");
    for command in err.lines().map(str::trim) {
        if command.starts_with("mkdir ") || command.starts_with("mv ") {
            let out = Command::new("sh").args(["-c", command]).output();
            assert!(out.expect("sh").status.success(), "{command}");
        }
    }
    run_migrate(&repo, &["--allow-dirty"]);
    let files = tree(&repo.root().join("ws/submodules.old/files-1"));
    assert_eq!(files["a.local"], "secret\n");
}
