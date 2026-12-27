//! bn-1c0yx: a workspace with an open conflict is synced as often as main
//! moves. The conflict is always the one between its own change and main as it is
//! now, and it is gone if main stops disagreeing.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok, git_raw};
use std::collections::BTreeMap;
use std::path::PathBuf;

struct Fixture {
    repo: TestRepo,
    root: PathBuf,
}

fn text(line5: &str) -> String {
    format!("1\n2\n3\n4\n{line5}\n6\n7\n8\n9\n")
}

fn markers(content: &str) -> usize {
    content.lines().filter(|l| l.starts_with("<<<<<<<")).count()
}

impl Fixture {
    /// `side` and `twin` have the same two commits: line 5 of a.txt, twice, and
    /// a new file.
    fn new(layout: Layout) -> Self {
        let f = Self::empty(layout);
        f.write("side", "a.txt", Some(&text("side 1")));
        f.commit("side", "side 1");
        f.write("side", "a.txt", Some(&text("side 2")));
        f.write("side", "mine.txt", Some("mine\n"));
        f.commit("side", "side 2");
        f.twin();
        f
    }

    fn empty(layout: Layout) -> Self {
        let repo = TestRepo::with_layout(layout);
        let root = repo.workspace_path("default");
        git_ok(&root, &["switch", "-q", "main"]);
        let f = Self { repo, root };
        // Not the same content: maw takes that for a rename.
        f.write("default", "a.txt", Some(&text("5")));
        f.write("default", "b.txt", Some(&text("b")));
        f.commit("default", "base");
        f.repo.maw_ok(&["epoch", "sync"]);
        f.maw_ok(&["ws", "create", "side", "--from", "main"]);
        f.maw_ok(&["ws", "create", "twin", "--from", "main"]);
        f
    }

    /// Give `twin` the commits of `side`.
    fn twin(&self) {
        let head = self.head("side");
        let twin = self.repo.workspace_path("twin");
        git_ok(&twin, &["checkout", "-q", "--detach", &head]);
    }

    fn write(&self, ws: &str, path: &str, content: Option<&str>) {
        let path = self.repo.workspace_path(ws).join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        match content {
            Some(content) => std::fs::write(path, content).expect("write"),
            None => std::fs::remove_file(path).expect("remove"),
        }
    }

    fn read(&self, ws: &str, path: &str) -> Option<String> {
        let bytes = std::fs::read(self.repo.workspace_path(ws).join(path)).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn commit(&self, ws: &str, message: &str) {
        self.repo.git_in_workspace(ws, &["add", "-A"]);
        self.repo.git_in_workspace(ws, &["commit", "-qm", message]);
    }

    /// Somebody else's workspace is merged.
    fn main_has(&self, path: &str, content: Option<&str>) {
        self.maw_ok(&["ws", "create", "other", "--from", "main"]);
        self.write("other", path, content);
        self.commit("other", "other");
        self.maw_ok(&["ws", "merge", "other", "--destroy", "--message", "other"]);
    }

    fn head(&self, ws: &str) -> String {
        let head = git_ok(&self.repo.workspace_path(ws), &["rev-parse", "HEAD"]);
        head.trim().to_owned()
    }

    fn maw(&self, args: &[&str]) -> (bool, String) {
        let out = self.repo.maw_raw(args);
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    }

    fn maw_ok(&self, args: &[&str]) -> String {
        let (ok, said) = self.maw(args);
        assert!(ok, "maw {args:?}: {said}");
        said
    }

    fn sync(&self, ws: &str) -> String {
        self.maw_ok(&["ws", "sync", ws])
    }

    /// The files of each commit that main does not have, newest first. The name
    /// of the workspace is in the markers.
    fn trees(&self, ws: &str) -> Vec<BTreeMap<String, String>> {
        let dir = self.repo.workspace_path(ws);
        let commits = git_ok(&dir, &["rev-list", "--topo-order", "HEAD", "^main"]);
        let files = |commit: &str| {
            let list = git_ok(&dir, &["ls-tree", "-r", "-z", "--name-only", commit]);
            let files = list.split('\0').filter(|f| !f.is_empty()).map(|file| {
                let blob = git_raw(&dir, &["show", &format!("{commit}:{file}")]).stdout;
                let blob = String::from_utf8_lossy(&blob).replace("twin", "side");
                (file.to_owned(), blob)
            });
            files.collect()
        };
        commits.lines().map(files).collect()
    }

    /// `side`, synced after every change of main, is as `twin` is after one sync.
    fn is_as_after_one_sync(&self, what: &str) {
        self.sync("twin");
        assert_eq!(self.trees("side"), self.trees("twin"), "{what}");
        let open = |ws: &str| {
            let (_, said) = self.maw(&["ws", "sync", ws, "--format", "json"]);
            let json = &said[said.find('{').expect("JSON")..=said.rfind('}').expect("JSON")];
            let json: serde_json::Value = serde_json::from_str(json).expect("JSON");
            json["conflicted_paths"].clone()
        };
        assert_eq!(open("side"), open("twin"), "{what}");
        self.maw_ok(&["ws", "sync", "twin", "--undo"]);
    }

    /// The same new commit in `side`, which can have an open conflict, and in
    /// `twin`, which has not been synced.
    fn commit_on_top(&self, path: &str, content: Option<&str>) {
        for ws in ["side", "twin"] {
            self.write(ws, path, content);
            self.commit(ws, &format!("on top: {path}"));
        }
    }

    /// The refs that keep the original commits.
    fn tables(&self) -> Vec<String> {
        let refs = [
            "for-each-ref",
            "--format=%(refname)",
            "refs/manifold/conflicts",
        ];
        let refs = git_ok(&self.root, &refs);
        refs.lines().map(ToOwned::to_owned).collect()
    }

    /// Forget everything that nothing leads to: what maw keeps for some time,
    /// what git keeps for some time, the objects, and what maw has about these.
    fn forget(&self) -> String {
        git_ok(&self.root, &["reflog", "expire", "--expire=all", "--all"]);
        self.forget_but_reflogs()
    }

    fn forget_but_reflogs(&self) -> String {
        let gc = [
            "gc",
            "--recovery-snapshots",
            "--older-than",
            "0",
            "--include-live",
            "--force",
        ];
        self.maw_ok(&gc);
        git_ok(&self.root, &["gc", "-q", "--prune=now"]);
        self.maw_ok(&gc)
    }

    fn conflicted(&self, ws: &str) -> bool {
        let list = self.maw_ok(&["ws", "list"]);
        let mut lines = list.lines().filter(|l| l.starts_with(ws));
        lines.next().expect("listed").contains("conflicted")
    }

    /// `side` cannot be merged, and that changes nothing.
    fn is_not_merged(&self) -> String {
        let main = git_ok(&self.root, &["rev-parse", "main"]);
        let mut all = String::new();
        for more in [&[][..], &["--force"], &["--check"]] {
            let args = [&["ws", "merge", "side", "--message", "side"], more].concat();
            let (ok, said) = self.maw(&args);
            assert!(!ok, "{more:?}: {said}");
            assert_eq!(git_ok(&self.root, &["rev-parse", "main"]), main);
            all += &said;
        }
        all
    }
}

fn both(check: impl Fn(Fixture)) {
    for layout in Layout::ALL {
        println!("{}", layout.label());
        check(Fixture::new(layout));
    }
}

#[test]
fn any_number_of_syncs_gives_the_conflict_of_one() {
    both(|f| {
        for (n, step) in ["one", "two", "three"].into_iter().enumerate() {
            f.main_has("a.txt", Some(&text(step)));
            // It says so before the sync, with the age of the conflict.
            let said = f.maw_ok(&["exec", "side", "--", "true"]);
            let since = if n == 0 {
                "since 1 merge ago".to_owned()
            } else {
                format!("since {} merges ago", n + 1)
            };
            assert!(said.contains("CONFLICT: 1 file(s)"), "{step}: {said}");
            assert!(said.contains(&since), "{step}: {said}");
            assert!(said.contains("maw ws sync side"), "{step}: {said}");
            f.is_not_merged();

            if step == "two" {
                f.maw_ok(&["ws", "sync", "--all"]);
            } else {
                f.sync("side");
            }
            let a = f.read("side", "a.txt").expect("a.txt");
            assert_eq!(markers(&a), 1, "{step}: {a}");
            assert!(a.contains(step) && a.contains("side 2"), "{step}: {a}");
            assert!(f.conflicted("side"), "{step}");
            f.is_not_merged();
            f.is_as_after_one_sync(step);
        }

        f.main_has("a.txt", Some(&text("5")));
        let said = f.sync("side");
        assert!(said.contains("No longer in conflict with main"), "{said}");
        assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
        assert!(!f.conflicted("side"));
        f.is_as_after_one_sync("main is back");
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        let merged = git_ok(&f.root, &["show", "main:a.txt"]);
        assert_eq!(merged, text("side 2"));
    });
}

/// `maw ws resolve` works on the present conflict, not on one inside another.
#[test]
fn keeping_a_side_after_many_syncs_gives_exactly_that_side() {
    both(|f| {
        for step in ["one", "two", "three"] {
            f.main_has("a.txt", Some(&text(step)));
            f.sync("side");
        }
        f.maw_ok(&["ws", "resolve", "side", "--keep", "side"]);
        assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        assert_eq!(git_ok(&f.root, &["show", "main:a.txt"]), text("side 2"));
    });
}

/// If main takes its change back while the conflict is open, nothing more is
/// needed: not for the next git command, and not for the merge.
#[test]
fn a_conflict_that_main_takes_back_is_gone() {
    for way in ["exec", "merge", "destroy"] {
        both(|f| {
            f.main_has("a.txt", Some(&text("one")));
            f.sync("side");
            f.main_has("a.txt", Some(&text("5")));

            // Until then the markers are on disk, so say what they are.
            let said = f.maw_ok(&["exec", "side", "--", "true"]);
            assert!(said.contains("no longer conflicts"), "{said}");
            assert!(said.contains("a.txt: maw ws sync side"), "{said}");
            assert!(!f.conflicted("side"));
            let said = f.maw_ok(&["ws", "conflicts", "side"]);
            assert!(said.contains("No conflicts found"), "{said}");

            if way == "exec" {
                let said = f.maw_ok(&["exec", "side", "--", "git", "status"]);
                assert!(said.contains("No longer in conflict"), "{said}");
                assert!(!said.contains("CONFLICT"), "{said}");
                assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
                return;
            }
            f.maw_ok(&["ws", "merge", "side", "--check"]);
            let mut merge = vec!["ws", "merge", "side", "--message", "side"];
            if way == "destroy" {
                merge.push("--destroy");
            }
            f.maw_ok(&merge);
            assert_eq!(git_ok(&f.root, &["show", "main:a.txt"]), text("side 2"));
            assert_eq!(git_ok(&f.root, &["show", "main:mine.txt"]), "mine\n");
        });
    }
}

/// Every kind of conflict, for every kind of change that main makes next, without
/// and with a commit on top.
#[test]
fn every_kind_of_conflict_is_replayed() {
    let versions: [Option<&str>; 4] = [Some("5"), Some("x"), Some("\0binary"), None];
    let content = |v: Option<&str>| v.map(text);
    for side in versions {
        for first in versions {
            for then in versions {
                if side == Some("5") || first == Some("5") || side == first || then == first {
                    continue;
                }
                for on_top in [false, true] {
                    let what = format!("side {side:?}, main {first:?}, then {then:?}, {on_top}");
                    let f = Fixture::empty(Layout::Consolidated);
                    f.write("side", "a.txt", content(side).as_deref());
                    f.commit("side", "side");
                    f.twin();
                    f.main_has("a.txt", content(first).as_deref());
                    f.sync("side");
                    assert!(f.conflicted("side"), "{what}");
                    if on_top {
                        f.commit_on_top("more.txt", Some("more\n"));
                    }
                    f.main_has("a.txt", content(then).as_deref());
                    f.sync("side");
                    let agree = then == Some("5") || then == side;
                    assert_eq!(f.conflicted("side"), !agree, "{what}");
                    if then == Some("5") {
                        assert_eq!(f.read("side", "a.txt"), content(side), "{what}");
                    }
                    f.is_as_after_one_sync(&what);
                }
            }
        }
    }
}

/// A resolution is a normal commit: it stays, and only a new change of main at
/// the same place is a new conflict, between that and the resolution.
#[test]
fn a_resolution_survives_later_syncs() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        f.main_has("a.txt", Some(&text("two")));
        f.sync("side");
        f.write("side", "a.txt", Some(&text("both")));
        f.commit("side", "resolve");
        for step in ["x", "y"] {
            f.main_has("b.txt", Some(&text(step)));
            f.sync("side");
            assert_eq!(f.read("side", "a.txt"), Some(text("both")));
            assert_eq!(f.read("side", "b.txt"), Some(text(step)));
            assert!(!f.conflicted("side"));
        }
        // The commits below it still have their conflict, once.
        for tree in f.trees("side") {
            assert!(markers(&tree["a.txt"]) <= 1, "{}", tree["a.txt"]);
        }

        for step in ["three", "four"] {
            f.main_has("a.txt", Some(&text(step)));
            f.sync("side");
            let a = f.read("side", "a.txt").expect("a.txt");
            assert_eq!(markers(&a), 1, "{a}");
            let has = |line: &str| a.lines().any(|l| l == line);
            assert!(has(step) && has("both") && has("two"), "{a}");
            assert!(!has("side 2") && !has("5"), "{a}");
        }
        f.write("side", "a.txt", Some(&text("all")));
        f.commit("side", "resolve again");
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        assert_eq!(git_ok(&f.root, &["show", "main:a.txt"]), text("all"));
        assert_eq!(git_ok(&f.root, &["show", "main:b.txt"]), text("y"));
    });
}

/// bn-2n1lm: commits on top of an open conflict, before and between syncs. The
/// workspace is as if it had made all of them first and then synced once.
#[test]
fn commits_on_top_of_an_open_conflict_are_replayed() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        f.commit_on_top("more.txt", Some("more\n"));
        f.commit_on_top("dir/new.txt", Some("new\n"));
        let steps = [("two", "a.txt"), ("x", "b.txt"), ("three", "a.txt")];
        for (n, (step, file)) in steps.into_iter().enumerate() {
            f.main_has(file, Some(&text(step)));
            let said = f.maw_ok(&["exec", "side", "--", "true"]);
            assert!(said.contains("CONFLICT: 1 file(s)"), "{step}: {said}");
            let since = format!("since {} merges ago", n + 2);
            assert!(said.contains(&since), "{step}: {said}");
            f.is_not_merged();
            f.sync("side");
            let a = f.read("side", "a.txt").expect("a.txt");
            assert_eq!(markers(&a), 1, "{step}: {a}");
            assert!(a.contains("side 2"), "{step}: {a}");
            assert!(f.conflicted("side"), "{step}");
            f.is_not_merged();
            f.is_as_after_one_sync(step);
            f.commit_on_top("more.txt", Some(&format!("more after {step}\n")));
            f.forget();
        }
        assert_eq!(f.trees("side").len(), 2 + 2 + 3);

        f.main_has("a.txt", Some(&text("5")));
        let said = f.maw_ok(&["exec", "side", "--", "git", "status"]);
        assert!(said.contains("No longer in conflict with main"), "{said}");
        assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
        assert!(!f.conflicted("side"));
        f.is_as_after_one_sync("main is back");
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        let main = |file: &str| git_ok(&f.root, &["show", &format!("main:{file}")]);
        assert_eq!(main("a.txt"), text("side 2"));
        assert_eq!(main("b.txt"), text("x"));
        assert_eq!(main("more.txt"), "more after three\n");
        assert_eq!(main("dir/new.txt"), "new\n");
    });
}

/// What a commit on top does to files that main changes before and after it, and
/// takes back, while another file has the conflict: what it does without that.
#[test]
fn a_commit_on_top_merges_with_main_as_ever() {
    type Change = fn(&Fixture, &str);
    let changes: [(&str, Change); 6] = [
        ("edit", |f, ws| {
            let b = f.read(ws, "b.txt").expect("b.txt");
            f.write(ws, "b.txt", Some(&b.replace("1\n2\n", "1\ntop\n")));
        }),
        ("delete", |f, ws| f.write(ws, "b.txt", None)),
        ("rename", |f, ws| {
            let dir = f.repo.workspace_path(ws);
            git_ok(&dir, &["mv", "b.txt", "moved.txt"]);
        }),
        ("rename and edit", |f, ws| {
            let dir = f.repo.workspace_path(ws);
            git_ok(&dir, &["mv", "b.txt", "moved.txt"]);
            let b = f.read(ws, "moved.txt").expect("moved.txt");
            f.write(ws, "moved.txt", Some(&b.replace("1\n2\n", "1\ntop\n")));
        }),
        ("merge main", |f, ws| {
            if ws == "side" {
                f.main_has("branch.txt", Some("main has it\n"));
                f.main_has("b.txt", Some(&text("second")));
            }
            let dir = f.repo.workspace_path(ws);
            git_ok(&dir, &["merge", "-q", "--no-ff", "--no-commit", "main"]);
            f.write(ws, "with_main.txt", Some("on top\n"));
        }),
        ("merge a branch", |f, ws| {
            let dir = f.repo.workspace_path(ws);
            let merge = ["merge", "-q", "--no-ff", "--no-commit", "branch"];
            git_ok(&dir, &merge);
        }),
    ];
    for (what, change) in changes {
        for then in [Some("then"), Some("b"), None] {
            let what = format!("{what}, then main {then:?}");
            let f = Fixture::new(Layout::Consolidated);
            git_ok(&f.root, &["branch", "branch", "main"]);
            f.maw_ok(&["ws", "create", "third", "--from", "main"]);
            f.write("third", "branch.txt", Some("branch\n"));
            f.commit("third", "in a branch");
            let branch = f.head("third");
            git_ok(&f.root, &["branch", "-f", "branch", &branch]);

            f.main_has("a.txt", Some(&text("one")));
            f.sync("side");
            f.main_has("b.txt", Some(&text("first")));
            f.sync("side");
            // The same change in a workspace without a conflict.
            f.maw_ok(&["ws", "create", "plain", "--from", "main"]);
            for ws in ["side", "plain"] {
                change(&f, ws);
                f.commit(ws, "on top");
            }
            f.main_has("b.txt", then.map(text).as_deref());
            f.main_has("a.txt", Some(&text("two")));
            f.sync("side");
            f.sync("plain");
            let a = f.read("side", "a.txt").expect("a.txt");
            assert_eq!(markers(&a), 1, "{what}: {a}");
            assert!(a.contains("two") && a.contains("side 2"), "{what}: {a}");
            for file in ["b.txt", "moved.txt", "branch.txt", "with_main.txt"] {
                let plain = f.read("plain", file).map(|c| c.replace("plain", "side"));
                assert_eq!(f.read("side", file), plain, "{what}: {file}");
            }
            assert_eq!(f.read("side", "mine.txt").as_deref(), Some("mine\n"));
            git_ok(&f.repo.workspace_path("side"), &["diff", "--quiet", "HEAD"]);
        }
    }
}

/// Resolving one file of two is a commit on top as well.
#[test]
fn one_of_two_conflicts_is_resolved() {
    for layout in Layout::ALL {
        let f = Fixture::empty(layout);
        for file in ["a.txt", "b.txt"] {
            f.write("side", file, Some(&text(&format!("side {file}"))));
        }
        f.commit("side", "side");
        f.main_has("a.txt", Some(&text("one")));
        f.main_has("b.txt", Some(&text("one b")));
        f.sync("side");
        f.write("side", "b.txt", Some(&text("resolved")));
        f.commit("side", "resolve b.txt");

        f.main_has("a.txt", Some(&text("two")));
        f.sync("side");
        assert_eq!(f.read("side", "b.txt"), Some(text("resolved")));
        let a = f.read("side", "a.txt").expect("a.txt");
        assert_eq!(markers(&a), 1, "{a}");
        assert!(a.contains("two") && a.contains("side a.txt"), "{a}");

        // A new conflict of the resolution, and it is like any other.
        f.main_has("b.txt", Some(&text("two b")));
        f.sync("side");
        let b = f.read("side", "b.txt").expect("b.txt");
        assert_eq!(markers(&b), 1, "{b}");
        assert!(b.contains("two b") && b.contains("resolved"), "{b}");
        assert!(!b.contains("side b.txt"), "{b}");

        let before = f.head("side");
        f.main_has("b.txt", Some(&text("one b")));
        f.sync("side");
        assert_eq!(f.read("side", "b.txt"), Some(text("resolved")));
        f.maw_ok(&["ws", "sync", "side", "--undo"]);
        assert_eq!(f.head("side"), before);
        assert_eq!(f.read("side", "b.txt").as_deref(), Some(b.as_str()));
        f.sync("side");
        f.maw_ok(&["ws", "resolve", "side", "--keep", "side"]);
        assert_eq!(f.read("side", "a.txt"), Some(text("side a.txt")));
        assert_eq!(f.read("side", "b.txt"), Some(text("resolved")));
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        let main = |file: &str| git_ok(&f.root, &["show", &format!("main:{file}")]);
        assert_eq!(main("a.txt"), text("side a.txt"));
        assert_eq!(main("b.txt"), text("resolved"));
    }
}

/// Before the sync, a conflict is shown with the version of the workspace, also
/// if HEAD has the text of an older one.
#[test]
fn a_conflict_below_a_commit_is_shown_with_both_versions() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        for (n, step) in ["two", "three"].into_iter().enumerate() {
            f.commit_on_top("more.txt", Some(&format!("more {n}\n")));
            f.main_has("a.txt", Some(&text(step)));
            for args in [
                &["ws", "conflicts", "side"][..],
                &["ws", "conflicts", "side", "--format", "json"],
                &["ws", "merge", "side", "--check"],
                &["ws", "merge", "side", "--check", "--format", "json"],
            ] {
                let (_, said) = f.maw(args);
                assert!(said.contains("a.txt"), "{args:?}: {said}");
                assert!(!said.contains("structured conflict"), "{args:?}: {said}");
                assert!(!said.contains("<<<<<<<"), "{args:?}: {said}");
            }
            let (_, said) = f.maw(&["ws", "conflicts", "side"]);
            assert!(said.contains("side 2") && said.contains(step), "{said}");
            f.sync("side");
        }
    });
}

/// A commit on top that changes a file with a conflict and leaves it open:
/// nothing moves until it is resolved. Then it goes on.
#[test]
fn a_half_resolved_file_has_to_be_resolved_first() {
    type OnTop = fn(&Fixture);
    let cases: [(&str, OnTop); 5] = [
        ("another line of the file", |f| {
            let a = f.read("side", "a.txt").expect("a.txt");
            f.write("side", "a.txt", Some(&a.replace("\n9\n", "\nlast\n")));
            f.commit("side", "on top");
        }),
        ("the header only", |f| {
            for file in ["a.txt", "b.txt"] {
                let all = f.read("side", file).expect("file");
                let (_, body) = all.split_once("\n\n").expect("header");
                f.write("side", file, Some(body));
            }
            f.commit("side", "on top");
        }),
        ("renamed", |f| {
            let side = f.repo.workspace_path("side");
            git_ok(&side, &["mv", "a.txt", "moved.txt"]);
            f.write("side", "b.txt", Some(&text("resolved")));
            f.commit("side", "on top");
        }),
        ("amended", |f| {
            let side = f.repo.workspace_path("side");
            git_ok(&side, &["commit", "-q", "--amend", "-m", "amended"]);
        }),
        ("uncommitted", |f| {
            f.write("side", "a.txt", Some(&text("resolved")));
        }),
    ];
    for (what, on_top) in cases {
        for layout in Layout::ALL {
            let f = Fixture::empty(layout);
            for file in ["a.txt", "b.txt"] {
                f.write("side", file, Some(&text(&format!("side {file}"))));
            }
            f.commit("side", "side");
            f.main_has("a.txt", Some(&text("one")));
            f.main_has("b.txt", Some(&text("one b")));
            f.sync("side");
            on_top(&f);
            f.main_has("a.txt", Some(&text("two")));

            let side = f.repo.workspace_path("side");
            let state = || {
                let status = git_ok(&side, &["status", "--porcelain"]);
                (f.head("side"), status, f.read("side", "a.txt"))
            };
            let before = state();
            for args in [
                &["ws", "sync", "side"][..],
                &["ws", "sync", "side", "--format", "json"],
                &["exec", "side", "--", "git", "status"],
                &["ws", "status"],
                &["ws", "conflicts", "side"],
            ] {
                let (_, said) = f.maw(args);
                assert_eq!(state(), before, "{what}, {args:?}: {said}");
            }
            f.is_not_merged();

            f.write("side", "a.txt", Some(&text("resolved")));
            f.write("side", "b.txt", Some(&text("resolved b")));
            let _ = std::fs::remove_file(side.join("moved.txt"));
            f.commit("side", "resolve");
            f.sync("side");
            let a = f.read("side", "a.txt").expect("a.txt");
            assert_eq!(markers(&a), 1, "{what}: {a}");
            assert!(a.contains("two") && a.contains("resolved"), "{what}: {a}");
            assert_eq!(f.read("side", "b.txt"), Some(text("resolved b")), "{what}");
        }
    }
}

/// Both delete a file, and main brings it back while another conflict is open:
/// the workspace still has deleted it. (jj loses that.)
#[test]
fn a_change_that_main_made_too_is_not_lost() {
    both(|f| {
        f.write("side", "b.txt", None);
        f.commit("side", "delete b");
        f.main_has("a.txt", Some(&text("one")));
        f.main_has("b.txt", None);
        f.sync("side");
        assert_eq!(f.read("side", "b.txt"), None);
        f.main_has("b.txt", Some(&text("b")));
        f.sync("side");
        assert_eq!(f.read("side", "b.txt"), None);
        assert!(f.conflicted("side"));
        f.main_has("a.txt", Some(&text("5")));
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        assert_eq!(
            git_ok(&f.root, &["ls-tree", "--name-only", "main", "b.txt"]),
            ""
        );
    });
}

/// A sync can be undone if the conflict was open before it, too.
#[test]
fn undo_goes_back_to_an_open_conflict() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        let state = || {
            let (_, list) = f.maw(&["ws", "resolve", "side", "--list"]);
            (f.head("side"), f.read("side", "a.txt"), list)
        };
        let before = state();
        assert!(before.2.contains("a.txt"), "{}", before.2);
        for then in ["two", "5"] {
            f.main_has("a.txt", Some(&text(then)));
            f.sync("side");
            assert_ne!(state(), before);
            f.maw_ok(&["ws", "sync", "side", "--undo"]);
            assert_eq!(state(), before, "{then}");
        }
        f.sync("side");
        assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
    });
}

/// Also if a later sync failed: the conflicts are those of the state it goes
/// back to.
#[test]
fn undo_after_a_failed_sync_goes_back_to_the_right_conflict() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        let list = || {
            f.maw(&["ws", "resolve", "side", "--list", "--format", "json"])
                .1
        };
        let before = (f.head("side"), f.read("side", "a.txt"), list());
        f.main_has("a.txt", Some(&text("two")));
        f.sync("side");
        f.main_has("a.txt", Some(&text("5")));

        let side = f.repo.workspace_path("side");
        let git_dir = git_ok(&side, &["rev-parse", "--absolute-git-dir"]);
        let lock = PathBuf::from(git_dir.trim()).join("HEAD.lock");
        std::fs::write(&lock, "").expect("lock");
        assert!(!f.maw(&["ws", "sync", "side"]).0);
        std::fs::remove_file(lock).expect("unlock");
        let restore = ["restore", "--source=HEAD", "--staged", "--worktree", ":/"];
        git_ok(&side, &restore);

        f.maw_ok(&["ws", "sync", "side", "--undo"]);
        assert_eq!((f.head("side"), f.read("side", "a.txt"), list()), before);
        f.sync("side");
        assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
    });
}

/// The original commits stay when nothing else has them.
#[test]
fn git_gc_keeps_what_the_next_sync_needs() {
    both(|f| {
        f.maw_ok(&["ws", "destroy", "twin", "--force"]);
        for step in ["one", "two", "5"] {
            f.main_has("a.txt", Some(&text(step)));
            f.sync("side");
            let refs = [
                "for-each-ref",
                "--format=%(refname)",
                "refs/manifold/recovery",
            ];
            for name in git_ok(&f.root, &refs).lines() {
                git_ok(&f.root, &["update-ref", "-d", name]);
            }
            let side = f.repo.workspace_path("side");
            git_ok(&side, &["reflog", "expire", "--expire=all", "--all"]);
            git_ok(&f.root, &["gc", "-q", "--prune=now"]);
        }
        assert_eq!(f.read("side", "a.txt"), Some(text("side 2")));
    });
}

/// Without the links, as after a sync with an older maw: the conflict waits to
/// be resolved, and does not nest.
#[test]
fn a_conflict_without_links_waits() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        for name in f.tables() {
            git_ok(&f.root, &["update-ref", "-d", &name]);
        }
        f.main_has("a.txt", Some(&text("two")));
        let before = f.head("side");
        let said = f.sync("side");
        assert!(said.contains("was not synced"), "{said}");
        // Nor if the record is gone as well.
        let record = f.repo.manifold_dir().join("artifacts/ws/side");
        std::fs::remove_dir_all(record).expect("remove");
        let (_, said) = f.maw(&["ws", "sync", "side"]);
        assert!(said.contains("a.txt"), "{said}");
        assert_eq!(f.head("side"), before);
        f.is_not_merged();

        f.write("side", "a.txt", Some(&text("resolved")));
        f.commit("side", "resolve");
        f.sync("side");
        let a = f.read("side", "a.txt").expect("a.txt");
        assert_eq!(markers(&a), 1, "{a}");
    });
}

/// A workspace that was destroyed with an open conflict, and brought back.
#[test]
fn a_restored_workspace_goes_on() {
    both(|f| {
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        f.maw_ok(&["ws", "destroy", "side", "--force"]);
        f.maw_ok(&["ws", "recover", "side", "--to", "again"]);
        f.main_has("a.txt", Some(&text("5")));
        f.maw_ok(&["ws", "sync", "again"]);
        assert_eq!(f.read("again", "a.txt"), Some(text("side 2")));
    });
}

/// The original commits stay as long as anything leads to the ones made from
/// them, whatever becomes of the workspace that made them and of its name.
#[test]
fn the_original_commits_stay_as_long_as_somebody_needs_them() {
    both(|f| {
        f.maw_ok(&["ws", "destroy", "twin", "--force"]);
        f.main_has("a.txt", Some(&text("one")));
        f.sync("side");
        f.maw_ok(&["ws", "destroy", "side", "--force"]);
        f.maw_ok(&["ws", "recover", "side", "--to", "again"]);

        // Another workspace gets the name, and has a conflict too. Then none.
        f.maw_ok(&["ws", "create", "side", "--from", "main"]);
        f.write("side", "b.txt", Some(&text("new side")));
        f.commit("side", "new side");
        for step in ["two", "three", "b"] {
            f.main_has("b.txt", Some(&text(step)));
            f.sync("side");
            f.forget();
        }
        assert_eq!(f.read("side", "b.txt"), Some(text("new side")));

        f.main_has("a.txt", Some(&text("two")));
        f.maw_ok(&["ws", "sync", "again"]);
        let a = f.read("again", "a.txt").expect("a.txt");
        assert!(a.contains("two") && a.contains("side 2"), "{a}");
        assert_eq!(markers(&a), 1, "{a}");

        // An undo needs the ones before.
        f.maw_ok(&["gc", "--recovery-snapshots", "--older-than", "0", "--force"]);
        f.maw_ok(&["ws", "sync", "again", "--undo"]);
        f.main_has("a.txt", Some(&text("5")));
        f.maw_ok(&["ws", "sync", "again"]);
        assert_eq!(f.read("again", "a.txt"), Some(text("side 2")));

        // Only the reflog of a branch leads to the replayed commit.
        f.main_has("a.txt", Some(&text("three")));
        f.maw_ok(&["ws", "sync", "again"]);
        let replayed = git_ok(&f.repo.workspace_path("again"), &["rev-parse", "HEAD"]);
        let replayed = replayed.trim();
        for ws in ["side", "again"] {
            f.maw_ok(&["ws", "destroy", ws, "--force"]);
        }
        git_ok(&f.root, &["branch", "saved", replayed]);
        git_ok(&f.root, &["branch", "-f", "saved", "main"]);
        f.forget_but_reflogs();
        f.forget_but_reflogs();
        let saved = git_ok(&f.root, &["rev-parse", "saved@{1}"]);
        assert_eq!(saved.trim(), replayed);
        f.maw_ok(&["ws", "create", "third", "--from", "main"]);
        git_ok(
            &f.repo.workspace_path("third"),
            &["reset", "-q", "--hard", replayed],
        );
        f.main_has("a.txt", Some(&text("four")));
        f.maw_ok(&["ws", "sync", "third"]);
        let a = f.read("third", "a.txt").expect("a.txt");
        assert!(a.contains("four") && a.contains("side 2"), "{a}");
        assert!(!a.contains("three"), "{a}");
        assert_eq!(markers(&a), 1, "{a}");

        // Nothing leads to one any more.
        assert!(!f.tables().is_empty());
        f.maw_ok(&["ws", "destroy", "third", "--force"]);
        let said = f.forget();
        assert_eq!(f.tables(), Vec::<String>::new(), "{said}");
        assert!(said.contains("forgot the original commits"), "{said}");
    });
}
