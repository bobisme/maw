//! bn-3ae5c: files with the same content are different files. A sync does not
//! take one that was edited for the new name of one that was deleted, and does
//! not put main's edit of the one into the other.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};

fn text(edits: &[(usize, &str)]) -> String {
    (1..=20).fold(String::new(), |s, n| {
        let edit = edits.iter().find(|(at, _)| *at == n);
        s + &edit.map_or_else(|| n.to_string(), |(_, text)| (*text).to_owned()) + "\n"
    })
}

struct Fixture {
    repo: TestRepo,
}

impl Fixture {
    /// x.txt and y.txt have the same content.
    fn new(layout: Layout) -> Self {
        let repo = TestRepo::with_layout(layout);
        let root = repo.workspace_path("default");
        git_ok(&root, &["switch", "-q", "main"]);
        let f = Self { repo };
        f.write("default", "x.txt", &text(&[]));
        f.write("default", "y.txt", &text(&[]));
        f.commit("default");
        f.repo.maw_ok(&["epoch", "sync"]);
        f.repo.maw_ok(&["ws", "create", "side", "--from", "main"]);
        f
    }

    fn write(&self, ws: &str, path: &str, content: &str) {
        std::fs::write(self.repo.workspace_path(ws).join(path), content).expect("write");
    }

    fn git(&self, ws: &str, args: &[&str]) {
        git_ok(&self.repo.workspace_path(ws), args);
    }

    fn commit(&self, ws: &str) {
        self.git(ws, &["add", "-A"]);
        self.git(ws, &["commit", "-qm", ws]);
    }

    /// main edits line 15 of x.txt. Then `side` is synced.
    fn main_edits_x(&self) {
        self.repo
            .maw_ok(&["ws", "create", "other", "--from", "main"]);
        self.write("other", "x.txt", &text(&[(15, "main")]));
        self.commit("other");
        self.repo
            .maw_ok(&["ws", "merge", "other", "--destroy", "--message", "x"]);
        self.repo.maw_ok(&["ws", "sync", "side"]);
    }

    fn read(&self, path: &str) -> Option<String> {
        self.repo.read_file("side", path)
    }
}

#[test]
fn an_edit_of_a_deleted_file_is_a_conflict_and_goes_nowhere_else() {
    for layout in Layout::ALL {
        for in_one_commit in [true, false] {
            let f = Fixture::new(layout);
            f.git("side", &["rm", "-q", "x.txt"]);
            if !in_one_commit {
                f.commit("side");
            }
            f.write("side", "y.txt", &text(&[(3, "side")]));
            f.commit("side");
            f.main_edits_x();
            assert_eq!(f.read("y.txt"), Some(text(&[(3, "side")])));
            let x = f.read("x.txt").expect("a conflict is left");
            assert!(x.starts_with("# modify/delete conflict at x.txt"), "{x}");
            let merge = ["ws", "merge", "side", "--message", "side"];
            assert!(!f.repo.maw_raw(&merge).status.success());
        }
    }
}

#[test]
fn an_edit_follows_the_file_that_was_renamed() {
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        f.git("side", &["mv", "x.txt", "z.txt"]);
        f.write("side", "y.txt", &text(&[(3, "side")]));
        f.commit("side");
        f.main_edits_x();
        assert_eq!(f.read("x.txt"), None);
        assert_eq!(f.read("y.txt"), Some(text(&[(3, "side")])));
        assert_eq!(f.read("z.txt"), Some(text(&[(15, "main")])));
    }
}
