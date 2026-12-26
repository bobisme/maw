//! bn-1ltm7: commits made in the default workspace while it is not on its
//! branch (HEAD detached, or on another branch) are never left on no ref, and
//! the files of such a workspace never turn into uncommitted changes.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};
use std::path::PathBuf;

const BASE: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";

struct Fixture {
    repo: TestRepo,
    root: PathBuf,
}

impl Fixture {
    /// `side` and `other` have a commit each; the default workspace is on main.
    fn new(layout: Layout) -> Self {
        let repo = TestRepo::with_layout(layout);
        repo.seed_files(&[("a.txt", BASE), ("z.txt", "base\n")]);
        let root = repo.workspace_path("default");
        let f = Self { repo, root };
        f.git(&["switch", "-q", "main"]);
        for ws in ["side", "other"] {
            f.repo.maw_ok(&["ws", "create", ws, "--from", "main"]);
            f.repo.add_file(ws, &format!("{ws}.txt"), ws);
            f.repo.git_in_workspace(ws, &["add", "-A"]);
            f.repo.git_in_workspace(ws, &["commit", "-qm", ws]);
        }
        f
    }

    fn git(&self, args: &[&str]) -> String {
        git_ok(&self.root, args).trim().to_owned()
    }

    /// A commit in the default workspace, wherever its HEAD is.
    fn own_commit(&self) -> String {
        let own = BASE.replace("3\n", "own\n");
        std::fs::write(self.root.join("a.txt"), own).expect("write");
        std::fs::write(self.root.join("own.txt"), "own\n").expect("write");
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "own work"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn merge(&self, ws: &str, more: &[&str]) -> (bool, String) {
        let args = ["ws", "merge", ws, "--into", "default", "--message", ws];
        self.maw(&[&args, more].concat())
    }

    fn maw(&self, args: &[&str]) -> (bool, String) {
        let out = self.repo.maw_raw(args);
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    }

    /// Refs, HEAD, index and files.
    fn state(&self) -> [String; 5] {
        [
            self.git(&["for-each-ref"]),
            self.git(&["reflog", "HEAD"]),
            self.git(&["ls-files", "-s"]),
            self.git(&["status", "--porcelain"]),
            std::fs::read_to_string(self.root.join("a.txt")).expect("read"),
        ]
    }

    fn refs_with(&self, commit: &str) -> String {
        self.git(&["for-each-ref", "--contains", commit, "--format=%(refname)"])
    }
}

/// Run what a message says to run, as somebody who pastes it into a shell.
fn follow_advice(said: &str) {
    let commands = said.lines().filter_map(|line| line.split_once("git -C "));
    let mut found = 0;
    for (_, command) in commands {
        let command = format!("git -C {command}");
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let out = std::process::Command::new("sh")
            .args(["-c", &command])
            .current_dir(elsewhere.path())
            .output()
            .expect("run sh");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{command}: {err}");
        let left = std::fs::read_dir(elsewhere.path()).expect("list").count();
        assert_eq!(left, 0, "{command} ran something else");
        found += 1;
    }
    assert!(found > 0, "no advice: {said}");
}

#[test]
fn a_merge_refuses_until_the_commits_of_the_target_are_on_its_branch() {
    type Setup = fn(&Fixture);
    let states: [(&str, Setup); 6] = [
        ("detached, ahead", |f| {
            f.git(&["checkout", "-q", "--detach"]);
            f.own_commit();
        }),
        ("detached, and main has moved with maw", |f| {
            f.git(&["checkout", "-q", "--detach"]);
            let own = f.own_commit();
            f.git(&["checkout", "-q", "main"]);
            assert!(f.merge("other", &[]).0);
            f.git(&["checkout", "-q", "--detach", &own]);
        }),
        ("detached, and main has moved without maw", |f| {
            f.git(&["checkout", "-q", "--detach"]);
            let own = f.own_commit();
            f.git(&["checkout", "-q", "main"]);
            std::fs::write(f.root.join("direct.txt"), "direct\n").expect("write");
            f.git(&["add", "-A"]);
            f.git(&["commit", "-qm", "direct"]);
            f.git(&["checkout", "-q", "--detach", &own]);
        }),
        ("on another branch", |f| {
            f.git(&["checkout", "-q", "-b", "feature"]);
            f.own_commit();
        }),
        ("on a branch whose name is a shell command", |f| {
            f.git(&[
                "checkout",
                "-q",
                "-b",
                "it's;touch${IFS}ran;$(touch${IFS}ran)",
            ]);
            f.own_commit();
        }),
        ("detached, with an uncommitted edit", |f| {
            f.git(&["checkout", "-q", "--detach"]);
            f.own_commit();
            std::fs::write(f.root.join("z.txt"), "edited\n").expect("write");
        }),
    ];
    for layout in Layout::ALL {
        for (what, setup) in &states {
            let what = format!("{what}, {}", layout.label());
            let f = Fixture::new(layout);
            setup(&f);
            let own = f.git(&["rev-parse", "HEAD"]);
            let edits = f.git(&["status", "--porcelain"]);
            let before = f.state();

            let mut said = String::new();
            for more in [
                &["--check"][..],
                &["--plan"],
                &["--dry-run"],
                &["--force"],
                &["--format", "json"],
                &[],
            ] {
                let (ok, text) = f.merge("side", more);
                assert!(!ok, "{what} {more:?}: {text}");
                assert!(text.contains("own work"), "{what} {more:?}: {text}");
                assert_eq!(f.state(), before, "{what} {more:?}");
                said = text;
            }
            let (_, doctor) = f.maw(&["doctor"]);
            assert!(doctor.contains("own work"), "{what}: {doctor}");
            assert!(!doctor.contains("symbolic-ref"), "{what}: {doctor}");

            follow_advice(&said);
            let (ok, text) = f.merge("side", &[]);
            assert!(ok, "{what}: {text}");
            assert!(f.refs_with(&own).contains("refs/heads/main"), "{what}");
            assert_eq!(f.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
            assert_eq!(f.git(&["show", "main:own.txt"]), "own", "{what}");
            assert_eq!(f.git(&["show", "main:side.txt"]), "side", "{what}");
            assert_eq!(f.git(&["status", "--porcelain"]), edits, "{what}");
        }
    }
}

/// `maw epoch sync` records that the default workspace is at main, but does not
/// touch its files. They were then taken for edits that undo what main changed.
#[test]
fn a_target_that_is_behind_its_branch_gets_what_main_changed() {
    for layout in Layout::ALL {
        for place in [
            &["checkout", "-q", "--detach"][..],
            &["checkout", "-q", "-b", "old"],
        ] {
            let f = Fixture::new(layout);
            f.git(place);
            std::fs::write(f.root.join("z.txt"), "edited\n").expect("write");
            let direct = tempfile::tempdir().expect("tempdir");
            let direct = direct.path().join("main");
            let at = direct.to_str().expect("utf-8");
            f.git(&["worktree", "add", "-q", at, "main"]);
            std::fs::write(direct.join("a.txt"), BASE.replace("7\n", "main\n")).expect("write");
            git_ok(&direct, &["commit", "-qam", "direct"]);
            f.git(&["worktree", "remove", "--force", at]);
            f.repo.maw_ok(&["epoch", "sync"]);

            let (ok, said) = f.merge("side", &[]);
            assert!(ok, "{} {place:?}: {said}", layout.label());
            let status = f.git(&["status", "--porcelain"]);
            assert_eq!(status, "M z.txt", "{} {place:?}", layout.label());
            assert_eq!(
                f.repo.read_file("default", "a.txt"),
                Some(BASE.replace("7\n", "main\n"))
            );
            assert_eq!(
                f.repo.read_file("default", "z.txt").as_deref(),
                Some("edited\n")
            );
        }
    }
}

/// A commit made after the merge has looked: here by its validation command.
#[test]
fn a_commit_made_during_the_merge_is_pinned() {
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        f.git(&["checkout", "-q", "--detach"]);
        let config = f.repo.manifold_dir().join("config.toml");
        let before = std::fs::read_to_string(&config).unwrap_or_default();
        let command = format!(
            "cd '{}' && echo late > late.txt && git add late.txt && git commit -qm late",
            f.root.display()
        );
        std::fs::write(
            &config,
            format!("{before}\n[merge.validation]\ncommand = \"{command}\"\n"),
        )
        .expect("write");

        let (ok, said) = f.merge("side", &[]);
        assert!(ok, "{}: {said}", layout.label());
        let late = f.git(&["log", "--format=%H", "-1", "--reflog", "--grep=^late$"]);
        let refs = f.refs_with(&late);
        assert!(refs.contains("refs/manifold/recovery/default/"), "{refs}");
        assert!(said.contains("WARNING") && said.contains(&late), "{said}");
        assert_eq!(
            f.repo.read_file("default", "late.txt").as_deref(),
            Some("late\n")
        );
        assert_eq!(f.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(f.git(&["show", "main:side.txt"]), "side");
    }
}

#[test]
fn a_rebase_in_the_target_is_left_alone() {
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        std::fs::write(f.root.join("own.txt"), "own\n").expect("write");
        f.git(&["add", "-A"]);
        f.git(&["commit", "-qm", "own work"]);
        // Stops before anything is rewritten: HEAD is a commit of main.
        let stop = "GIT_SEQUENCE_EDITOR='sed -i 1ibreak' git rebase -q -i HEAD~1";
        f.git(&["-c", &format!("alias.stop=!{stop}"), "stop"]);
        let before = f.state();
        let (ok, said) = f.merge("side", &[]);
        assert!(!ok && said.contains("rebase"), "{said}");
        assert_eq!(f.state(), before);

        f.git(&["rebase", "--continue"]);
        let (ok, said) = f.merge("side", &[]);
        assert!(ok, "{said}");
        assert_eq!(f.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn undo_refuses_unless_the_target_is_on_its_branch() {
    for layout in Layout::ALL {
        for own in [false, true] {
            let f = Fixture::new(layout);
            assert!(f.merge("side", &[]).0);
            f.git(&["checkout", "-q", "--detach"]);
            if own {
                f.own_commit();
            }
            let before = f.state();
            let (ok, said) = f.maw(&["undo"]);
            assert!(!ok, "{said}");
            assert_eq!(said.contains("own work"), own, "{said}");
            assert_eq!(f.state(), before);
            if own {
                continue;
            }
            follow_advice(&said);
            f.repo.maw_ok(&["undo"]);
            assert!(!f.root.join("side.txt").exists());
            assert_eq!(f.git(&["status", "--porcelain"]), "");
        }
    }
}

/// Both put the default workspace on main, in the old layout.
#[test]
fn init_and_migrate_refuse_to_drop_commits() {
    for command in [
        &["init", "--legacy-ws"][..],
        &["migrate"],
        &["migrate", "--allow-dirty"],
    ] {
        let f = Fixture::new(Layout::LegacyV2);
        f.git(&["checkout", "-q", "--detach"]);
        let own = f.own_commit();
        let (ok, said) = f.maw(command);
        assert!(!ok && said.contains("own work"), "{command:?}: {said}");
        assert_eq!(f.git(&["rev-parse", "HEAD"]), own, "{command:?}");
        follow_advice(&said);
        f.repo.maw_ok(command);
        let main = git_ok(f.repo.root(), &["show", "main:own.txt"]);
        assert_eq!(main, "own\n", "{command:?}");
    }
}

#[test]
fn promoting_a_quarantine_refuses_to_drop_commits() {
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        let config = f.repo.manifold_dir().join("config.toml");
        let before = std::fs::read_to_string(&config).unwrap_or_default();
        let validation = "command = \"test ! -f side.txt\"\non_failure = \"quarantine\"\n";
        std::fs::write(
            &config,
            format!("{before}\n[merge.validation]\n{validation}"),
        )
        .expect("write");
        let _ = f.merge("side", &[]);
        let quarantines = f.repo.manifold_dir().join("quarantine");
        let id = std::fs::read_dir(quarantines)
            .expect("list")
            .find_map(|e| e.expect("entry").file_name().into_string().ok())
            .expect("a quarantine");
        std::fs::write(&config, before).expect("write");

        f.git(&["checkout", "-q", "--detach"]);
        f.own_commit();
        let before = f.state();
        let (ok, said) = f.maw(&["merge", "promote", &id]);
        assert!(!ok && said.contains("own work"), "{said}");
        assert_eq!(f.state(), before);

        f.git(&["checkout", "-q", "main"]);
        f.repo.maw_ok(&["merge", "promote", &id]);
        assert_eq!(
            f.repo.read_file("default", "side.txt").as_deref(),
            Some("side")
        );
    }
}

/// A migration that stops after it has moved the other workspaces, because its
/// git cannot check out the root.
#[cfg(unix)]
fn interrupted_migration() -> Fixture {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new(Layout::LegacyV2);
    f.git(&["checkout", "-q", "--detach"]);
    let bin = tempfile::tempdir().expect("tempdir");
    let path = std::env::var("PATH").expect("PATH");
    let shim = bin.path().join("git");
    let script = format!(
        "#!/bin/sh\ncase \"$1 $2\" in 'checkout -f'|'read-tree -m') exit 1;; esac\n\
         PATH='{path}' exec git \"$@\"\n"
    );
    std::fs::write(&shim, script).expect("write");
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = std::process::Command::new(manifold_common::maw_bin())
        .arg("migrate")
        .current_dir(f.repo.root())
        .env("PATH", format!("{}:{path}", bin.path().display()))
        .output()
        .expect("run maw");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && said.contains("could not materialize"),
        "{said}"
    );
    f
}

/// `ws/default` can be used while a migration is interrupted. What is done there
/// then is on a ref before it is removed.
#[cfg(unix)]
#[test]
fn a_resumed_migration_keeps_what_was_done_in_between() {
    for (commit, edit) in [(true, false), (false, true), (true, true), (false, false)] {
        let f = interrupted_migration();
        let late = if commit {
            f.own_commit()
        } else {
            f.git(&["rev-parse", "HEAD"])
        };
        if edit {
            std::fs::write(f.root.join("edit.txt"), "edit\n").expect("write");
        }
        let (ok, said) = f.maw(&["migrate", "--resume"]);
        assert!(ok, "{said}");
        assert!(!f.root.exists(), "{said}");
        let refs = git_ok(
            f.repo.root(),
            &[
                "for-each-ref",
                "--contains",
                &late,
                "--format=%(refname)",
                "refs/manifold/recovery/default/",
            ],
        );
        assert_eq!(!refs.trim().is_empty(), commit || edit, "{said}");
        assert_eq!(said.contains("has changed since"), commit || edit, "{said}");
        if edit {
            let edited = git_ok(
                f.repo.root(),
                &["show", &format!("{}:edit.txt", refs.trim())],
            );
            assert_eq!(edited, "edit\n");
        }
    }
}

/// If it cannot be pinned, `ws/default` stays, and the message says how to go on.
#[cfg(unix)]
#[test]
fn a_resumed_migration_does_not_remove_what_it_cannot_pin() {
    type Setup = fn(&Fixture);
    let states: [(&str, Setup); 4] = [
        ("a branch without a commit", |f| {
            f.git(&["symbolic-ref", "HEAD", "refs/heads/unborn"]);
        }),
        ("a HEAD that is not in the repository", |f| {
            let git_dir = PathBuf::from(f.git(&["rev-parse", "--absolute-git-dir"]));
            let missing = "1234567890123456789012345678901234567890\n";
            std::fs::write(git_dir.join("HEAD"), missing).expect("write");
        }),
        ("a HEAD that is no HEAD", |f| {
            let git_dir = PathBuf::from(f.git(&["rev-parse", "--absolute-git-dir"]));
            std::fs::write(git_dir.join("HEAD"), "garbage\n").expect("write");
        }),
        ("no link to the repository", |f| {
            std::fs::remove_file(f.root.join(".git")).expect("remove");
        }),
    ];
    for (what, setup) in states {
        let f = interrupted_migration();
        setup(&f);
        let late = f.root.join("late.txt");
        std::fs::write(&late, "late\n").expect("write");
        for _ in 0..2 {
            let (ok, said) = f.maw(&["migrate", "--resume"]);
            assert!(!ok && said.contains("was not removed"), "{what}: {said}");
            let kept = std::fs::read_to_string(&late).expect("read");
            assert_eq!(kept, "late\n", "{what}");
        }
        let away = f.repo.root().join("away");
        std::fs::rename(&f.root, &away).expect("move it out of the way");
        f.repo.maw_ok(&["migrate", "--resume"]);
        assert!(away.join("late.txt").exists(), "{what}");
        assert!(f.repo.root().join("a.txt").exists(), "{what}");
    }
}
