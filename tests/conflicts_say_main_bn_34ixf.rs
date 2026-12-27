//! bn-34ixf: files with a conflict and the commands about them call main's side
//! `main`; a conflict that an older maw wrote, with `epoch` in it, can still be
//! resolved; and `sync`, `resolve` and `exec` say the same about what is left.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};
use std::path::PathBuf;

const BASE: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
const LAYOUTS: [Layout; 2] = [Layout::Consolidated, Layout::LegacyV2];

/// The file with this in the line that conflicts. `mine` has another change too.
fn with(line: &str) -> String {
    let last = if line == "mine" { "9 mine\n" } else { "9\n" };
    BASE.replace("5\n", &format!("{line}\n"))
        .replace("9\n", last)
}

struct Fixture {
    repo: TestRepo,
    ws: &'static str,
}

impl Fixture {
    /// `ws` is synced, and conflicts with main in `a.txt`, `b.py`, `gone.txt`
    /// (deleted by main) and `pic.png`.
    fn new(layout: Layout, ws: &'static str) -> Self {
        let repo = TestRepo::with_layout(layout);
        let f = Self { repo, ws };
        f.repo
            .seed_files(&[("a.txt", BASE), ("b.py", BASE), ("gone.txt", "text\n")]);
        f.repo.seed_binary_files(&[("pic.png", b"P\0\x01base")]);
        f.repo.maw_ok(&["ws", "create", ws, "--from", "main"]);
        f.repo.maw_ok(&["ws", "create", "other", "--from", "main"]);
        for (name, line) in [(ws, "mine"), ("other", "theirs")] {
            f.repo.add_file(name, "a.txt", &with(line));
            f.repo.add_file(name, "b.py", &with(line));
            f.repo
                .add_file_bytes(name, "pic.png", format!("P\0\x01{line}").as_bytes());
        }
        f.repo.add_file(ws, "gone.txt", "text of mine\n");
        f.repo.delete_file("other", "gone.txt");
        for name in [ws, "other"] {
            f.repo.git_in_workspace(name, &["add", "-A"]);
            f.repo.git_in_workspace(name, &["commit", "-qm", "changes"]);
        }
        f.repo.maw_ok(&[
            "ws",
            "merge",
            "other",
            "--into",
            "default",
            "--destroy",
            "--message",
            "merge other",
        ]);
        f
    }

    fn synced(layout: Layout, ws: &'static str) -> Self {
        let f = Self::new(layout, ws);
        f.repo.maw_ok(&["ws", "sync", ws]);
        f
    }

    fn dir(&self) -> PathBuf {
        self.repo.workspace_path(self.ws)
    }

    fn read(&self, path: &str) -> String {
        let bytes = std::fs::read(self.dir().join(path)).expect("read file");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The text of the conflicts as maw 1.0.0-pre.26 wrote it.
    fn written_by_pre_26(self) -> Self {
        for path in ["a.txt", "b.py", "gone.txt"] {
            let text = self
                .read(path)
                .replace("<<<<<<< main (current)", "<<<<<<< epoch (current)")
                .replace(">>>>>>> main (current)", ">>>>>>> epoch")
                .replace("(deleted by main)", "(deleted by epoch)")
                .replace("main (current)", "epoch");
            assert!(!text.contains("main"), "{text}");
            assert!(text.contains("epoch"), "{text}");
            std::fs::write(self.dir().join(path), text).expect("write file");
        }
        git_ok(&self.dir(), &["commit", "-qa", "--amend", "--no-edit"]);
        self
    }

    fn resolve(&self, args: &[&str]) -> String {
        self.repo
            .maw_ok(&[&["ws", "resolve", self.ws], args].concat())
    }

    /// What `maw exec` says on stderr about the conflicts.
    fn exec_says(&self) -> String {
        let out = self.repo.maw_raw(&["exec", self.ws, "--", "true"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn merge(&self) -> std::process::Output {
        self.repo.maw_raw(&[
            "ws",
            "merge",
            self.ws,
            "--into",
            "default",
            "--message",
            "merge it",
        ])
    }

    fn on_main(&self, path: &str) -> Option<String> {
        self.repo.read_file("default", path)
    }
}

/// Without the markers, the version of the workspace in their place, and still with
/// the lines that maw wrote at the top.
fn without_markers(text: &str) -> String {
    let start = text.find("<<<<<<< ").expect("a marker");
    let middle = text.find("=======\n").expect("a marker") + "=======\n".len();
    let end = text.find(">>>>>>> ").expect("a marker");
    let after = end + text[end..].find('\n').expect("end of the marker") + 1;
    [&text[..start], &text[middle..end], &text[after..]].concat()
}

#[test]
fn files_and_messages_say_main() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, "alice");
        let out = f.repo.maw_raw(&["ws", "sync", "alice"]);
        assert!(out.status.success(), "{layout:?}");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let list = f.resolve(&["--list"]);
        let left = f.resolve(&["--keep", "main", "gone.txt"]);
        let mut texts = vec![stdout.clone(), stderr.clone(), list.clone(), left];
        texts.extend(["a.txt", "b.py", "pic.png"].map(|path| f.read(path)));
        for text in &texts {
            assert!(!text.contains("epoch"), "{layout:?}: {text}");
        }
        assert!(f.read("a.txt").contains("\n<<<<<<< main (current)\n"));

        // Everything on stdout, and one line of it on stderr.
        let next = "How to resolve them: maw ws conflicts alice";
        assert_eq!(stdout.matches(next).count(), 1, "{stdout}");
        for path in ["a.txt", "b.py", "gone.txt", "pic.png"] {
            assert!(stdout.contains(&format!("  - {path}\n")), "{stdout}");
        }
        let lines: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("CONFLICT") || line.contains(next))
            .collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        assert!(lines[0].contains("a.txt, b.py, gone.txt, pic.png"));
        assert!(list.contains("--keep main <file>"), "{list}");
    }
}

#[test]
fn main_and_epoch_keep_the_same_side() {
    for layout in LAYOUTS {
        for old_text in [false, true] {
            let results = ["main", "epoch"].map(|side| {
                let mut f = Fixture::synced(layout, "alice");
                if old_text {
                    f = f.written_by_pre_26();
                }
                f.resolve(&["--keep", side]);
                assert!(!f.dir().join("gone.txt").exists());
                assert!(f.merge().status.success());
                ["a.txt", "b.py", "pic.png", "gone.txt"].map(|path| f.on_main(path))
            });
            assert_eq!(results[0], results[1]);
            // What main has where the two conflict, and the other change too.
            let text = BASE.replace("5\n", "theirs\n").replace("9\n", "9 mine\n");
            assert_eq!(results[0][0].as_deref(), Some(text.as_str()));
            assert_eq!(results[0][2].as_deref(), Some("P\0\x01theirs"));
            assert_eq!(results[0][3], None);
        }
    }
}

#[test]
fn text_of_an_older_maw_is_still_a_conflict() {
    for layout in LAYOUTS {
        let f = Fixture::synced(layout, "alice").written_by_pre_26();
        let merged = f.merge();
        assert!(
            !merged.status.success(),
            "{layout:?}: conflict text on main"
        );
        assert_eq!(f.on_main("a.txt"), Some(with("theirs")));
        let said = f.exec_says();
        assert!(said.contains("CONFLICT: 4 file(s)"), "{said}");

        // Only the lines at the top are left: still open, and maw can take them out.
        for path in ["a.txt", "b.py"] {
            let text = without_markers(&f.read(path));
            assert!(text.starts_with("# structured conflict at"), "{text}");
            std::fs::write(f.dir().join(path), text).expect("write file");
        }
        f.resolve(&["--keep", "alice", "gone.txt", "pic.png"]);
        let said = f.exec_says();
        assert!(said.contains("CONFLICT: 2 file(s)"), "{said}");
        let list = f.resolve(&["--list"]);
        assert!(
            list.contains("still with the lines that maw wrote at the top: a.txt, b.py"),
            "{list}"
        );
        f.resolve(&["--accept-current", "--", "a.txt", "b.py"]);
        assert_eq!(f.read("a.txt"), with("mine"));
        git_ok(
            &f.dir(),
            &["commit", "-qa", "--allow-empty", "-m", "resolved"],
        );
        assert!(f.merge().status.success());
        assert_eq!(f.on_main("a.txt"), Some(with("mine")));
        assert_eq!(f.on_main("gone.txt").as_deref(), Some("text of mine\n"));
    }
}

/// Without the record, maw reads the sides from the lines at the top.
#[test]
fn both_texts_can_be_resolved_without_the_record() {
    for layout in LAYOUTS {
        for old_text in [false, true] {
            let mut f = Fixture::synced(layout, "alice");
            if old_text {
                f = f.written_by_pre_26();
            }
            let records = f.repo.manifold_dir().join("artifacts/ws/alice");
            for name in ["conflict-tree.json", "rebase-conflicts.json"] {
                let _ = std::fs::remove_file(records.join(name));
            }
            assert!(f.repo.read_conflict_tree_sidecar("alice").is_none());
            let said = f.repo.maw_ok(&["ws", "sync", "alice"]);
            assert!(said.contains("has 4 unresolved conflict(s)"), "{said}");
            f.resolve(&["--keep", "main"]);
            assert!(!f.dir().join("gone.txt").exists());
            for path in ["a.txt", "b.py"] {
                let text = f.read(path);
                assert!(
                    text.contains("\ntheirs\n") && !text.contains("\nmine\n"),
                    "{text}"
                );
                assert!(
                    !text.contains("<<<<<<<") && !text.contains("blob:"),
                    "{text}"
                );
            }
            assert_eq!(f.read("pic.png"), "P\0\x01theirs");
        }
    }
}

#[test]
fn a_workspace_can_be_called_main() {
    for layout in LAYOUTS {
        for (side, line) in [
            ("main", "mine"),
            ("epoch", "theirs"),
            ("main (current)", "theirs"),
        ] {
            let f = Fixture::synced(layout, "main");
            let text = f.read("a.txt");
            assert!(text.contains("\n<<<<<<< main (current)\n"), "{text}");
            assert!(
                text.contains("\n>>>>>>> main (workspace changes)\n"),
                "{text}"
            );
            let list = f.resolve(&["--list"]);
            assert!(list.contains("sides=[epoch, main]"), "{list}");
            assert!(
                list.contains("--keep epoch <file>    main's side"),
                "{list}"
            );
            f.resolve(&["--keep", side]);
            let expected = with(line).replace("9\n", "9 mine\n");
            assert_eq!(f.read("a.txt"), expected, "{layout:?}: --keep {side}");
        }
    }
}

/// `resolve` and `exec` look at the files: what somebody has resolved there is not
/// open any more, and the last step is a commit.
#[test]
fn what_is_left_is_what_the_files_say() {
    for layout in LAYOUTS {
        let f = Fixture::synced(layout, "alice");
        let commit = "maw exec alice -- git commit -am \"fix: resolve conflicts with main\"";
        std::fs::write(f.dir().join("a.txt"), with("both")).expect("write file");
        std::fs::write(f.dir().join("pic.png"), b"P\0\x01new").expect("write file");
        let said = f.exec_says();
        assert!(said.contains("CONFLICT: 2 file(s)"), "{said}");
        assert!(said.contains("b.py, gone.txt."), "{said}");

        let left = f.resolve(&["--keep", "main", "gone.txt"]);
        assert!(left.contains("resolved: gone.txt (deleted)"), "{left}");
        assert!(
            left.contains("Resolved, but not committed: a.txt, pic.png"),
            "{left}"
        );
        assert!(
            left.contains("Still with conflict markers: b.py\n"),
            "{left}"
        );
        assert!(!left.contains(commit), "{left}");

        // The markers are gone, but not the lines at the top.
        let text = without_markers(&f.read("b.py"));
        std::fs::write(f.dir().join("b.py"), &text).expect("write file");
        let said = f.exec_says();
        assert!(said.contains("CONFLICT: 1 file(s)"), "{said}");
        let list = f.resolve(&["--list"]);
        assert!(!list.contains("To resolve"), "{list}");
        assert!(
            list.contains("still with the lines that maw wrote at the top: b.py"),
            "{list}"
        );

        std::fs::write(f.dir().join("b.py"), with("both")).expect("write file");
        let said = f.exec_says();
        assert!(!said.contains("CONFLICT"), "{said}");
        assert!(said.contains(commit), "{said}");
        let list = f.resolve(&["--list"]);
        assert!(list.contains(commit), "{list}");
        assert!(!list.contains("To resolve"), "{list}");

        // With exactly that commit, all of it is over.
        git_ok(
            &f.dir(),
            &["commit", "-qam", "fix: resolve conflicts with main"],
        );
        let said = f.exec_says();
        assert!(
            !said.contains("CONFLICT") && !said.contains("NOTE"),
            "{said}"
        );
        assert!(f.merge().status.success());
        assert_eq!(f.on_main("a.txt"), Some(with("both")));
        assert_eq!(f.on_main("pic.png").as_deref(), Some("P\0\x01new"));
        assert_eq!(f.on_main("gone.txt"), None);
    }
}

/// The hint in the file, about a file where main has a directory: both commands keep
/// the side that it says, also in a workspace called `main`.
#[test]
fn the_hint_about_a_directory_names_the_right_side() {
    for layout in LAYOUTS {
        for (ws, of_main) in [("alice", "main"), ("main", "epoch")] {
            for keep in [ws, of_main] {
                let repo = TestRepo::with_layout(layout);
                repo.seed_files(&[("a.txt", BASE)]);
                for name in [ws, "other"] {
                    repo.maw_ok(&["ws", "create", name, "--from", "main"]);
                }
                for (name, path) in [(ws, "deep"), ("other", "deep/a/leaf.txt")] {
                    repo.add_file(name, path, &format!("of {name}\n"));
                    repo.git_in_workspace(name, &["add", "-A"]);
                    repo.git_in_workspace(name, &["commit", "-qm", "changes"]);
                }
                let merge = ["ws", "merge", "other", "--into", "default"];
                repo.maw_ok(&[&merge[..], &["--message", "merge other"]].concat());
                repo.maw_ok(&["ws", "sync", ws]);

                let dir = repo.workspace_path(ws);
                let text = std::fs::read_to_string(dir.join("deep")).expect("a file");
                let hint = format!(
                    "# to resolve: --keep {ws}  keeps this workspace content\n\
                     #             --keep {of_main}  removes it and restores main's version of 'deep'\n"
                );
                assert!(text.contains(&hint), "{layout:?}: {text}");
                repo.maw_ok(&["ws", "resolve", ws, "--keep", keep, "deep"]);
                let [file, leaf] = ["deep", "deep/a/leaf.txt"].map(|path| repo.read_file(ws, path));
                if keep == ws {
                    assert_eq!(file, Some(format!("of {ws}\n")), "{layout:?}");
                } else {
                    assert_eq!(leaf.as_deref(), Some("of other\n"), "{layout:?}");
                }
            }
        }
    }
}

/// `--accept-current` takes off the header of an older maw, whatever the file is
/// called: only what maw wrote there is compared as the older one wrote it.
#[test]
fn a_path_can_have_the_text_of_a_label() {
    for layout in LAYOUTS {
        for path in [
            "notes main (current).txt",
            "notes\n# side main (current) blob: tail.txt",
            "notes\n#             --keep main  removes it and restores main's version of 'x'",
            "--keep main  removes it and restores main's version of 'x'.txt",
        ] {
            let repo = TestRepo::with_layout(layout);
            repo.seed_files(&[(path, BASE)]);
            for (name, line) in [("alice", "mine"), ("other", "theirs")] {
                repo.maw_ok(&["ws", "create", name, "--from", "main"]);
                repo.add_file(name, path, &with(line));
                repo.git_in_workspace(name, &["commit", "-qam", "changes"]);
            }
            let merge = ["ws", "merge", "other", "--into", "default"];
            repo.maw_ok(&[&merge[..], &["--message", "merge other"]].concat());
            repo.maw_ok(&["ws", "sync", "alice"]);

            let file = repo.workspace_path("alice").join(path);
            let now = std::fs::read_to_string(&file).expect("read file");
            let (path_line, rest) = now.split_once("\n# base blob: ").expect("the header");
            let rest = rest.replace("\n# side main (current) blob: ", "\n# side epoch blob: ");
            let old = format!("{path_line}\n# base blob: {rest}")
                .replace("\n<<<<<<< main (current)\n", "\n<<<<<<< epoch (current)\n");
            assert_ne!(old, now, "{now}");
            assert!(old.starts_with(&format!("# structured conflict at {path}\n")));
            std::fs::write(&file, &old).expect("write file");
            repo.git_in_workspace("alice", &["commit", "-qa", "--amend", "--no-edit"]);
            std::fs::write(&file, without_markers(&old)).expect("write file");
            repo.maw_ok(&["ws", "resolve", "alice", "--accept-current", "--", path]);
            let expected = with("mine");
            assert_eq!(repo.read_file("alice", path), Some(expected), "{path}");
        }
    }
}
