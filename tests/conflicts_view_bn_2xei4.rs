//! bn-2xei4: `maw ws conflicts` shows for every place what each side changed there and
//! with which commit, the same before a sync and after it, and how to resolve it. To
//! show a conflict is not a failure.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};
use serde_json::{Value, json};
use std::path::PathBuf;

const LAYOUTS: [Layout; 2] = [Layout::Consolidated, Layout::LegacyV2];

/// Twenty lines, with others in some places.
fn text(edits: &[(usize, &str)]) -> String {
    let line = |n: usize| {
        let edit = edits.iter().find(|(line, _)| *line == n);
        edit.map_or_else(|| format!("line {n}\n"), |(_, new)| format!("{new}\n"))
    };
    (1..=20).map(line).collect()
}

/// `alice` conflicts with main in what each test commits.
struct Fixture {
    repo: TestRepo,
}

impl Fixture {
    fn new(layout: Layout, files: &[(&str, &str)]) -> Self {
        let f = Self {
            repo: TestRepo::with_layout(layout),
        };
        f.repo.seed_files(files);
        f.create("alice");
        f
    }

    fn create(&self, ws: &str) {
        self.repo.maw_ok(&["ws", "create", ws, "--from", "main"]);
    }

    /// `None` deletes the file.
    fn commit(&self, ws: &str, message: &str, files: &[(&str, Option<&str>)]) -> String {
        for (path, content) in files {
            match content {
                Some(content) => self.repo.add_file(ws, path, content),
                None => self.repo.delete_file(ws, path),
            }
        }
        self.repo.git_in_workspace(ws, &["add", "-A"]);
        self.repo.git_in_workspace(ws, &["commit", "-qm", message]);
        let head = self.repo.git_in_workspace(ws, &["rev-parse", "HEAD"]);
        head.trim()[..7].to_owned()
    }

    /// A workspace `from` makes this change and is merged. The commit is the one that
    /// the merge puts on main.
    fn main_gets(&self, from: &str, message: &str, files: &[(&str, Option<&str>)]) -> String {
        self.create(from);
        self.commit(from, "work", files);
        let merge = ["ws", "merge", from, "--into", "default", "--destroy"];
        self.repo
            .maw_ok(&[&merge[..], &["--message", message]].concat());
        let main = self.repo.git(&["rev-parse", "refs/heads/main"]);
        main.trim()[..7].to_owned()
    }

    fn conflicts(&self, args: &[&str]) -> String {
        self.repo
            .maw_ok(&[&["ws", "conflicts", "alice"], args].concat())
    }

    fn json(&self) -> Value {
        let said = self.conflicts(&["--format", "json"]);
        serde_json::from_str(&said).expect("only JSON on stdout")
    }

    fn sync(&self) {
        self.repo.maw_ok(&["ws", "sync", "alice"]);
    }

    fn dir(&self) -> PathBuf {
        self.repo.workspace_path("alice")
    }

    /// Everything that a command that only shows must not change.
    fn state(&self) -> [String; 4] {
        let dir = self.dir();
        [
            git_ok(&dir, &["rev-parse", "HEAD"]),
            git_ok(&dir, &["status", "--porcelain"]),
            git_ok(&dir, &["diff", "HEAD"]),
            git_ok(&dir, &["for-each-ref"]),
        ]
    }
}

/// The line number, from 1, of the first line that starts with this.
fn line_of(text: &str, start: &str) -> usize {
    let line = text.lines().position(|line| line.starts_with(start));
    line.expect("a line that starts with it") + 1
}

#[track_caller]
fn has(said: &str, all: &[&str]) {
    for part in all {
        assert!(said.contains(part), "no {part:?} in:\n{said}");
    }
}

#[track_caller]
fn has_not(said: &str, all: &[&str]) {
    for part in all {
        assert!(!said.contains(part), "{part:?} in:\n{said}");
    }
}

/// The whole text once, before and after a sync.
#[test]
fn shows_both_sides_their_commits_and_the_way_out() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", &text(&[]))]);
        let mine = text(&[(5, "five of alice"), (18, "only alice")]);
        let own = f.commit("alice", "feat: five", &[("a.txt", Some(&mine))]);
        let theirs = text(&[(5, "five of bob"), (1, "only bob")]);
        let main = f.main_gets("bob", "fix: five", &[("a.txt", Some(&theirs))]);
        let dir = f.dir().display().to_string();

        let place = |numbers: usize, until: &str| {
            format!(
                "alice conflicts with main in 1 file: a.txt

1. main:  {main} \"fix: five\" (merged from bob)
   alice: {own} \"feat: five\"
   a.txt:{numbers}
     main:  - line 5
            + five of bob
     alice: - line 5
            + five of alice

The numbers are lines of alice's files as they are now{until}. All about one file: maw ws conflicts alice --file <file>

To resolve:
"
            )
        };
        let edit = |step: usize| {
            format!(
                "  {step}. Edit the files so that they have what both sides want. They are in {dir}
     Between the markers are main's version, the one before (\"base\") and alice's.
     Delete the markers, and the lines that maw puts at the top of the file (\"# ... conflict at ...\" and those below it with ids).
     If something belongs into another file now, put it there, also if that file has no conflict.
     To take one side in all places of a file: maw ws resolve alice --keep main <file> (or --keep alice). It drops what the other side did there.
  {}. maw exec alice -- git commit -am \"fix: resolve conflicts with main\"
     With that commit the conflicts are resolved. Nothing else is needed.
",
                step + 1
            )
        };
        let before = f.state();
        assert_eq!(
            f.conflicts(&[]),
            format!(
                "{}  1. maw ws sync alice
     Takes in all of main and replays alice's commits. The files above then have conflict markers. (To go back: maw ws sync alice --undo)
{}",
                place(5, ", before the sync"),
                edit(2)
            ),
            "{layout:?}"
        );
        assert_eq!(f.state(), before, "{layout:?}");

        f.sync();
        let before = f.state();
        let file = f.repo.read_file("alice", "a.txt").expect("a.txt");
        let marker = line_of(&file, "<<<<<<< ");
        assert_eq!(
            f.conflicts(&[]),
            format!("{}{}", place(marker, ""), edit(1)),
            "{layout:?}"
        );
        assert_eq!(f.state(), before, "{layout:?}");
    }
}

/// Follow the steps: every command works, and then nothing is left.
#[test]
fn the_steps_work_as_printed() {
    for layout in LAYOUTS {
        let f = Fixture::new(
            layout,
            &[
                ("a.txt", &text(&[])),
                ("old name.txt", "old\n"),
                ("p", "\0"),
            ],
        );
        f.commit(
            "alice",
            "feat: alice",
            &[
                ("a.txt", Some(&text(&[(5, "alice")]))),
                ("old name.txt", Some("old, changed\n")),
                ("p", Some("\0alice")),
            ],
        );
        f.main_gets(
            "bob",
            "feat: bob",
            &[
                ("a.txt", Some(&text(&[(5, "bob")]))),
                ("old name.txt", None),
                ("p", Some("\0bob")),
            ],
        );
        let said = f.conflicts(&[]);
        let run = |command: &str| {
            has(&said, &[command]);
            let bin = manifold_common::maw_bin();
            let bin_dir = bin.parent().expect("directory of maw");
            let path = std::env::var("PATH").expect("PATH");
            let out = std::process::Command::new("sh")
                .args(["-c", command])
                .current_dir(f.repo.default_workspace())
                .env("PATH", format!("{}:{path}", bin_dir.display()))
                .output()
                .expect("run sh");
            let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
            assert!(out.status.success(), "{layout:?}, {command}: {text}");
        };
        run("maw ws sync alice");
        run("maw ws resolve alice --keep main 'old name.txt'");
        run("maw ws resolve alice --keep main p");
        std::fs::write(f.dir().join("a.txt"), text(&[(5, "both")])).expect("write a.txt");

        let resolved = f.conflicts(&[]);
        has(
            &resolved,
            &["resolved in the files, but not committed: a.txt, old name.txt, p\n"],
        );
        has_not(&resolved, &["conflicts with main in", "maw ws sync"]);
        let json = f.json();
        assert_eq!(json["has_conflicts"], true, "{json}");
        assert_eq!(json["conflict_count"], 3, "{json}");
        let resolved = json!(["a.txt", "old name.txt", "p"]);
        assert_eq!(json["with_main"][0]["resolved"], resolved, "{json}");

        run("maw exec alice -- git commit -am \"fix: resolve conflicts with main\"");
        has(&f.conflicts(&[]), &["No conflicts found."]);
        let json = f.json();
        assert_eq!(json["has_conflicts"], false, "{json}");
        assert_eq!(json["with_main"], json!([]), "{json}");
        let merge = ["ws", "merge", "alice", "--into", "default"];
        f.repo
            .maw_ok(&[&merge[..], &["--message", "merge alice"]].concat());
        let main = |path: &str| f.repo.read_file("default", path);
        assert_eq!(main("a.txt"), Some(text(&[(5, "both")])), "{layout:?}");
        assert_eq!(main("old name.txt"), None, "{layout:?}");
        assert_eq!(main("p").as_deref(), Some("\0bob"), "{layout:?}");
    }
}

/// With an open conflict, more commits on top, and main further on: the versions and
/// commits are the original ones, never the text of the older conflict. If main changed
/// a line twice, both commits are named.
#[test]
fn commits_on_top_of_an_open_conflict() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", &text(&[])), ("b.txt", &text(&[]))]);
        let own = f.commit(
            "alice",
            "feat: alice",
            &[("a.txt", Some(&text(&[(5, "alice")])))],
        );
        let one = f.main_gets("bob", "fix: one", &[("a.txt", Some(&text(&[(5, "one")])))]);
        f.sync();
        let on_top = f.commit(
            "alice",
            "feat: on top",
            &[("b.txt", Some(&text(&[(9, "alice too")])))],
        );
        let two = f.main_gets(
            "carol",
            "fix: two",
            &[
                ("a.txt", Some(&text(&[(5, "two")]))),
                ("b.txt", Some(&text(&[(9, "two too")]))),
            ],
        );
        for synced in [false, true] {
            if synced {
                f.sync();
            }
            let said = f.conflicts(&[]);
            has(
                &said,
                &[
                    "in 2 files:\n  a.txt, b.txt\n",
                    &format!(
                        "1. main:  {two} \"fix: two\" (merged from carol)\n          {one} \"fix: one\" (merged from bob)\n"
                    ),
                    &format!("2. main:  {two} \"fix: two\" (merged from carol)\n   alice: "),
                    &format!("{own} \"feat: alice\""),
                    "\"feat: on top\"",
                    "+ two\n",
                    "+ alice\n",
                    "+ two too\n",
                    "+ alice too\n",
                ],
            );
            has_not(&said, &["<<<<<<<", "structured conflict", "+ one\n"]);
            let old = "Conflict markers of an earlier sync are still in: a.txt. The next sync replaces them.";
            assert_eq!(said.contains(old), !synced, "{said}");
            let json = f.json();
            let view = &json["with_main"][0];
            let old = &view["old_conflict_text"];
            assert_eq!(
                *old,
                if synced {
                    Value::Null
                } else {
                    json!(["a.txt"])
                }
            );
            let commits = &view["files"][0]["places"][0]["main"]["commits"];
            assert_eq!(commits[1]["subject"], "fix: one", "{json}");
            assert_eq!(said.contains("1. maw ws sync alice"), !synced, "{said}");
            if !synced {
                has(&said, &[&on_top]);
            }
        }
    }
}

/// Only what is still open is shown, with what is left to do for the others.
#[test]
fn places_that_are_resolved_on_disk_are_not_shown() {
    for layout in LAYOUTS {
        let both = |who: &str| text(&[(3, &format!("3 {who}")), (17, &format!("17 {who}"))]);
        let files = ["a.txt", "b.txt", "c.txt"];
        let f = Fixture::new(layout, &files.map(|file| (file, BASE)));
        f.commit(
            "alice",
            "feat",
            &files.map(|f| (f, Some(both("alice")))).each(),
        );
        f.main_gets("bob", "fix", &files.map(|f| (f, Some(both("bob")))).each());
        f.sync();

        // One of two places.
        let file = f.repo.read_file("alice", "a.txt").expect("a.txt");
        let start = file.find("<<<<<<< ").expect("marker");
        let end = file.find(">>>>>>> ").expect("marker");
        let end = end + file[end..].find('\n').expect("line") + 1;
        let left = format!("{}3 both\n{}", &file[..start], &file[end..]);
        std::fs::write(f.dir().join("a.txt"), &left).expect("write");
        // All places, but not the lines at the top.
        let file = f.repo.read_file("alice", "b.txt").expect("b.txt");
        let (header, _) = file.split_once("\n\n").expect("header");
        let without = format!("{header}\n\n{}", both("both"));
        std::fs::write(f.dir().join("b.txt"), without).expect("write");
        // All of it.
        std::fs::write(f.dir().join("c.txt"), both("both")).expect("write");

        let before = f.state();
        let said = f.conflicts(&[]);
        has(
            &said,
            &[
                &format!("a.txt:{}\n", line_of(&left, "<<<<<<< ")),
                "+ 17 alice\n",
                "still with the lines that maw wrote at the top: b.txt",
                "maw ws resolve alice --accept-current -- b.txt",
                "Resolved, but not committed: c.txt",
            ],
        );
        has_not(&said, &["+ 3 alice", "b.txt:"]);
        assert_eq!(f.state(), before, "{layout:?}");

        let json = f.json();
        let files = &json["with_main"][0]["files"];
        assert_eq!(files[0]["places"].as_array().map(Vec::len), Some(1));
        assert_eq!(files[1]["only_header"], true, "{json}");
        assert_eq!(json["with_main"][0]["resolved"], json!(["c.txt"]));
        assert_eq!(json["conflict_count"], 3, "{json}");
    }
}

const BASE: &str = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12\nline 13\nline 14\nline 15\nline 16\nline 17\nline 18\nline 19\nline 20\n";

/// Files and their contents, as `commit` takes them.
trait Each<const N: usize> {
    fn each(&self) -> [(&str, Option<&str>); N];
}

impl<const N: usize> Each<N> for [(&str, Option<String>); N] {
    fn each(&self) -> [(&str, Option<&str>); N] {
        std::array::from_fn(|n| (self[n].0, self[n].1.as_deref()))
    }
}

/// Places that collide in the same way are shown once, and long changes shortened.
/// `--file` shows all of them.
#[test]
fn the_same_collision_is_shown_once_and_file_shows_all() {
    for layout in LAYOUTS {
        let source = |fetch: &str, arg: &str| {
            let one = |n: usize| {
                format!(
                    "def f{n}(x):\n    a = {n}\n    y = {fetch}(x{arg}, {n})\n    b = {n}\n    return y\n\n\n"
                )
            };
            (0..8).map(one).collect::<String>()
        };
        let long = |who: &str| {
            let lines = (0..30).map(|n| format!("{who} {n}\n"));
            lines.collect::<String>()
        };
        let f = Fixture::new(
            layout,
            &[("a.py", &source("get", "")), ("long.txt", "one\n")],
        );
        f.commit(
            "alice",
            "feat: a timeout",
            &[
                ("a.py", Some(&source("get", ", timeout=3"))),
                ("long.txt", Some(&long("alice"))),
            ],
        );
        f.main_gets(
            "bob",
            "refactor: rename get",
            &[
                ("a.py", Some(&source("fetch", ""))),
                ("long.txt", Some(&long("bob"))),
            ],
        );
        for synced in [false, true] {
            if synced {
                f.sync();
            }
            let said = f.conflicts(&[]);
            has(
                &said,
                &[", in: def f0(x):", "In the same way: a.py:", "- one\n"],
            );
            assert_eq!(said.matches("+     y = fetch(").count(), 1, "{said}");
            assert_eq!(said.matches("+ alice ").count(), 1, "{said}");
            has(&said, &["+ ... and 29 more lines"]);

            let all = f.conflicts(&["--file", "a.py"]);
            has(
                &all,
                &["alice conflicts with main in 2 files. This is all about a.py."],
            );
            assert_eq!(all.matches("+     y = fetch(").count(), 8, "{all}");
            assert_eq!(all.matches(", timeout=3").count(), 8, "{all}");
            has_not(&all, &["In the same way", "long.txt", "+ bob", "--file"]);
            for path in [
                "./long.txt",
                &f.dir().join("long.txt").display().to_string(),
            ] {
                let long = f.conflicts(&["--file", path]);
                assert_eq!(long.matches("+ alice ").count(), 30, "{long}");
                has_not(&long, &["a.py", "more lines"]);
            }
        }
        let json = f.json();
        let places = json["with_main"][0]["files"][0]["places"].as_array();
        assert_eq!(places.map(Vec::len), Some(8), "{json}");

        let args = ["ws", "conflicts", "alice", "--file", "other.txt"];
        let said = f.repo.maw_fails(&args);
        has(&said, &["other.txt does not conflict", "a.py, long.txt"]);
        let said = f
            .repo
            .maw_fails(&["ws", "conflicts", "alice", "alice", "--file", "a.py"]);
        has(&said, &["--file is for the conflicts of one workspace"]);
    }
}

/// Conflicts about a whole file: deleted on one side, binary, new on both, renamed.
#[test]
fn conflicts_about_a_whole_file() {
    for layout in LAYOUTS {
        let f = Fixture::new(
            layout,
            &[
                ("by_alice.txt", BASE),
                ("by_main.txt", "one\ntwo\n"),
                ("index.md", "# Index\n"),
                ("pic", "\0base"),
            ],
        );
        f.commit(
            "alice",
            "feat: alice",
            &[
                ("by_alice.txt", None),
                ("by_main.txt", Some("one\ntwo and a half\n")),
                ("new.txt", Some("new of alice\n")),
                ("pic", Some("\0alice")),
            ],
        );
        f.main_gets(
            "bob",
            "refactor: into the index",
            &[
                ("by_alice.txt", Some(&text(&[(2, "two of bob")]))),
                ("by_main.txt", None),
                ("index.md", Some("# Index\none and two\n")),
                ("new.txt", Some("new of bob\n")),
                ("pic", Some("\0bob, longer")),
            ],
        );
        for synced in [false, true] {
            if synced {
                f.sync();
            }
            let said = f.conflicts(&[]);
            has(
                &said,
                &[
                    "in 4 files:\n  by_alice.txt, by_main.txt, new.txt, pic\n",
                    "main:  deleted the file, and in the same commit\n",
                    "changed index.md:\n",
                    "  + one and two\n",
                    "alice: - two\n",
                    "+ two and a half\n",
                    "alice: deleted the file, and in the same commit\n",
                    "+ two of bob\n",
                    "+ new of bob\n",
                    "+ new of alice\n",
                    "pic, binary\n",
                    "main:  changed it, 12 bytes now\n",
                    "alice: changed it, 6 bytes now\n",
                    "by_alice.txt: alice deleted it. If that is right, first put what you want of main's change where it belongs now. Then: maw ws resolve alice --keep alice by_alice.txt",
                    "by_main.txt: main deleted it. If that is right, first put what you want of alice's change where it belongs now. Then: maw ws resolve alice --keep main by_main.txt",
                    "pic: binary, take one side: maw ws resolve alice --keep main pic (or --keep alice)",
                ],
            );
            has_not(&said, &["(maw did not find the commit)"]);
            let json = f.json();
            let files = json["with_main"][0]["files"].as_array().expect("files");
            let kinds: Vec<_> = files.iter().map(|f| f["kind"].clone()).collect();
            let expected = ["deleted_by_workspace", "deleted_by_main", "text", "binary"];
            assert_eq!(kinds, expected, "{json}");
        }
    }
}

/// A file that main moved: where it is now, what main changed there, and what of it
/// went into another file.
#[test]
fn a_file_that_main_moved() {
    type Files<'a> = &'a [(&'a str, Option<&'a str>)];

    let changed = text(&[(5, "bob")]);
    let (first, last) = BASE.split_once("line 19\n").expect("line 19");
    let last = format!("line 19\n{last}");
    let cases: [(Files, &str); 3] = [
        (
            &[("new.txt", Some(BASE)), ("z.txt", Some("z of bob\n"))],
            "main:  moved the file to new.txt\n     alice: - line 5\n",
        ),
        (
            &[("new.txt", Some(&changed)), ("z.txt", Some("z of bob\n"))],
            "main:  moved the file to new.txt, and changed it:
              - line 5
              + bob
     alice: - line 5
",
        ),
        (
            &[("new.txt", Some(first)), ("z.txt", Some(&last))],
            "main:  moved the file to new.txt, and changed it:
              - line 19
              - line 20
            and moved a part of it, in the same commit
            changed z.txt:
              + line 19
              + line 20
     alice: - line 5
",
        ),
    ];
    for layout in LAYOUTS {
        for (moved, expected) in cases {
            let f = Fixture::new(layout, &[("old.txt", BASE), ("z.txt", "z\n")]);
            let mine = text(&[(5, "alice")]);
            let own = f.commit("alice", "feat: five", &[("old.txt", Some(&mine))]);
            let moved = [&[("old.txt", None)][..], moved].concat();
            let main = f.main_gets("bob", "refactor: rename", &moved);
            for synced in [false, true] {
                if synced {
                    f.sync();
                }
                let said = f.conflicts(&[]);
                has(
                    &said,
                    &[
                        expected,
                        &format!("{main} \"refactor: rename\" (merged from bob)"),
                        &format!("{own} \"feat: five\""),
                        "old.txt: main moved it to new.txt. Put what you want of alice's change there, then: maw ws resolve alice --keep main old.txt\n",
                    ],
                );
                has_not(&said, &["line 4", "main deleted it", "z of bob"]);
                let json = f.json();
                assert_eq!(json["with_main"][0]["files"][0]["moved_to"], "new.txt");
            }
            // As it says.
            let both = text(&[(5, "both")]);
            std::fs::write(f.dir().join("new.txt"), &both).expect("write");
            f.repo
                .maw_ok(&["ws", "resolve", "alice", "--keep", "main", "old.txt"]);
            f.repo
                .git_in_workspace("alice", &["commit", "-qam", "fix: resolve"]);
            has(&f.conflicts(&[]), &["No conflicts found."]);
            assert_eq!(f.repo.read_file("alice", "new.txt"), Some(both));
            assert_eq!(f.repo.read_file("alice", "old.txt"), None);
        }
    }
}

/// One side has a file where the other has a directory. The commands keep what they
/// say.
#[test]
fn a_file_and_a_directory() {
    for layout in LAYOUTS {
        for keep in ["main", "alice"] {
            let f = Fixture::new(layout, &[("conf", "old\n"), ("x", "x\n")]);
            f.commit(
                "alice",
                "feat: alice",
                &[
                    ("conf", Some("old\nof alice\n")),
                    ("deep", Some("file of alice\n")),
                    ("up/one.txt", Some("one of alice\n")),
                ],
            );
            f.main_gets("carol", "refactor: no conf", &[("conf", None)]);
            let main = f.main_gets(
                "bob",
                "refactor: directories",
                &[
                    ("conf/main.toml", Some("conf of bob\n")),
                    ("deep/a/leaf.txt", Some("leaf\n")),
                    ("up", Some("file of bob\n")),
                ],
            );
            for synced in [false, true] {
                if synced {
                    f.sync();
                }
                let said = f.conflicts(&[]);
                has(
                    &said,
                    &[
                        &format!("{main} \"refactor: directories\" (merged from bob)"),
                        "   conf\n     main:  has a directory at conf, with\n            conf/main.toml\n     alice: + of alice\n",
                        "   deep\n     main:  has a directory at deep, with\n            deep/a/leaf.txt\n     alice: + file of alice\n",
                        "   up/one.txt\n     main:  has a file at up\n     alice: + one of alice\n",
                        "deep: at deep, main has a directory and alice a file. main's: maw ws resolve alice --keep main deep. alice's: --keep alice instead.",
                        "up/one.txt: at up, main has a file and alice a directory. main's: maw ws resolve alice --keep main up/one.txt. alice's: --keep alice instead.",
                    ],
                );
                has_not(&said, &["deleted", "- leaf", "did not find", "file of bob"]);
                let json = f.json();
                let files = &json["with_main"][0]["files"];
                assert_eq!(files[2]["kind"], "file_and_directory", "{json}");
                assert_eq!(files[2]["clash"], "up", "{json}");
                assert_eq!(json["conflict_count"], 3, "{json}");
            }
            // Another one is not compared, and that is said.
            f.create("dave");
            f.commit("dave", "feat: dave", &[("x", Some("dave\n"))]);
            let args = ["ws", "conflicts", "alice", "dave"];
            let said = f.repo.maw_ok(&args);
            has(&said, &["alice conflicts with main in 3 files"]);
            let json = f.repo.maw_ok(&[&args[..], &["--format", "json"]].concat());
            let json: Value = serde_json::from_str(&json).expect("json");
            assert_eq!(json["conflict_count"], 3, "{json}");
            for path in ["conf", "deep", "up/one.txt"] {
                let resolve = ["ws", "resolve", "alice", "--keep", keep, path];
                let said = f.repo.maw_ok(&resolve);
                let is_last = path == "up/one.txt";
                assert_eq!(said.contains("Still with conflict markers"), !is_last);
            }
            // With exactly the commit that it says, nothing is left behind.
            let resolved = f.conflicts(&[]);
            has(
                &resolved,
                &[
                    "not committed: conf, deep, up/one.txt\n",
                    "To commit: maw exec alice -- git commit -am",
                ],
            );
            f.repo
                .git_in_workspace("alice", &["commit", "-qam", "fix: resolve"]);
            assert_eq!(f.state()[1], "", "{layout:?} {keep}");
            has(&f.conflicts(&[]), &["No conflicts found."]);
            let read = |path: &str| f.repo.read_file("alice", path);
            if keep == "main" {
                assert_eq!(read("conf/main.toml").as_deref(), Some("conf of bob\n"));
                assert_eq!(read("deep/a/leaf.txt").as_deref(), Some("leaf\n"));
                assert_eq!(read("up").as_deref(), Some("file of bob\n"));
            } else {
                assert_eq!(read("conf").as_deref(), Some("old\nof alice\n"));
                assert_eq!(read("deep").as_deref(), Some("file of alice\n"));
                assert_eq!(read("up/one.txt").as_deref(), Some("one of alice\n"));
            }
        }
    }
}

/// main made a directory of a file, and the file is in it now.
#[test]
fn a_file_that_became_a_directory() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("deploy", BASE), ("x", "x\n")]);
        let mine = text(&[(5, "alice")]);
        f.commit("alice", "feat: five", &[("deploy", Some(&mine))]);
        f.main_gets("carol", "refactor: gone", &[("deploy", None)]);
        let moved = text(&[(9, "bob")]);
        f.main_gets(
            "bob",
            "refactor: a directory",
            &[
                ("deploy/run.sh", Some(&moved)),
                ("deploy/lib.sh", Some("lib\n")),
            ],
        );
        // Not moved in one commit: what is there is shown.
        let said = f.conflicts(&[]);
        has(
            &said,
            &[
                "main:  has a directory at deploy, with\n            deploy/lib.sh\n            deploy/run.sh\n",
            ],
        );

        let f = Fixture::new(layout, &[("deploy", BASE), ("x", "x\n")]);
        f.commit("alice", "feat: five", &[("deploy", Some(&mine))]);
        let main = f.main_gets(
            "bob",
            "refactor: a directory",
            &[
                ("deploy", None),
                ("deploy/run.sh", Some(&moved)),
                ("deploy/lib.sh", Some("lib\n")),
            ],
        );
        f.main_gets("carol", "feat: lib", &[("deploy/lib.sh", Some("more\n"))]);
        for synced in [false, true] {
            if synced {
                f.sync();
            }
            let said = f.conflicts(&[]);
            has(
                &said,
                &[
                    &format!("{main} \"refactor: a directory\" (merged from bob)"),
                    "main:  moved the file to deploy/run.sh, and changed it:\n              - line 9\n              + bob\n",
                    "deploy: main moved it to deploy/run.sh, and has a directory at deploy. First take that: maw ws resolve alice --keep main deploy. alice's change is not in there yet, also if maw says that all is resolved: put it into deploy/run.sh.",
                ],
            );
            has_not(
                &said,
                &["has a directory at deploy, with", "deleted", "markers are"],
            );
        }
        // As it says.
        f.repo
            .maw_ok(&["ws", "resolve", "alice", "--keep", "main", "deploy"]);
        let both = text(&[(5, "alice"), (9, "bob")]);
        std::fs::write(f.dir().join("deploy/run.sh"), &both).expect("write");
        f.repo
            .git_in_workspace("alice", &["commit", "-qam", "fix: resolve"]);
        has(&f.conflicts(&[]), &["No conflicts found."]);
        let read = |path: &str| f.repo.read_file("alice", path);
        assert_eq!(read("deploy/run.sh"), Some(both), "{layout:?}");
        assert_eq!(read("deploy/lib.sh").as_deref(), Some("more\n"));
    }
}

/// The name of a file cannot look like a line of the text, and the commands with it
/// work.
#[test]
fn names_with_control_characters() {
    let [forged, red] = ["it's\n2. forged.txt", "e\u{1b}[31mred.txt"];
    let f = Fixture::new(
        Layout::Consolidated,
        &[(forged, "old\n"), (red, "old\n"), ("x", "x\n")],
    );
    let mine = [(forged, Some("alice\n")), (red, Some("alice\n"))];
    f.commit("alice", "feat: alice", &mine);
    let theirs = [
        (forged, None),
        (red, Some("bob\n")),
        ("new\n3. one", Some("n\n")),
    ];
    f.main_gets("bob", "feat: bob", &theirs);
    for synced in [false, true] {
        if synced {
            f.sync();
        }
        let resolve = "maw ws resolve alice --keep main $'it\\'s\\0122. forged.txt'";
        for args in [&[][..], &["--file", forged]] {
            let said = f.conflicts(args);
            has(
                &said,
                &["it's\\n2. forged.txt", "added new\\n3. one", resolve],
            );
            has_not(&said, &["\n2. forged", "\n3. one", "\u{1b}"]);
        }
        has(&f.conflicts(&[]), &["e\\u{1b}[31mred.txt:"]);
        assert_eq!(f.json()["with_main"][0]["files"][1]["path"], forged);
    }
    let shell = |command: &str| {
        let out = std::process::Command::new("bash")
            .args(["-c", command])
            .output()
            .expect("bash");
        String::from_utf8(out.stdout).expect("text")
    };
    let quoted = "$'it\\'s\\0122. forged.txt'";
    assert_eq!(shell(&format!("printf %s {quoted}")), forged);
}

/// A side that changed how all lines end is told so.
#[test]
fn line_ends_are_told() {
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let f = Fixture::new(
        Layout::Consolidated,
        &[
            ("only.txt", &text(&[])),
            ("too.txt", &text(&[])),
            ("last.txt", "a\nb"),
        ],
    );
    let mine = text(&[(5, "alice")]);
    let mine = [
        ("only.txt", Some(mine.as_str())),
        ("too.txt", Some(&mine)),
        ("last.txt", Some("a\nB")),
    ];
    f.commit("alice", "feat: alice", &mine);
    let theirs = [crlf(&text(&[])), crlf(&text(&[(5, "bob")]))];
    let theirs = [
        ("only.txt", Some(theirs[0].as_str())),
        ("too.txt", Some(&theirs[1])),
        ("last.txt", Some("a\nb\n")),
    ];
    f.main_gets("bob", "feat: bob", &theirs);
    let said = f.conflicts(&[]);
    let ends = "            and all lines of the file end with CRLF now\n";
    let own = "     alice: - line 5\n            + alice\n";
    has(
        &said,
        &[
            &format!("     main:  changed only how lines end\n{ends}{own}"),
            &format!("     main:  - line 5\n            + bob\n{ends}{own}"),
            "     main:  changed only how lines end\n     alice: - b\n            + B\n",
        ],
    );
}

/// A long file is shown as a whole, and its conflict is resolved like any other.
#[test]
fn a_file_that_is_too_long() {
    let long = |who: &str| {
        format!(
            "{who}\n{}",
            format!("{}\n", "x".repeat(4_399)).repeat(1_000)
        )
    };
    let f = Fixture::new(Layout::Consolidated, &[("long.txt", &long("old"))]);
    f.commit(
        "alice",
        "feat: alice",
        &[("long.txt", Some(&long("alice")))],
    );
    f.main_gets("bob", "feat: bob", &[("long.txt", Some(&long("bob")))]);
    for synced in [false, true] {
        if synced {
            f.sync();
        }
        let said = f.conflicts(&[]);
        has(
            &said,
            &[
                "   long.txt, too long to compare line by line\n     main:  changed it, 4400.0 kB now\n     alice: changed it, 4400.0 kB now\n",
                "     Between the markers are main's version",
            ],
        );
        let json = f.json();
        let file = &json["with_main"][0]["files"][0];
        assert_eq!(file["too_long"], true);
        assert_eq!(file["places"], json!([]));
    }
}

/// th-21lknw: a path is the name of a file, not a pattern. Only what was resolved gets
/// into the index or a commit.
#[test]
fn a_file_called_star() {
    for layout in LAYOUTS {
        for is_last in [false, true] {
            let f = Fixture::new(layout, &[("other.txt", "base\n"), ("tracked.txt", "t\n")]);
            let own = [("*/child", Some("alice\n")), ("other.txt", Some("alice\n"))];
            let main = [("*", Some("bob\n")), ("other.txt", Some("bob\n"))];
            let n = if is_last { 1 } else { 2 };
            f.commit("alice", "feat: alice", &own[..n]);
            f.main_gets("bob", "feat: bob", &main[..n]);
            f.sync();
            f.repo.add_file("alice", "private.env", "SECRET\n");
            f.repo.add_file("alice", "tracked.txt", "edited\n");
            f.repo
                .maw_ok(&["ws", "resolve", "alice", "--keep", "main", "*/child"]);
            let git = |args: &[&str]| f.repo.git_in_workspace("alice", args);
            assert_eq!(f.repo.read_file("alice", "*").as_deref(), Some("bob\n"));
            let status = git(&["status", "--porcelain"]);
            has(&status, &["?? private.env\n", " M tracked.txt\n"]);
            if is_last {
                assert_eq!(
                    git(&["show", "--name-only", "--format=", "HEAD"]),
                    "*\n*/child\n"
                );
            } else {
                has(&status, &["A  *\n", "D  */child\n"]);
            }
        }
    }
}

/// The fields of before stay, and `with_main` has the rest. The same files as in the
/// text, also if the merge engine alone would find more.
#[test]
fn json_has_the_same_files() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", BASE), ("next.txt", BASE)]);
        let own = f.commit(
            "alice",
            "feat: alice",
            &[
                ("a.txt", Some(&text(&[(5, "alice")]))),
                // Next to the line that main changes: that merges.
                ("next.txt", Some(&text(&[(6, "six of alice")]))),
            ],
        );
        let main = f.main_gets(
            "bob",
            "fix: bob",
            &[
                ("a.txt", Some(&text(&[(5, "bob")]))),
                ("next.txt", Some(&text(&[(5, "five of bob")]))),
            ],
        );
        for synced in [false, true] {
            if synced {
                f.sync();
            }
            let said = f.conflicts(&[]);
            has(&said, &["in 1 file: a.txt\n"]);
            let json = f.json();
            assert_eq!(json["status"], "conflict_state", "{json}");
            assert_eq!(json["workspaces"], json!(["alice"]), "{json}");
            assert_eq!(json["has_conflicts"], true, "{json}");
            assert_eq!(json["conflict_count"], 1, "{json}");
            let entries = json["conflicts"].as_array().expect("conflicts");
            assert!(entries.iter().all(|e| e["path"] == "a.txt"), "{json}");
            let next = if synced {
                "maw ws resolve alice --list"
            } else {
                "maw ws sync alice"
            };
            assert_eq!(json["to_fix"], next, "{json}");
            has(
                json["message"].as_str().expect("message"),
                &["alice: 1 file(s) conflict with main: a.txt"],
            );
            let view = &json["with_main"][0];
            assert_eq!(view["workspace"], "alice", "{json}");
            assert_eq!(view["path"], f.dir().display().to_string(), "{json}");
            assert_eq!(view["synced"], synced, "{json}");
            let file = &view["files"][0];
            assert_eq!(file["kind"], "text", "{json}");
            let place = &file["places"][0];
            assert_eq!(place["base"], json!(["line 5"]), "{json}");
            assert_eq!(place["main"]["lines"], json!(["bob"]), "{json}");
            assert_eq!(place["workspace"]["lines"], json!(["alice"]), "{json}");
            let commit = |side: &str| place[side]["commits"][0].clone();
            let id = |side: &str| commit(side)["id"].as_str().expect("id")[..7].to_owned();
            assert_eq!([id("main"), id("workspace")], [&*main, &*own], "{json}");
            assert_eq!(commit("main")["merged_from"], "bob", "{json}");
            assert_eq!(commit("workspace")["subject"], "feat: alice", "{json}");
        }
    }
}

/// More than one workspace: each with main, and what they have with each other.
#[test]
fn conflicts_between_workspaces_are_shown_too() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", BASE), ("b.txt", BASE)]);
        f.create("dave");
        let edit = |ws: &str, files: &[(&str, usize)]| {
            for (file, line) in files {
                f.commit(ws, ws, &[(file, Some(&text(&[(*line, ws)])))]);
            }
        };
        edit("alice", &[("a.txt", 5), ("b.txt", 9)]);
        edit("dave", &[("b.txt", 9)]);
        let args = ["ws", "conflicts", "alice", "dave"];

        // Only with each other: also no failure.
        let said = f.repo.maw_ok(&args);
        has(&said, &["b.txt", "alice", "dave"]);
        has_not(&said, &["a.txt", "with main"]);

        f.main_gets("bob", "fix", &[("a.txt", Some(&text(&[(5, "bob")])))]);
        let said = f.repo.maw_ok(&args);
        has(
            &said,
            &[
                "alice conflicts with main in 1 file: a.txt\n",
                "The workspaces also conflict with each other:",
                "b.txt",
                "First resolve the conflicts with main. For these then: maw ws conflicts alice dave",
            ],
        );
        let json = f.repo.maw_ok(&[&args[..], &["--format", "json"]].concat());
        let json: Value = serde_json::from_str(&json).expect("json");
        assert_eq!(json["conflict_count"], 2, "{json}");
        let views = json["with_main"].as_array().expect("with_main");
        assert_eq!(views.len(), 1, "{json}");

        edit("dave", &[("a.txt", 5)]);
        let said = f.repo.maw_ok(&args);
        has(
            &said,
            &["alice conflicts with main", "dave conflicts with main"],
        );
    }
}

/// A sync refuses uncommitted changes, so to commit them is the first step.
#[test]
fn uncommitted_changes_are_the_first_step() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", BASE), ("b.txt", BASE)]);
        f.commit("alice", "feat", &[("a.txt", Some(&text(&[(5, "alice")])))]);
        f.main_gets("bob", "fix", &[("a.txt", Some(&text(&[(5, "bob")])))]);
        f.repo
            .add_file("alice", "a.txt", &format!("new\n{}", text(&[(5, "alice")])));
        f.repo.add_file("alice", "new.txt", "new\n");
        let before = f.state();
        let out = f.repo.maw_raw(&["ws", "conflicts", "alice"]);
        assert!(out.status.success());
        let said = String::from_utf8_lossy(&out.stdout);
        // Where the line is on disk now.
        has(
            &said,
            &[
                "a.txt:6\n",
                "  1. Commit what is not committed (a.txt, new.txt): maw exec alice -- git add -A && maw exec alice -- git commit",
                "  2. maw ws sync alice\n",
                "  3. Edit the files",
            ],
        );
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{layout:?}");
        assert_eq!(f.state(), before, "{layout:?}");
        let uncommitted = &f.json()["with_main"][0]["uncommitted"];
        assert_eq!(*uncommitted, json!(["a.txt", "new.txt"]), "{layout:?}");
    }
}

/// Uncommitted changes that an advance could not merge.
#[test]
fn conflicts_of_an_advance_are_shown() {
    for layout in LAYOUTS {
        for main_deletes in [true, false] {
            let f = Fixture::new(layout, &[("a.txt", BASE), ("b.txt", BASE)]);
            f.repo
                .maw_ok(&["ws", "create", "p", "--from", "main", "--persistent"]);
            f.repo.add_file("p", "a.txt", &text(&[(5, "of p")]));
            let theirs = text(&[(5, "bob")]);
            let theirs = (!main_deletes).then_some(theirs.as_str());
            f.main_gets("bob", "fix", &[("a.txt", theirs)]);
            f.repo.maw_fails(&["ws", "advance", "p"]);
            let said = f.repo.maw_ok(&["ws", "conflicts", "p"]);
            let json = f.repo.maw_ok(&["ws", "conflicts", "p", "--format", "json"]);
            let json: Value = serde_json::from_str(&json).expect("json");
            assert_eq!(json["conflict_count"], 1, "{json}");
            assert_eq!(json["to_fix"], "maw ws resolve p --list", "{json}");
            let view = &json["with_main"][0];
            if main_deletes {
                has(
                    &said,
                    &[
                        "Uncommitted changes in p conflict with main in 1 file, since maw ws advance:\n",
                        "a.txt",
                        "maw ws resolve p --accept-current -- a.txt",
                    ],
                );
                has_not(&said, &["in 0 files", "To resolve:"]);
                assert_eq!(view["advance"], json!(["a.txt"]), "{json}");
            } else {
                // The file has markers with both sides.
                has(&said, &["p conflicts with main in 1 file: a.txt\n"]);
                assert_eq!(view["unrecorded"], json!(["a.txt"]), "{json}");
                let list = f.repo.maw_ok(&["ws", "resolve", "p", "--list"]);
                has(
                    &list,
                    &["maw ws resolve p --keep main    # keep main's version"],
                );
                f.repo
                    .maw_ok(&["ws", "resolve", "p", "--keep", "main", "a.txt"]);
                let expected = text(&[(5, "bob")]);
                assert_eq!(f.repo.read_file("p", "a.txt"), Some(expected));
            }
        }
    }
}

/// The text of a conflict without a record of it.
#[test]
fn a_conflict_without_a_record_is_named() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", BASE)]);
        f.commit("alice", "feat", &[("a.txt", Some(&text(&[(5, "alice")])))]);
        f.main_gets("bob", "fix", &[("a.txt", Some(&text(&[(5, "bob")])))]);
        f.sync();
        let records = f.repo.manifold_dir().join("artifacts/ws/alice");
        for file in ["conflict-tree.json", "rebase-conflicts.json"] {
            let _ = std::fs::remove_file(records.join(file));
        }
        assert!(f.repo.read_conflict_tree_sidecar("alice").is_none());
        let said = f.conflicts(&[]);
        has(
            &said,
            &[
                "alice conflicts with main in 1 file: a.txt\n",
                "What maw knows of these is only the conflict text in them: a.txt\n",
                "  1. Edit the files",
            ],
        );
        assert_eq!(f.json()["conflict_count"], 1);
    }
}

/// A workspace can be called `main`.
#[test]
fn a_workspace_called_main() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("p", "\0")]);
        f.create("main");
        f.commit("main", "feat", &[("p", Some("\0feat"))]);
        f.main_gets("bob", "fix", &[("p", Some("\0fix, longer"))]);
        let said = f.repo.maw_ok(&["ws", "conflicts", "main"]);
        has(
            &said,
            &[
                "main:      changed it, 12 bytes now",
                "workspace: changed it, 5 bytes now",
                "maw ws resolve main --keep epoch p (or --keep main)",
            ],
        );
        f.repo.maw_ok(&["ws", "sync", "main"]);
        f.repo
            .maw_ok(&["ws", "resolve", "main", "--keep", "epoch", "p"]);
        assert_eq!(
            f.repo.read_file("main", "p").as_deref(),
            Some("\0fix, longer")
        );
    }
}

/// What is in files and commit messages does not control the terminal, and a line
/// that looks like a marker is not one.
#[test]
fn text_of_files_is_only_shown() {
    for layout in LAYOUTS {
        let f = Fixture::new(layout, &[("a.txt", BASE)]);
        let odd = "\u{1b}]0;title\u{7}\u{1b}[31mred\r\n<<<<<<< main (current)\n=======";
        f.commit(
            "alice",
            "feat: \u{1b}[2Jclear",
            &[("a.txt", Some(&text(&[(5, odd)])))],
        );
        f.main_gets("bob", "fix", &[("a.txt", Some(&text(&[(5, "bob")])))]);
        for synced in [false, true] {
            if synced {
                f.sync();
            }
            for args in [&[][..], &["--file", "a.txt"]] {
                let said = f.conflicts(args);
                let controls = said.chars().filter(|c| c.is_control() && *c != '\n');
                assert_eq!(controls.count(), 0, "{said:?}");
                has(&said, &["\\u{1b}[31mred", "clear", "+ bob\n"]);
            }
        }
    }
}

/// git runs commands that its config names, for example to compare binary files as
/// text. To show a conflict runs none of them.
#[test]
fn no_command_from_the_config_runs() {
    for layout in LAYOUTS {
        let attributes = "*.txt diff=odd\n";
        let f = Fixture::new(layout, &[("a.txt", BASE), (".gitattributes", attributes)]);
        for n in [5, 6] {
            let edit = text(&[(5, "five"), (n, "alice")]);
            f.commit("alice", "feat", &[("a.txt", Some(&edit))]);
        }
        for (from, line) in [("bob", "one"), ("carol", "two")] {
            let edit = text(&[(5, line), (6, "six")]);
            f.main_gets(from, "fix", &[("a.txt", Some(&edit))]);
        }
        let ran = f.repo.root().join("ran");
        let command = format!("touch '{}'; cat", ran.display());
        for key in ["diff.odd.textconv", "diff.odd.command", "diff.external"] {
            f.repo
                .git(&["config", key, &format!("sh -c \"{command}\"")]);
        }
        f.repo.git(&["config", "log.showSignature", "true"]);
        f.repo.git(&["config", "gpg.program", "/nonexistent"]);
        let said = f.conflicts(&[]);
        has(&said, &["(merged from carol)", "+ two\n", "+ alice\n"]);
        assert!(!ran.exists(), "{layout:?}");
        // The command does run if git is asked the usual way.
        let _ = manifold_common::git_raw(&f.dir(), &["blame", "a.txt"]);
        assert!(ran.exists(), "{layout:?}");
    }
}
