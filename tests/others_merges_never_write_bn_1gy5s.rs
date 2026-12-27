//! bn-1gy5s: a merge never writes to a workspace that is not part of it. maw
//! replays the other workspaces' commits without moving anything, records what
//! would conflict, and keeps saying so until it is resolved.

mod manifold_common;

use manifold_common::{TestRepo, git_ok};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn lines(edits: &[(usize, &str)]) -> String {
    (1..=40).fold(String::new(), |s, n| {
        let edit = edits.iter().find(|(at, _)| *at == n);
        s + &edit.map_or_else(|| n.to_string(), |(_, text)| (*text).to_owned()) + "\n"
    })
}

struct Fixture {
    repo: TestRepo,
    side: PathBuf,
}

/// Everything somebody who works in a workspace could notice.
#[derive(Debug, PartialEq)]
struct Seen {
    head: String,
    index: String,
    reflog: String,
    files: BTreeMap<PathBuf, (Vec<u8>, SystemTime)>,
}

fn files(dir: &Path, into: &mut BTreeMap<PathBuf, (Vec<u8>, SystemTime)>) {
    for entry in std::fs::read_dir(dir).expect("list") {
        let entry = entry.expect("entry");
        if entry.file_name() == ".git" {
            continue;
        }
        let meta = entry.metadata().expect("metadata");
        if meta.is_dir() {
            files(&entry.path(), into);
        } else {
            let content = std::fs::read(entry.path()).expect("read");
            into.insert(entry.path(), (content, meta.modified().expect("mtime")));
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let repo = TestRepo::new();
        let plain = lines(&[]);
        repo.seed_files(&[("a.txt", &plain), ("b.txt", &plain)]);
        repo.maw_ok(&["ws", "create", "side"]);
        let side = repo.workspace_path("side");
        Self { repo, side }
    }

    fn commit(&self, ws: &str, file: &str, content: &str) {
        self.repo.add_file(ws, file, content);
        self.repo.git_in_workspace(ws, &["add", "-A"]);
        self.repo
            .git_in_workspace(ws, &["commit", "-qm", &format!("{ws} changes {file}")]);
    }

    /// Another workspace changes `file` on main. Returns what the merge printed.
    fn main_changes(&self, name: &str, file: &str, content: &str) -> String {
        self.repo.maw_ok(&["ws", "create", name]);
        self.commit(name, file, content);
        self.said(&["ws", "merge", name, "--destroy", "--message", name])
    }

    fn said(&self, args: &[&str]) -> String {
        let out = self.repo.maw_raw(args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "maw {args:?}: {text}");
        text
    }

    fn seen(&self) -> Seen {
        let mut all = BTreeMap::new();
        files(&self.side, &mut all);
        Seen {
            head: git_ok(&self.side, &["rev-parse", "HEAD"]),
            index: git_ok(&self.side, &["ls-files", "-s"]),
            reflog: git_ok(&self.side, &["reflog", "HEAD"]),
            files: all,
        }
    }

    fn conflict_line(&self) -> Option<String> {
        let said = self.said(&["exec", "side", "--", "true"]);
        let mut found = said.lines().filter(|l| l.starts_with("CONFLICT:"));
        let line = found.next().map(ToOwned::to_owned);
        assert_eq!(found.next(), None, "one line only: {said}");
        line
    }
}

/// The rule, for every state a workspace can be in.
#[test]
fn a_merge_leaves_other_workspaces_alone() {
    type Setup = fn(&Fixture);
    let states: [(&str, Setup); 6] = [
        ("no commits", |_| {}),
        ("clean replay", |f| {
            f.commit("side", "b.txt", &lines(&[(5, "side")]));
        }),
        ("conflict", |f| {
            f.commit("side", "a.txt", &lines(&[(5, "side")]));
        }),
        ("uncommitted", |f| {
            f.repo.modify_file("side", "a.txt", "edited\n");
        }),
        ("commits and uncommitted", |f| {
            f.commit("side", "a.txt", &lines(&[(5, "side")]));
            f.repo.modify_file("side", "b.txt", "edited\n");
        }),
        ("merged main itself", |f| {
            f.main_changes("early", "b.txt", &lines(&[(9, "early")]));
            f.commit("side", "a.txt", &lines(&[(5, "side")]));
            let main = f.repo.current_epoch();
            git_ok(&f.side, &["merge", "-q", "-m", "merge main", &main]);
        }),
    ];
    for (state, setup) in states {
        let f = Fixture::new();
        setup(&f);
        let before = f.seen();
        f.main_changes("one", "a.txt", &lines(&[(5, "one")]));
        f.main_changes("two", "a.txt", &lines(&[(5, "two")]));
        assert_eq!(f.seen(), before, "{state}");
    }
}

/// The same when maw takes commits into the epoch that were made on main
/// without it.
#[test]
fn absorbing_direct_commits_leaves_other_workspaces_alone() {
    for conflict in [false, true] {
        let f = Fixture::new();
        let file = if conflict { "a.txt" } else { "b.txt" };
        f.commit("side", file, &lines(&[(5, "side")]));
        let before = f.seen();
        f.repo.maw_ok(&["ws", "create", "next"]);
        f.commit("next", "new.txt", "new\n");
        let root = f.repo.workspace_path("default");
        // In the v2 layout the default workspace is detached.
        git_ok(&root, &["checkout", "-q", "main"]);
        std::fs::write(root.join("a.txt"), lines(&[(5, "direct")])).expect("write");
        git_ok(&root, &["commit", "-qam", "direct"]);
        f.said(&["ws", "merge", "next", "--destroy", "--message", "next"]);
        assert_eq!(f.seen(), before, "conflict: {conflict}");
        assert_eq!(f.conflict_line().is_some(), conflict);
    }
}

/// Any number of merges gives one conflict, and none once main has taken its
/// change back.
#[test]
fn a_conflict_does_not_nest_and_goes_away() {
    let f = Fixture::new();
    let mine = lines(&[(5, "side")]);
    f.commit("side", "a.txt", &mine);
    for name in ["one", "two", "three"] {
        f.main_changes(name, "a.txt", &lines(&[(5, name)]));
        assert!(f.conflict_line().is_some(), "{name}");
    }
    f.main_changes("back", "a.txt", &lines(&[]));
    assert_eq!(f.conflict_line(), None);
    f.said(&["ws", "merge", "side", "--message", "side"]);
    assert_eq!(f.repo.read_file("default", "a.txt"), Some(mine));
}

/// Every command in the workspace says it, not only the first, until somebody
/// resolves it. The merge that caused it and later ones name the workspace.
#[test]
fn nobody_misses_a_conflict() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    let merge = f.main_changes("one", "a.txt", &lines(&[(5, "one")]));
    assert!(merge.contains("side") && merge.contains("a.txt"), "{merge}");
    let later = f.main_changes("two", "other.txt", "x\n");
    assert!(later.contains("side") && later.contains("a.txt"), "{later}");

    for _ in 0..3 {
        let line = f.conflict_line().expect("said every time");
        for part in ["a.txt", "2 merges ago", "maw ws sync side"] {
            assert!(line.contains(part), "{part}: {line}");
        }
    }
    for surface in [["ws", "status"], ["ws", "list"]] {
        let said = f.said(&surface);
        assert!(said.contains("conflict"), "{surface:?}: {said}");
    }

    // A commit on top does not silence it.
    f.commit("side", "more.txt", "more\n");
    assert!(f.conflict_line().is_some());

    // The sync writes the markers; now the way out is to resolve them.
    let _ = f.repo.maw_raw(&["ws", "sync", "side"]);
    let text = f.repo.read_file("side", "a.txt").expect("a.txt");
    assert_eq!(text.matches("<<<<<<<").count(), 1, "{text}");
    let line = f.conflict_line().expect("still");
    assert!(line.contains("maw ws resolve side"), "{line}");
    f.said(&["ws", "resolve", "side", "--keep", "side"]);
    assert_eq!(f.conflict_line(), None);
    assert_eq!(
        f.repo.read_file("side", "a.txt"),
        Some(lines(&[(5, "side")]))
    );
}

/// Between a sync and the resolution, merges do not touch the markers. Only the
/// next sync replaces them (bn-1c0yx).
#[test]
fn merges_leave_open_markers_alone() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.main_changes("one", "a.txt", &lines(&[(5, "one")]));
    let _ = f.repo.maw_raw(&["ws", "sync", "side"]);
    let before = f.seen();
    f.main_changes("two", "a.txt", &lines(&[(5, "two")]));
    f.said(&["exec", "side", "--", "git", "status"]);
    assert_eq!(f.seen(), before);
}

/// `--force` does not land a recorded conflict, and neither does anything else.
#[test]
fn a_recorded_conflict_cannot_be_merged() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.main_changes("one", "a.txt", &lines(&[(5, "one")]));
    let before = (f.seen(), f.repo.current_epoch());
    for extra in [
        &["--check"][..],
        &["--message", "m"],
        &["--message", "m", "--force"],
    ] {
        let args = [&["ws", "merge", "side"], extra].concat();
        let said = f.repo.maw_fails(&args);
        assert!(said.contains("a.txt"), "{extra:?}: {said}");
        assert!(said.contains("maw ws sync side"), "{extra:?}: {said}");
        assert_eq!((f.seen(), f.repo.current_epoch()), before, "{extra:?}");
    }
}

/// Workspaces that are behind still merge one after the other, and at once.
#[test]
fn a_workspace_that_is_behind_merges() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.repo.maw_ok(&["ws", "create", "third"]);
    f.commit("third", "a.txt", &lines(&[(20, "third")]));
    f.main_changes("one", "a.txt", &lines(&[(35, "one")]));

    let before = f.seen();
    f.said(&["ws", "merge", "side", "--check"]);
    f.said(&["ws", "merge", "side", "third", "--check"]);
    assert_eq!(f.seen(), before, "--check moves nothing");
    let said = f.said(&["ws", "merge", "side", "third", "--message", "both"]);
    assert!(said.contains("1 merge"), "says how far behind: {said}");
    assert_eq!(
        f.repo.read_file("default", "a.txt"),
        Some(lines(&[(5, "side"), (20, "third"), (35, "one")]))
    );
}

/// `--check` finds a conflict between two workspaces that are both behind.
#[test]
fn check_sees_a_conflict_between_two_that_are_behind() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.repo.maw_ok(&["ws", "create", "third"]);
    f.commit("third", "a.txt", &lines(&[(5, "third")]));
    f.main_changes("one", "b.txt", &lines(&[(35, "one")]));
    let said = f
        .repo
        .maw_fails(&["ws", "merge", "side", "third", "--check"]);
    assert!(said.contains("a.txt"), "{said}");
}

/// Uncommitted work in a workspace that is behind is never dropped: refused,
/// with the way out.
#[test]
fn uncommitted_work_in_a_workspace_that_is_behind_is_refused() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.main_changes("one", "b.txt", &lines(&[(35, "one")]));
    f.repo.modify_file("side", "a.txt", "edited\n");
    let before = f.seen();
    let said = f
        .repo
        .maw_fails(&["ws", "merge", "side", "--message", "side"]);
    assert!(said.contains("a.txt") && said.contains("commit"), "{said}");
    assert_eq!(f.seen(), before);
}

/// A clean update arrives with the workspace's own next git command, and says
/// that files changed. Other commands leave the files alone.
#[test]
fn a_clean_update_arrives_with_the_next_git_command() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.main_changes("one", "b.txt", &lines(&[(35, "one")]));
    let before = f.seen();
    f.said(&["exec", "side", "--", "true"]);
    assert_eq!(f.seen(), before);

    let said = f.said(&["exec", "side", "--", "git", "status"]);
    assert!(said.contains("b.txt"), "names what changed: {said}");
    assert_eq!(
        f.repo.read_file("side", "b.txt"),
        Some(lines(&[(35, "one")]))
    );
    assert_eq!(
        f.repo.read_file("side", "a.txt"),
        Some(lines(&[(5, "side")]))
    );
}

/// The JSON names the workspaces and paths, for tools that message people.
#[test]
fn json_reports_conflicts_of_other_workspaces() {
    let f = Fixture::new();
    f.commit("side", "a.txt", &lines(&[(5, "side")]));
    f.main_changes("one", "a.txt", &lines(&[(5, "one")]));
    // Also in a later merge that did not cause it.
    f.repo.maw_ok(&["ws", "create", "two"]);
    f.commit("two", "other.txt", "x\n");
    let out = f
        .repo
        .maw_raw(&["ws", "merge", "two", "--message", "two", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json only");
    assert_eq!(json["sibling_conflicts"], serde_json::json!(["side"]));
    let side = json["siblings"]
        .as_array()
        .expect("siblings")
        .iter()
        .find(|s| s["name"] == "side")
        .expect("side");
    assert_eq!(side["action"], "conflicted", "{side}");
    assert_eq!(side["conflict_files"], serde_json::json!(["a.txt"]));

    let out = f
        .repo
        .maw_raw(&["ws", "conflicts", "side", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json only");
    assert_eq!(json["conflict_count"], 1, "{json}");
    assert_eq!(json["conflicts"][0]["path"], "a.txt", "{json}");
    assert_eq!(json["conflicts"][0]["type"], "with_main", "{json}");
}

/// main moved without maw and without the files in the default workspace: what
/// is uncommitted there, staged or not, is never written over.
#[expect(clippy::too_many_lines, reason = "a table of edits")]
#[test]
fn absorbing_never_writes_over_uncommitted_files_of_the_target() {
    type Edit = fn(&Path);
    let edits: [(&str, Edit); 15] = [
        ("a.txt", |dir| {
            std::fs::write(dir.join("a.txt"), "local\n").expect("write");
        }),
        ("a.txt", |dir| {
            std::fs::write(dir.join("a.txt"), "local\n").expect("write");
            git_ok(dir, &["add", "a.txt"]);
        }),
        ("a.txt", |dir| {
            std::fs::write(dir.join("a.txt"), "staged\n").expect("write");
            git_ok(dir, &["add", "a.txt"]);
            std::fs::write(dir.join("a.txt"), "local\n").expect("write");
        }),
        ("new.txt", |dir| {
            std::fs::write(dir.join("new.txt"), "local\n").expect("write");
            git_ok(dir, &["add", "new.txt"]);
        }),
        ("a.txt", |dir| {
            git_ok(dir, &["rm", "-q", "a.txt"]);
        }),
        ("a.txt", |dir| {
            git_ok(dir, &["mv", "a.txt", "moved.txt"]);
        }),
        // Staged, and on disk as in HEAD: only the index has the content.
        ("new.txt", |dir| {
            std::fs::write(dir.join("new.txt"), "local\n").expect("write");
            git_ok(dir, &["add", "new.txt"]);
            std::fs::remove_file(dir.join("new.txt")).expect("remove");
        }),
        ("a.txt", |dir| {
            let old = std::fs::read(dir.join("a.txt")).expect("read");
            std::fs::write(dir.join("a.txt"), "local\n").expect("write");
            git_ok(dir, &["add", "a.txt"]);
            std::fs::write(dir.join("a.txt"), old).expect("write");
        }),
        ("a.txt", |dir| {
            git_ok(dir, &["rm", "-q", "--cached", "a.txt"]);
        }),
        ("new.txt", |dir| {
            std::fs::write(dir.join("new.txt"), "local\n").expect("write");
            git_ok(dir, &["add", "-N", "new.txt"]);
        }),
        ("new.txt", |dir| {
            std::fs::write(dir.join("new.txt"), "local\n").expect("write");
        }),
        // Edits that git was told not to look at.
        ("a.txt", |dir| {
            git_ok(dir, &["update-index", "--assume-unchanged", "a.txt"]);
            std::fs::write(dir.join("a.txt"), "local\n").expect("write");
        }),
        ("a.txt", |dir| {
            git_ok(dir, &["update-index", "--skip-worktree", "a.txt"]);
            std::fs::write(dir.join("a.txt"), "local\n").expect("write");
        }),
        // An unfinished merge of the user.
        ("a.txt", |dir| {
            let head = git_ok(dir, &["rev-parse", "HEAD"]);
            for text in ["theirs\n", "ours\n"] {
                git_ok(dir, &["checkout", "-q", "--detach", head.trim()]);
                std::fs::write(dir.join("a.txt"), text).expect("write");
                git_ok(dir, &["commit", "-qam", text.trim()]);
                git_ok(dir, &["tag", text.trim()]);
            }
            git_ok(dir, &["checkout", "-q", "--detach", head.trim()]);
            git_ok(dir, &["cherry-pick", "-n", "ours"]);
            let _ = manifold_common::git_raw(dir, &["cherry-pick", "-n", "theirs"]);
        }),
        ("new.txt/inside", |dir| {
            std::fs::create_dir(dir.join("new.txt")).expect("mkdir");
            std::fs::write(dir.join("new.txt/inside"), "local\n").expect("write");
            git_ok(dir, &["add", "new.txt"]);
        }),
    ];
    for layout in [TestRepo::new_consolidated, TestRepo::new_legacy_v2] {
        for (at, (path, edit)) in edits.iter().enumerate() {
            let repo = layout();
            let plain = lines(&[]);
            repo.seed_files(&[("a.txt", &plain), ("b.txt", &plain)]);
            repo.maw_ok(&["ws", "create", "side"]);
            let side = repo.workspace_path("side");
            let f = Fixture { repo, side };
            f.commit("side", "side.txt", "side\n");

            let root = f.repo.workspace_path("default");
            let old = git_ok(&root, &["rev-parse", "HEAD"]);
            git_ok(&root, &["checkout", "-q", "--detach"]);
            std::fs::write(root.join("a.txt"), lines(&[(5, "direct")])).expect("write");
            std::fs::write(root.join("new.txt"), "direct\n").expect("write");
            git_ok(&root, &["add", "a.txt", "new.txt"]);
            git_ok(&root, &["commit", "-qm", "direct"]);
            let direct = git_ok(&root, &["rev-parse", "HEAD"]);
            git_ok(&root, &["checkout", "-q", "--detach", old.trim()]);
            git_ok(&root, &["update-ref", "refs/heads/main", direct.trim()]);

            edit(&root);
            let look = || {
                let mut all = BTreeMap::new();
                for name in ["a.txt", "new.txt", "new.txt/inside", "moved.txt"] {
                    all.insert(name, std::fs::read(root.join(name)).ok());
                }
                (all, git_ok(&root, &["ls-files", "-s"]))
            };
            let before = (look(), f.repo.current_epoch());
            let said = f
                .repo
                .maw_fails(&["ws", "merge", "side", "--message", "side"]);
            assert!(
                said.contains(path) && said.contains("commit or stash"),
                "{at}: {said}"
            );
            assert_eq!((look(), f.repo.current_epoch()), before, "{at}");

            // Out of the way, the merge goes through.
            for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
                let _ = manifold_common::git_raw(&root, &["update-index", flag, "a.txt"]);
            }
            git_ok(&root, &["reset", "-q", "--hard"]);
            let _ = std::fs::remove_file(root.join("new.txt"));
            f.said(&["ws", "merge", "side", "--message", "side"]);
            assert_eq!(
                f.repo.read_file("default", "new.txt").as_deref(),
                Some("direct\n")
            );
            assert_eq!(
                f.repo.read_file("default", "side.txt").as_deref(),
                Some("side\n")
            );
        }
    }
}

/// An edit that the status leaves out, and a clean worktree elsewhere that
/// `GIT_WORK_TREE` names.
#[test]
fn the_absorb_looks_at_the_target_and_not_at_git_work_tree() {
    let f = Fixture::new();
    f.commit("side", "side.txt", "side\n");
    let root = f.repo.workspace_path("default");
    let old = git_ok(&root, &["rev-parse", "HEAD"]);
    git_ok(&root, &["checkout", "-q", "--detach"]);
    std::fs::write(root.join("a.txt"), lines(&[(5, "direct")])).expect("write");
    git_ok(&root, &["commit", "-qam", "direct"]);
    let direct = git_ok(&root, &["rev-parse", "HEAD"]);
    git_ok(&root, &["checkout", "-q", "--detach", old.trim()]);
    git_ok(&root, &["update-ref", "refs/heads/main", direct.trim()]);
    git_ok(&root, &["update-index", "--assume-unchanged", "a.txt"]);
    std::fs::write(root.join("a.txt"), "local\n").expect("write");

    let clean = tempfile::tempdir().expect("tempdir");
    std::fs::write(clean.path().join("a.txt"), lines(&[])).expect("write");
    let out = std::process::Command::new(manifold_common::maw_bin())
        .args([
            "ws",
            "merge",
            "side",
            "--into",
            "default",
            "--message",
            "side",
        ])
        .current_dir(&root)
        .env("GIT_WORK_TREE", clean.path())
        .output()
        .expect("run maw");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("a.txt"), "{said}");
    assert_eq!(
        f.repo.read_file("default", "a.txt").as_deref(),
        Some("local\n")
    );
}

/// Git tells its hooks by variables which repository, worktree and index they
/// are in. maw that is run there works on the repository of its directory.
#[test]
fn variables_of_git_do_not_redirect_maw() {
    let maw = |f: &Fixture, variables: &[(&str, PathBuf)], args: &[&str]| {
        std::process::Command::new(manifold_common::maw_bin())
            .args(args)
            .current_dir(f.repo.workspace_path("default"))
            .envs(variables.iter().cloned())
            .output()
            .expect("run maw")
    };
    for only in 0..6 {
        let f = Fixture::new();
        f.commit("side", "b.txt", &lines(&[(5, "side")]));
        f.repo.maw_ok(&["ws", "create", "one"]);
        f.commit("one", "a.txt", &lines(&[(5, "one")]));
        let git_dir = git_ok(&f.side, &["rev-parse", "--absolute-git-dir"]);
        let git_dir = PathBuf::from(git_dir.trim());
        let other = tempfile::tempdir().expect("tempdir");
        let all = [
            ("GIT_DIR", git_dir.clone()),
            ("GIT_INDEX_FILE", git_dir.join("index")),
            ("GIT_WORK_TREE", f.side.clone()),
            ("GIT_PREFIX", PathBuf::from("")),
            ("GIT_OBJECT_DIRECTORY", other.path().to_path_buf()),
        ];
        // Each alone, then all of them.
        let variables = all.get(only..=only).unwrap_or(&all);
        let before = f.seen();
        let args = [
            "ws",
            "merge",
            "one",
            "--into",
            "default",
            "--message",
            "one",
        ];
        let out = maw(&f, variables, &args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{variables:?}: {said}");
        assert_eq!(f.seen(), before, "{variables:?}");
        assert_eq!(
            f.repo.read_file("default", "a.txt"),
            Some(lines(&[(5, "one")]))
        );
        assert_eq!(std::fs::read_dir(other.path()).expect("list").count(), 0);
        f.repo.git(&["fsck", "--connectivity-only"]);

        // The exit code and the output come through.
        let out = maw(
            &f,
            variables,
            &["exec", "side", "--", "sh", "-c", "echo out; exit 7"],
        );
        assert_eq!(out.status.code(), Some(7), "{variables:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "out\n",
            "{variables:?}"
        );
    }
}

/// The same from a hook that git runs for a commit in another workspace.
#[cfg(unix)]
#[test]
fn a_merge_from_a_git_hook_leaves_the_committing_workspace_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new();
    f.repo.maw_ok(&["ws", "create", "one"]);
    f.commit("one", "a.txt", &lines(&[(5, "one")]));
    let hooks = git_ok(&f.side, &["rev-parse", "--git-path", "hooks"]);
    let hook = f.side.join(hooks.trim()).join("post-commit");
    std::fs::create_dir_all(hook.parent().expect("parent")).expect("mkdir");
    let script = format!(
        "#!/bin/sh\ncd '{}' && '{}' ws merge one --into default --message one >&2\n",
        f.repo.workspace_path("default").display(),
        manifold_common::maw_bin().display()
    );
    std::fs::write(&hook, script).expect("write");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    f.commit("side", "b.txt", &lines(&[(5, "side")]));
    std::fs::remove_file(&hook).expect("remove");
    assert_eq!(
        f.repo.read_file("default", "a.txt"),
        Some(lines(&[(5, "one")]))
    );
    assert_eq!(git_ok(&f.side, &["status", "--porcelain"]), "");
}

/// A workspace of an old maw has no recorded base. maw cannot tell what is its
/// own work, so it must not guess.
#[test]
fn a_workspace_without_a_recorded_base_never_undoes_main() {
    let f = Fixture::new();
    f.commit("side", "b.txt", &lines(&[(5, "side")]));
    let main = lines(&[(5, "one")]);
    f.main_changes("one", "a.txt", &main);
    git_ok(
        f.repo.root(),
        &["update-ref", "-d", "refs/manifold/epoch/ws/side"],
    );
    let _ = f
        .repo
        .maw_raw(&["ws", "merge", "side", "--message", "side"]);
    assert_eq!(f.repo.read_file("default", "a.txt"), Some(main));
}

/// `SplitMix64`: a fixed stream per seed.
struct Rng(u64);

impl Rng {
    const fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

/// One random commit in a workspace. Edits stay on lines of their own, so that
/// git and maw agree on what conflicts.
fn random_commit(dir: &Path, name: &str, rng: &mut Rng) {
    const FILES: [&str; 4] = ["a.txt", "b.txt", "d/c.txt", "d/new.txt"];
    let pick = |rng: &mut Rng| FILES[usize::try_from(rng.below(4)).expect("small")];
    let file = pick(rng);
    let path = dir.join(file);
    let to = dir.join(pick(rng));
    std::fs::create_dir_all(dir.join("d")).expect("mkdir");
    match rng.below(8) {
        0 if path.exists() => std::fs::remove_file(&path).expect("delete"),
        1 if path.exists() && !to.exists() => std::fs::rename(&path, &to).expect("rename"),
        _ => {
            let old = std::fs::read_to_string(&path).unwrap_or_else(|_| lines(&[]));
            let at = usize::try_from(rng.below(8)).expect("small") * 5 + 2;
            let tag = format!("{name} {}", rng.below(1000));
            let new: Vec<&str> = old
                .lines()
                .enumerate()
                .map(|(i, line)| if i + 1 == at { tag.as_str() } else { line })
                .collect();
            std::fs::write(&path, new.join("\n") + "\n").expect("write");
        }
    }
    git_ok(dir, &["add", "-A"]);
    git_ok(dir, &["commit", "-q", "--allow-empty", "-m", name]);
}

/// Random work in several workspaces that merge in any order, always from
/// behind. `--check` and the merge agree; a merge changes no other workspace;
/// and where git merges the two commits cleanly and nothing looks like a rename,
/// main has exactly git's result.
#[expect(clippy::too_many_lines, reason = "one history, judged after each step")]
#[test]
fn random_merges_from_behind_agree_with_check_and_with_git() {
    let env = |var: &str, default: u64| {
        std::env::var(var)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let first = env("BEHIND_FIRST_SEED", 0);
    let (mut landed, mut refused, mut compared) = (0, 0, 0);
    for seed in first..first + env("BEHIND_SEEDS", 6) {
        let mut rng = Rng(seed);
        let repo = TestRepo::new();
        let plain = lines(&[]);
        repo.seed_files(&[("a.txt", &plain), ("b.txt", &plain), ("d/c.txt", &plain)]);
        let names = ["w0", "w1", "w2"];
        for name in names {
            repo.maw_ok(&["ws", "create", "--persistent", name]);
        }
        let mut f = Fixture {
            side: repo.workspace_path("w0"),
            repo,
        };
        for step in 0..14 {
            let who = usize::try_from(rng.below(3)).expect("small");
            let name = names[who];
            let dir = f.repo.workspace_path(name);
            if rng.below(5) < 3 {
                random_commit(&dir, name, &mut rng);
                continue;
            }
            let at = format!("seed {seed}, step {step}, {name}");
            let others: Vec<PathBuf> = (0..3)
                .filter(|i| *i != who)
                .map(|i| f.repo.workspace_path(names[i]))
                .collect();
            let see = |f: &mut Fixture| -> Vec<Seen> {
                others
                    .iter()
                    .map(|dir| {
                        f.side.clone_from(dir);
                        f.seen()
                    })
                    .collect()
            };
            let before = see(&mut f);
            let main = f.repo.current_epoch();
            let head = git_ok(&dir, &["rev-parse", "HEAD"]).trim().to_owned();
            let base = git_ok(&dir, &["merge-base", &main, &head]);
            let history = |to: &str, filter: &str| {
                let range = format!("{}..{to}", base.trim());
                let args = [
                    "log",
                    "--format=%h %p %s",
                    "--name-status",
                    "-M",
                    filter,
                    &range,
                ];
                git_ok(&dir, &args)
            };
            // maw looks for renames in every commit, git only between the two
            // ends, where a deleted file and a similar new one look like one.
            // If either finds any, both can be right and differ.
            let renamed = [&main, &head].iter().any(|to| {
                let args = [
                    "diff",
                    "-M",
                    "--diff-filter=R",
                    "--name-only",
                    base.trim(),
                    *to,
                ];
                !history(to, "--diff-filter=R").is_empty() || !git_ok(&dir, &args).is_empty()
            });
            let out = manifold_common::git_raw(&dir, &["merge-tree", "--write-tree", &main, &head]);
            let git = (out.status.success() && !renamed)
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned());

            let check = f.repo.maw_raw(&["ws", "merge", name, "--check"]);
            let merge = f.repo.maw_raw(&["ws", "merge", name, "--message", name]);
            let said = String::from_utf8_lossy(&merge.stderr);
            let nothing = said.contains("Nothing to merge");
            assert!(
                check.status.success() == merge.status.success() || nothing,
                "{at}: --check {}, merge: {said}",
                check.status.success()
            );
            assert_eq!(see(&mut f), before, "{at}");
            let after = f.repo.current_epoch();
            if merge.status.success() {
                landed += 1;
                if let Some(tree) = git {
                    compared += 1;
                    let got = git_ok(&dir, &["rev-parse", &format!("{after}^{{tree}}")]);
                    let diff = git_ok(&dir, &["diff", "--stat", "-p", &tree, got.trim()]);
                    assert_eq!(
                        got.trim(),
                        tree,
                        "{at}: main is not what git makes of it. git -> maw:\n{diff}\nmain:\n{}\n{name}:\n{}",
                        history(&main, "--full-history"),
                        history(&head, "--full-history")
                    );
                }
            } else {
                refused += 1;
                assert!(git.is_none() || nothing, "{at}: git merges it: {said}");
                assert_eq!(after, main, "{at}: refused, but main moved");
                // Settle it, so that the next steps are not stuck.
                let _ = f.repo.maw_raw(&["ws", "sync", name]);
                let _ = f.repo.maw_raw(&["ws", "resolve", name, "--keep", name]);
                git_ok(&dir, &["add", "-A"]);
                git_ok(&dir, &["commit", "-q", "--allow-empty", "-m", "settled"]);
            }
        }
    }
    eprintln!("{landed} merged, {refused} refused, {compared} compared with git");
    assert!(landed > 0 && compared > 0, "{landed} {compared}");
}
