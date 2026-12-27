//! bn-2rwzt: whatever makes a workspace go away, or move on from the commit it
//! was at, that commit stays on a ref; and a merge says which commits of a
//! source it does not bring.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};
use std::path::PathBuf;

struct Fixture {
    repo: TestRepo,
    root: PathBuf,
}

impl Fixture {
    fn new(layout: Layout) -> Self {
        let repo = TestRepo::with_layout(layout);
        repo.seed_files(&[("a.txt", "a\n")]);
        let root = repo.workspace_path("default");
        git_ok(&root, &["switch", "-q", "main"]);
        Self { repo, root }
    }

    fn git(&self, args: &[&str]) -> String {
        git_ok(&self.root, args).trim().to_owned()
    }

    fn maw(&self, args: &[&str]) -> String {
        let out = self.repo.maw_raw(args);
        let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        assert!(out.status.success(), "maw {args:?}: {said}");
        said
    }

    fn commit(&self, ws: &str, file: &str) -> String {
        self.repo.add_file(ws, file, file);
        self.repo.git_in_workspace(ws, &["add", "-A"]);
        self.repo.git_in_workspace(ws, &["commit", "-qm", file]);
        self.head(ws)
    }

    fn head(&self, ws: &str) -> String {
        let path = self.repo.workspace_path(ws);
        git_ok(&path, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// A workspace with a commit.
    fn workspace(&self, name: &str) -> String {
        self.maw(&["ws", "create", name, "--from", "main"]);
        self.commit(name, &format!("{name}.txt"))
    }

    /// A commit that no ref has.
    fn stray(&self) -> String {
        self.git(&["checkout", "-q", "--detach"]);
        std::fs::write(self.root.join("own.txt"), "own.txt").expect("write");
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "own work"]);
        let commit = self.git(&["rev-parse", "HEAD"]);
        self.git(&["switch", "-q", "main"]);
        commit
    }

    /// The recovery refs that have it. A worktree or a reflog does not count.
    fn pins(&self, commit: &str) -> Vec<String> {
        let refs = self.git(&["for-each-ref", "--contains", commit, "--format=%(refname)"]);
        let on_branch = refs.lines().any(|r| r.starts_with("refs/heads/"));
        assert!(!on_branch, "{refs}");
        refs.lines()
            .filter(|r| r.starts_with("refs/manifold/recovery/"))
            .map(ToOwned::to_owned)
            .collect()
    }

    fn remove_directory(&self, ws: &str) {
        std::fs::remove_dir_all(self.repo.workspace_path(ws)).expect("remove");
    }
}

/// Every way to get rid of a workspace.
#[test]
fn a_workspace_does_not_take_its_last_commit_with_it() {
    type Remove = fn(&Fixture) -> String;
    let ways: [(&str, Remove); 9] = [
        ("deleted by hand, then destroy --force", |f| {
            f.remove_directory("w");
            f.maw(&["ws", "destroy", "w", "--force"])
        }),
        ("deleted by hand, then created again", |f| {
            f.remove_directory("w");
            f.maw(&["ws", "create", "w", "--from", "main"])
        }),
        ("deleted by hand, then another is created", |f| {
            f.remove_directory("w");
            f.maw(&["ws", "create", "other", "--from", "main"])
        }),
        ("deleted by hand, then another is destroyed", |f| {
            f.workspace("other");
            f.remove_directory("w");
            f.maw(&["ws", "destroy", "other", "--force"])
        }),
        ("commits that undo each other, destroy", |f| {
            f.repo
                .git_in_workspace("w", &["revert", "--no-edit", "HEAD"]);
            f.maw(&["ws", "destroy", "w"])
        }),
        ("commits that undo each other, prune", |f| {
            f.repo
                .git_in_workspace("w", &["revert", "--no-edit", "HEAD"]);
            f.maw(&["ws", "prune", "--empty", "--force"])
        }),
        ("commits that undo each other, merge", |f| {
            f.repo
                .git_in_workspace("w", &["revert", "--no-edit", "HEAD"]);
            f.maw(&["ws", "merge", "w", "--destroy", "--message", "w"])
        }),
        ("destroy --force", |f| {
            f.maw(&["ws", "destroy", "w", "--force"])
        }),
        ("merge --destroy", |f| {
            f.maw(&["ws", "merge", "w", "--destroy", "--message", "w"])
        }),
    ];
    for layout in Layout::ALL {
        for (what, remove) in &ways {
            let what = format!("{what}, {}", layout.label());
            let f = Fixture::new(layout);
            let commit = f.workspace("w");
            let said = remove(&f);
            let pins = f.pins(&commit);
            assert_eq!(pins.len(), 1, "{what}: {pins:?}\n{said}");
            assert!(pins[0].starts_with("refs/manifold/recovery/w/"), "{pins:?}");
            if what.contains("by hand") {
                let note = "maw ws recover w";
                assert!(said.contains(note), "{what}: {said}");
                f.maw(&["ws", "recover", "w", "--to", "again"]);
                assert!(f.repo.workspace_path("again").join("w.txt").exists());
            }
        }
    }
}

/// A commit that main does not have, as the start of a workspace: it stays,
/// wherever the workspace goes from there.
#[test]
fn the_commit_a_workspace_starts_from_stays() {
    let ways: [(&str, &[&str]); 7] = [
        (
            "merge",
            &["ws", "merge", "w", "--destroy", "--message", "w"],
        ),
        ("destroy", &["ws", "destroy", "w"]),
        ("destroy --force", &["ws", "destroy", "w", "--force"]),
        ("prune", &["ws", "prune", "--empty", "--force"]),
        ("sync", &["ws", "sync", "w"]),
        ("exec", &["exec", "w", "--", "git", "status"]),
        ("advance", &["ws", "advance", "w"]),
    ];
    for layout in Layout::ALL {
        for (what, command) in ways {
            let what = format!("{what}, {}", layout.label());
            let f = Fixture::new(layout);
            let stray = f.stray();
            let mut create = vec!["ws", "create", "w", "--from", &stray];
            if what.starts_with("advance") {
                create.push("--persistent");
            }
            let said = f.maw(&create);
            assert!(said.contains("own work"), "{what}: {said}");
            let moves = ["sync", "exec", "advance"]
                .iter()
                .any(|m| what.starts_with(m));
            if moves {
                f.commit("w", "w.txt");
                f.workspace("other");
                f.maw(&["ws", "merge", "other", "--destroy", "--message", "other"]);
            }
            let said = f.maw(command);
            // Moving a workspace also keeps the commits it had (bn-ohrj3).
            let pins = if moves { 2 } else { 1 };
            assert_eq!(f.pins(&stray).len(), pins, "{what}: {said}");
            if f.repo.workspace_path("w").exists() {
                continue;
            }
            f.maw(&["ws", "recover", "w", "--to", "again"]);
            let own = f.repo.workspace_path("again").join("own.txt");
            assert!(own.exists(), "{what}");
        }
    }
}

/// The note, in every form of the merge; and what it says to do works.
#[test]
fn a_merge_names_the_commits_it_does_not_bring() {
    for layout in Layout::ALL {
        for own in [false, true] {
            let f = Fixture::new(layout);
            let stray = f.stray();
            f.maw(&["ws", "create", "w", "--from", &stray]);
            if own {
                f.commit("w", "w.txt");
            }
            let merge = ["ws", "merge", "w", "--message", "w"];
            for more in [&["--check"][..], &["--check", "--format", "json"]] {
                let said = f.maw(&[&merge, more].concat());
                assert!(said.contains("own work"), "{more:?}: {said}");
            }
            let out = f
                .repo
                .maw_raw(&[&merge[..], &["--format", "json"]].concat());
            let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
            let warnings = json["warnings"].to_string();
            assert!(warnings.contains("own work"), "{json}");
            assert!(!f.root.join("own.txt").exists());
            assert_eq!(f.root.join("w.txt").exists(), own);

            // Without a change of its own it is an error, and says so too.
            let merged = || {
                let out = f.repo.maw_raw(&merge);
                String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
            };
            let said = merged();
            let advice = said
                .lines()
                .find_map(|l| l.split_once("as well: "))
                .expect("advice")
                .1;
            let out = std::process::Command::new("sh")
                .args(["-c", advice])
                .env("GIT_EDITOR", "true")
                .output()
                .expect("sh");
            assert!(out.status.success(), "{advice}: {out:?}");
            assert!(f.root.join("own.txt").exists());
            assert!(!merged().contains("own work"), "main has them now");
        }
    }
}

/// Main has the change under another id, or the workspace starts from a commit
/// of main: nothing to say.
#[test]
fn a_merge_does_not_name_what_main_has() {
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        let stray = f.stray();
        f.workspace("other");
        f.maw(&["ws", "merge", "other", "--destroy", "--message", "other"]);
        f.git(&["cherry-pick", &stray]);
        let said = f.maw(&["ws", "create", "w", "--from", &stray]);
        assert!(!said.contains("does not have"), "{said}");
        f.commit("w", "w.txt");
        let said = f.maw(&["ws", "merge", "w", "--destroy", "--message", "w"]);
        assert!(!said.contains("does not have"), "{said}");

        let said = f.maw(&["ws", "create", "v", "--from", "main~1"]);
        assert!(!said.contains("does not have"), "{said}");
        let base = f.head("v");
        f.maw(&["ws", "destroy", "v"]);
        let pins = f.git(&["for-each-ref", "refs/manifold/recovery/v/"]);
        assert_eq!(pins, "", "{base} is on main");
    }
}

/// The record of a workspace that does not say what its last commit is.
#[test]
fn a_workspace_whose_last_commit_is_unknown_is_not_forgotten() {
    for layout in Layout::ALL {
        for (what, damaged) in [
            ("no commit in HEAD", &["HEAD"][..]),
            ("no HEAD", &["HEAD"]),
            ("neither HEAD nor gitdir", &["HEAD", "gitdir"]),
            ("no HEAD, and locked", &["HEAD"]),
        ] {
            let what = format!("{what}, {}", layout.label());
            let f = Fixture::new(layout);
            let commit = f.workspace("w");
            let record = git_ok(
                &f.repo.workspace_path("w"),
                &["rev-parse", "--absolute-git-dir"],
            );
            let record = PathBuf::from(record.trim());
            let before: Vec<_> = damaged
                .iter()
                .map(|name| {
                    (
                        record.join(name),
                        std::fs::read(record.join(name)).expect("read"),
                    )
                })
                .collect();
            for (path, _) in &before {
                std::fs::remove_file(path).expect("remove");
                if what.starts_with("no commit") {
                    std::fs::write(path, "garbage\n").expect("write");
                }
            }
            if what.contains("locked") {
                std::fs::write(record.join("locked"), "initializing\n").expect("write");
            }
            f.remove_directory("w");

            f.maw(&["ws", "create", "other", "--from", "main"]);
            f.maw(&["ws", "destroy", "other"]);
            for command in [
                &["ws", "destroy", "w", "--force"][..],
                &["ws", "create", "w", "--from", "main"],
            ] {
                let out = f.repo.maw_raw(command);
                let said = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(!out.status.success(), "{what} {command:?}: {said}");
                assert!(
                    said.contains("its record stays"),
                    "{what} {command:?}: {said}"
                );
            }
            f.maw(&["gc"]);
            assert!(record.join("commondir").exists(), "{what}");

            for (path, content) in &before {
                std::fs::write(path, content).expect("write");
            }
            f.maw(&["ws", "destroy", "w", "--force"]);
            assert_eq!(f.pins(&commit).len(), 1, "{what}");
        }
    }
}

/// Git has forgotten the workspace, because its directory was gone, and only a
/// ref of maw still has its commit.
#[test]
fn the_commit_in_the_state_ref_stays_if_git_has_no_record() {
    for layout in Layout::ALL {
        for command in [
            &["ws", "destroy", "w", "--force"][..],
            &["ws", "create", "w", "--from", "main"],
            &["gc"],
        ] {
            let f = Fixture::new(layout);
            let commit = f.workspace("w");
            let check = ["ws", "merge", "w", "--check", "--message", "w"];
            f.maw(&check);
            let state = f.git(&["rev-parse", "refs/manifold/ws/w"]);
            assert_eq!(state, commit, "the check has recorded it");
            f.remove_directory("w");
            git_ok(f.repo.root(), &["worktree", "prune"]);

            let said = f.maw(command);
            let what = format!("{command:?}, {}", layout.label());
            let kept = f.pins(&commit);
            assert_eq!(kept.len(), 1, "{what}: {said}");
            assert!(said.contains("maw ws recover w"), "{what}: {said}");
        }
    }
}

/// `maw ws recover --gc` removes old snapshots, but none with commits that
/// nothing else has.
#[test]
fn cleaning_up_snapshots_leaves_the_commit_a_workspace_started_from() {
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        let stray = f.stray();
        f.maw(&["ws", "create", "w", "--from", &stray]);
        f.commit("w", "w.txt");
        f.workspace("other");
        f.maw(&["ws", "merge", "other", "--destroy", "--message", "other"]);
        f.maw(&["ws", "sync", "w"]);
        f.repo.add_file("w", "edit.txt", "edit");
        f.maw(&["ws", "destroy", "w", "--force"]);
        let said = f.maw(&["ws", "recover", "--gc"]);
        assert_eq!(f.pins(&stray).len(), 1, "{said}");
        let doctor = f.repo.maw_raw(&["doctor"]);
        let doctor = String::from_utf8_lossy(&doctor.stdout).into_owned();
        assert!(!doctor.contains("dangling recovery snapshot"), "{doctor}");
    }
}
