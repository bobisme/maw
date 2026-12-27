//! bn-21c4l: an open conflict stays open until the file itself says otherwise,
//! wherever the file is; and its text never gets into main.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};
use std::path::PathBuf;

/// Names that a walk of the workspace skips, or that git prints in quotes.
const PATHS: [&str; 6] = [
    "src/a.txt",
    ".github/a.yml",
    "pkg/target/a.txt",
    "node_modules/a.js",
    ".env",
    "d\u{e9} b/\"q\" a.txt",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    MainDeletes,
    SideDeletes,
    SameLine,
    Binary,
    BothAdd,
}

const KINDS: [Kind; 5] = [
    Kind::MainDeletes,
    Kind::SideDeletes,
    Kind::SameLine,
    Kind::Binary,
    Kind::BothAdd,
];

struct Fixture {
    repo: TestRepo,
    root: PathBuf,
    path: &'static str,
}

fn text(line: &str) -> Vec<u8> {
    format!("1\n2\n3\n4\n{line}\n6\n7\n8\n9\n").into_bytes()
}

impl Fixture {
    /// `side` is synced and has an open conflict with main at `path`.
    fn new(layout: Layout, path: &'static str, kind: Kind) -> Self {
        let repo = TestRepo::with_layout(layout);
        let root = repo.workspace_path("default");
        git_ok(&root, &["switch", "-q", "main"]);
        let f = Self { repo, root, path };
        let binary = |s: &str| [b"\0\x01\x02", s.as_bytes()].concat();
        let version = |line: &str| match kind {
            Kind::Binary => binary(line),
            _ => text(line),
        };
        if kind == Kind::BothAdd {
            std::fs::write(f.root.join("other"), "other\n").expect("write");
        } else {
            f.write("default", Some(&version("5")));
        }
        f.commit("default");
        f.repo.maw_ok(&["epoch", "sync"]);
        for ws in ["one", "side"] {
            f.repo.maw_ok(&["ws", "create", ws, "--from", "main"]);
            let deletes = match kind {
                Kind::MainDeletes => ws == "one",
                Kind::SideDeletes => ws == "side",
                _ => false,
            };
            let changed = version(ws);
            f.write(ws, (!deletes).then_some(&changed));
            f.commit(ws);
        }
        f.repo
            .maw_ok(&["ws", "merge", "one", "--destroy", "--message", "one"]);
        f.maw(&["ws", "sync", "side"]);
        f
    }

    fn write(&self, ws: &str, content: Option<&[u8]>) {
        let path = self.repo.workspace_path(ws).join(self.path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        match content {
            Some(content) => std::fs::write(path, content).expect("write"),
            None => std::fs::remove_file(path).expect("remove"),
        }
    }

    fn commit(&self, ws: &str) {
        self.repo.git_in_workspace(ws, &["add", "-A", "-f"]);
        self.repo.git_in_workspace(ws, &["commit", "-qm", ws]);
    }

    fn maw(&self, args: &[&str]) -> (bool, String) {
        let out = self.repo.maw_raw(args);
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    }

    /// Everything that reads the state, and so could clear it.
    fn look(&self) {
        for args in [
            &["ws", "status"][..],
            &["ws", "list"],
            &["status"],
            &["ws", "conflicts", "side"],
            &["ws", "resolve", "side", "--list"],
            &["exec", "side", "--", "true"],
            &["ws", "sync", "side"],
        ] {
            let _ = self.maw(args);
        }
    }

    fn refuses(&self, what: &str) {
        let main = git_ok(&self.root, &["rev-parse", "main"]);
        for more in [&[][..], &["--force"], &["--check"]] {
            let args = [&["ws", "merge", "side", "--message", "side"], more].concat();
            let (ok, said) = self.maw(&args);
            assert!(!ok, "{what} {more:?}: {said}");
            assert_eq!(git_ok(&self.root, &["rev-parse", "main"]), main, "{what}");
        }
    }

    fn merges(&self, what: &str) {
        let args = ["ws", "merge", "side", "--message", "side"];
        let (ok, said) = self.maw(&args);
        // Taking all of main's version leaves nothing to merge.
        assert!(ok || said.contains("Nothing to merge"), "{what}: {said}");
        let tree = git_ok(&self.root, &["ls-tree", "-r", "--name-only", "-z", "main"]);
        for file in tree.split('\0').filter(|f| !f.is_empty()) {
            let content = manifold_common::git_raw(&self.root, &["show", &format!("main:{file}")]);
            let content = String::from_utf8_lossy(&content.stdout).into_owned();
            let marked = |l: &str| l.starts_with("<<<<<<<") || l.contains(" conflict at ");
            assert!(!content.lines().any(marked), "{what}, {file}: {content}");
        }
    }
}

fn all(paths: &[&'static str], mut check: impl FnMut(Layout, &'static str, Kind, &str)) {
    for layout in Layout::ALL {
        for &path in paths {
            for kind in KINDS {
                let what = format!("{}, {path}, {kind:?}", layout.label());
                check(layout, path, kind, &what);
            }
        }
    }
}

#[test]
fn an_open_conflict_is_not_merged() {
    all(&PATHS, |layout, path, kind, what| {
        let f = Fixture::new(layout, path, kind);
        f.look();
        let (_, status) = f.maw(&["ws", "list"]);
        assert!(status.contains("conflicted"), "{what}: {status}");
        f.refuses(what);

        // Nor without the record, by what is in the file.
        let record = f.repo.manifold_dir().join("artifacts/ws/side");
        std::fs::remove_dir_all(record).expect("remove the record");
        f.refuses(&format!("{what}, no record"));
    });
}

#[test]
fn it_can_be_resolved_with_maw() {
    all(&[PATHS[1], PATHS[5]], |layout, path, kind, what| {
        for keep in ["side", "epoch"] {
            let f = Fixture::new(layout, path, kind);
            f.look();
            let (ok, said) = f.maw(&["ws", "resolve", "side", "--keep", keep]);
            assert!(ok, "{what}: {said}");
            f.merges(&format!("{what}, keep {keep}"));
        }
    });
}

#[test]
fn it_can_be_resolved_by_hand() {
    all(&[PATHS[1], PATHS[5]], |layout, path, kind, what| {
        for content in [Some(&b"mine\n"[..]), None] {
            let f = Fixture::new(layout, path, kind);
            f.look();
            f.write("side", content);
            f.commit("side");
            f.merges(&format!("{what}, by hand"));
            let merged = manifold_common::git_raw(&f.root, &["show", &format!("main:{path}")]);
            assert_eq!(merged.status.success(), content.is_some(), "{what}");
        }
    });
}

/// A resolution that removes the markers the file had before, and forgets those
/// of the conflict. Also if they are the same.
#[test]
fn a_forgotten_marker_does_not_pass_as_an_old_one() {
    let markers =
        "<<<<<<< epoch (current)\n||||||| base\n=======\n>>>>>>> side (workspace changes)\n";
    // The very conflict that the sync writes below.
    let same = "<<<<<<< epoch (current)\ntwo\n||||||| base\n5\n=======\nside\n>>>>>>> side (workspace changes)\n";
    for own in ["<<<<<<< fixture\n", markers, same] {
        for layout in Layout::ALL {
            for committed in [true, false] {
                let f = Fixture::new(layout, "tests/fixture.txt", Kind::SameLine);
                f.write("side", Some(&text("side")));
                f.commit("side");
                f.merges("a plain file first");
                f.write("default", Some(format!("{own}4\n5\n").as_bytes()));
                f.commit("default");
                for ws in ["two", "side"] {
                    f.maw(&["ws", "destroy", ws, "--force"]);
                    f.repo.maw_ok(&["ws", "create", ws, "--from", "main"]);
                    f.write(ws, Some(format!("{own}4\n{ws}\n").as_bytes()));
                    f.commit(ws);
                }
                f.repo
                    .maw_ok(&["ws", "merge", "two", "--destroy", "--message", "two"]);
                f.maw(&["ws", "sync", "side"]);
                let path = f.repo.workspace_path("side").join(f.path);
                let conflict = std::fs::read_to_string(&path).expect("read");
                let (_, body) = conflict.split_once("\n\n").expect("header");
                let left = body.replacen(own, "", 1);
                assert_eq!(left.matches("<<<<<<<").count(), 1, "{left}");
                f.write("side", Some(left.as_bytes()));
                if committed {
                    f.commit("side");
                }
                f.look();
                let what = format!("{}, committed: {committed}, {own}", layout.label());
                f.refuses(&what);

                // With the old ones and without the conflict it is resolved.
                f.write("side", Some(format!("{own}4\nboth\n").as_bytes()));
                f.commit("side");
                let mut merge = vec!["ws", "merge", "side", "--message", "side"];
                if own.contains(">>>>>>>") {
                    // Nobody can tell the old text from that of the sync. It is
                    // resolved with a commit that has neither.
                    f.refuses(&what);
                    f.write("side", Some(b"4\nboth\n"));
                    f.commit("side");
                    f.look();
                    f.write("side", Some(format!("{own}4\nboth\n").as_bytes()));
                    f.commit("side");
                } else {
                    // Nobody can tell where this one ends, and the text below it
                    // has changed: maw asks.
                    let (ok, said) = f.maw(&merge);
                    assert!(!ok && said.contains("--force"), "{what}: {said}");
                    merge.push("--force");
                }
                let (ok, said) = f.maw(&merge);
                assert!(ok, "{what}: {said}");
            }
        }
    }
}

/// Every line of a conflict that is left behind keeps it open, with `--force`
/// too.
#[test]
fn no_rest_of_a_conflict_is_merged() {
    for kind in [Kind::MainDeletes, Kind::SideDeletes, Kind::SameLine] {
        let f = Fixture::new(Layout::Consolidated, "src/a.txt", kind);
        let path = f.repo.workspace_path("side").join(f.path);
        let conflict = std::fs::read_to_string(path).expect("read");
        let markers = |l: &&str| ["<<<<<<<", "|||||||", ">>>>>>>"].contains(&&l[..l.len().min(7)]);
        let markers: Vec<&str> = conflict.lines().filter(markers).collect();
        assert_eq!(markers.len(), 3, "{conflict}");
        for marker in markers {
            for end in ["\n", "\r\n"] {
                f.write(
                    "side",
                    Some(format!("x{end}{marker}{end}y{end}").as_bytes()),
                );
                f.commit("side");
                f.look();
                f.refuses(&format!("{kind:?}, {marker}, {end:?}"));
            }
        }
    }
}

/// Markers that are content of the file, as in a test of a merge tool, do not
/// keep a conflict open; one more does.
#[test]
fn markers_that_the_file_had_before_do_not_count() {
    let own = "<<<<<<< a\n1\n=======\n2\n>>>>>>> b\n";
    for layout in Layout::ALL {
        let f = Fixture::new(layout, "tests/fixture.txt", Kind::SameLine);
        f.write("side", Some(&text("side")));
        f.commit("side");
        f.merges("a plain file first");

        f.write("default", Some(own.as_bytes()));
        f.commit("default");
        for ws in ["two", "three"] {
            f.repo.maw_ok(&["ws", "create", ws, "--from", "main"]);
            f.write(ws, Some(format!("{ws}\n{own}").as_bytes()));
            f.commit(ws);
        }
        f.repo
            .maw_ok(&["ws", "merge", "two", "--destroy", "--message", "two"]);
        f.maw(&["ws", "sync", "three"]);
        let merge = ["ws", "merge", "three", "--message", "three"];
        assert!(!f.maw(&merge).0, "open");
        f.write("three", Some(format!("both\n{own}").as_bytes()));
        f.commit("three");
        let (ok, said) = f.maw(&merge);
        assert!(ok, "{}: {said}", layout.label());
    }
}
