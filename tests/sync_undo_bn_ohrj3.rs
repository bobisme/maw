//! bn-ohrj3: `maw ws sync <name> --undo` takes a workspace back to before its
//! last sync, and nothing is lost on the way.

mod manifold_common;

use manifold_common::{Layout, TestRepo, git_ok};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

struct Fixture {
    repo: TestRepo,
    root: PathBuf,
    ws: PathBuf,
}

/// Everything about a workspace that an undo has to bring back.
#[derive(Debug, PartialEq)]
struct State {
    head: String,
    base: String,
    status: String,
    files: BTreeMap<PathBuf, String>,
}

fn numbers(line5: &str) -> String {
    format!("1\n2\n3\n4\n{line5}\n6\n7\n8\n9\n")
}

fn files_in(dir: &Path, below: &Path, files: &mut BTreeMap<PathBuf, String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        let rel = path.strip_prefix(below).expect("prefix").to_owned();
        let meta = path.symlink_metadata().expect("metadata");
        if rel.starts_with(".git") {
            continue;
        }
        if meta.is_dir() {
            files_in(&path, below, files);
        } else if meta.is_symlink() {
            files.insert(
                rel,
                format!("-> {}", path.read_link().expect("link").display()),
            );
        } else {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = meta.permissions().mode() & 0o111;
            let content = std::fs::read_to_string(&path).expect("read");
            files.insert(rel, format!("{mode:o} {content}"));
        }
    }
}

impl Fixture {
    /// Main and `side` both start with a few files. `side` has two commits.
    fn new(layout: Layout) -> Self {
        let repo = TestRepo::with_layout(layout);
        let root = repo.workspace_path("default");
        git_ok(&root, &["switch", "-q", "main"]);
        let ws = repo.workspace_path("side");
        let f = Self { repo, root, ws };
        f.write("default", "a.txt", &numbers("5"));
        f.write("default", "gone.txt", "gone\n");
        f.write("default", "shape", "a file\n");
        f.write("default", ".gitignore", "*.log\n");
        f.commit("default", "base");
        f.repo.maw_ok(&["epoch", "sync"]);
        f.maw_ok(&["ws", "create", "side", "--from", "main"]);
        f.write("side", "mine.txt", "one\n");
        f.commit("side", "side 1");
        f.write("side", "mine.txt", "two\n");
        f.commit("side", "side 2");
        f.write("side", "build.log", "ignored\n");
        f
    }

    /// Main changes in every way that a checkout has to handle.
    fn main_moves(&self) {
        self.main_does(|f, ws| {
            f.write(ws, "new/of-main.txt", "new\n");
            f.write(ws, "a.txt", &numbers("main"));
            let dir = f.repo.workspace_path(ws);
            std::fs::remove_file(dir.join("gone.txt")).expect("remove");
            std::fs::remove_file(dir.join("shape")).expect("remove");
            f.write(ws, "shape/now-a-dir.txt", "x\n");
            std::os::unix::fs::symlink("a.txt", dir.join("link")).expect("symlink");
        });
    }

    /// Another workspace is merged.
    fn main_does(&self, change: impl Fn(&Self, &str)) {
        self.maw_ok(&["ws", "create", "other", "--from", "main"]);
        change(self, "other");
        self.commit("other", "other");
        self.maw_ok(&["ws", "merge", "other", "--destroy", "--message", "other"]);
    }

    fn write(&self, ws: &str, path: &str, content: &str) {
        let path = self.repo.workspace_path(ws).join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, content).expect("write");
    }

    fn commit(&self, ws: &str, message: &str) {
        self.repo.git_in_workspace(ws, &["add", "-A"]);
        self.repo.git_in_workspace(ws, &["commit", "-qm", message]);
    }

    fn state(&self) -> State {
        let mut files = BTreeMap::new();
        files_in(&self.ws, &self.ws, &mut files);
        let base = ["rev-parse", "refs/manifold/epoch/ws/side"];
        State {
            head: git_ok(&self.ws, &["rev-parse", "HEAD"]),
            base: git_ok(&self.ws, &base),
            status: git_ok(&self.ws, &["status", "--porcelain", "--ignored"]),
            files,
        }
    }

    fn git_dir(&self) -> PathBuf {
        let dir = git_ok(&self.ws, &["rev-parse", "--absolute-git-dir"]);
        PathBuf::from(dir.trim())
    }

    /// Exit 0, stdout, stderr.
    fn maw(&self, args: &[&str]) -> (bool, String, String) {
        let out = self.repo.maw_raw(args);
        let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
        (out.status.success(), text(out.stdout), text(out.stderr))
    }

    fn maw_ok(&self, args: &[&str]) -> String {
        let (ok, out, err) = self.maw(args);
        assert!(ok, "maw {args:?}: {out}{err}");
        out + &err
    }

    fn undo(&self) -> String {
        self.maw_ok(&["ws", "sync", "side", "--undo"])
    }

    /// `--undo` refuses with `why`, and changes nothing.
    fn refuses(&self, why: &str) {
        let before = self.state();
        let (ok, out, err) = self.maw(&["ws", "sync", "side", "--undo"]);
        assert!(!ok && err.contains(why), "{why}: {out}{err}");
        assert_eq!(self.state(), before);
    }
}

fn both(check: impl Fn(Fixture)) {
    for layout in Layout::ALL {
        println!("{}", layout.label());
        check(Fixture::new(layout));
    }
}

const NOTHING: &str = "has no sync to undo";

#[test]
fn a_clean_sync_is_undone_and_stays_undone() {
    both(|f| {
        f.main_moves();
        let before = f.state();
        let said = f.maw_ok(&["ws", "sync", "side"]);
        assert!(said.contains("maw ws sync side --undo"), "{said}");
        let synced = f.state();
        assert!(synced.files.contains_key(Path::new("new/of-main.txt")));

        // Only the recovery ref has the old commits now.
        git_ok(&f.ws, &["reflog", "expire", "--expire=all", "--all"]);
        git_ok(&f.root, &["gc", "-q", "--prune=now"]);
        let said = f.undo();
        assert!(said.contains("2 commit(s) on"), "{said}");
        assert_eq!(f.state(), before);

        // Not synced behind the user's back, but on request.
        let said = f.maw_ok(&["exec", "side", "--", "git", "status"]);
        assert!(said.contains("its last sync was undone"), "{said}");
        assert_eq!(f.state(), before);
        f.maw_ok(&["ws", "sync", "side"]);
        assert_eq!(f.state().files, synced.files);
        f.undo();
        assert_eq!(f.state(), before);
        f.maw_ok(&["ws", "merge", "side", "--destroy", "--message", "side"]);
        assert_eq!(git_ok(&f.root, &["show", "main:mine.txt"]), "two\n");
        assert_eq!(git_ok(&f.root, &["show", "main:new/of-main.txt"]), "new\n");
    });
}

#[test]
fn a_sync_with_conflicts_is_undone() {
    both(|f| {
        f.write("side", "a.txt", &numbers("side"));
        f.commit("side", "side 3");
        f.main_moves();
        let before = f.state();
        f.maw_ok(&["ws", "sync", "side"]);
        let conflicted = f.state();
        assert!(conflicted.files[Path::new("a.txt")].contains("<<<<<<<"));
        // The command is there as long as the conflict is.
        let said = f.maw_ok(&["ws", "sync", "side"]);
        assert!(said.contains("maw ws sync side --undo"), "{said}");

        f.undo();
        assert_eq!(f.state(), before);
        let (_, out, err) = f.maw(&["ws", "resolve", "side", "--list"]);
        assert!(out.contains("No conflicted files"), "{out}{err}");
        // It still conflicts with main, so it is not merged.
        let (ok, out, err) = f.maw(&["ws", "merge", "side", "--message", "side"]);
        assert!(!ok && err.contains("a.txt"), "{out}{err}");
        assert_eq!(f.state(), before);
        f.maw_ok(&["ws", "sync", "side"]);
        assert_eq!(f.state().files, conflicted.files);
    });
}

#[test]
fn the_sync_before_a_command_is_undone_too() {
    both(|f| {
        f.main_moves();
        let before = f.state();
        let said = f.maw_ok(&["exec", "side", "--", "git", "log", "-1"]);
        assert!(said.contains("maw ws sync side --undo"), "{said}");
        assert_ne!(f.state(), before);
        f.undo();
        assert_eq!(f.state(), before);
    });
}

#[test]
fn commits_made_after_the_sync_are_kept() {
    both(|f| {
        f.main_moves();
        let before = f.state();
        f.maw_ok(&["ws", "sync", "side"]);
        f.write("side", "later.txt", "later\n");
        f.commit("side", "later 1");
        f.write("side", "mine.txt", "three\n");
        f.commit("side", "later 2");
        let later = git_ok(&f.ws, &["rev-parse", "HEAD"]);

        let (ok, out, err) = f.maw(&["ws", "sync", "side", "--undo", "--format", "json"]);
        assert!(ok, "{out}{err}");
        assert_eq!(f.state(), before);
        let json: serde_json::Value = serde_json::from_str(&out).expect("only JSON");
        assert_eq!(json["action"], "undone");
        let recovery_ref = json["recovery_ref"].as_str().expect("ref");
        assert_eq!(git_ok(&f.root, &["rev-parse", recovery_ref]), later);

        // The command it prints works as it is.
        let message = json["message"].as_str().expect("message");
        assert!(message.contains("2 commit(s) made after"), "{message}");
        let command = message
            .lines()
            .find_map(|line| Some(&line[line.find("git -C")?..]))
            .expect("command");
        let ran = std::process::Command::new("sh")
            .args(["-c", command])
            .status()
            .expect("sh");
        assert!(ran.success(), "{command}");
        let after = f.state().files;
        assert_eq!(after[Path::new("later.txt")], "0 later\n");
        assert_eq!(after[Path::new("mine.txt")], "0 three\n");
        assert!(!after.contains_key(Path::new("new/of-main.txt")));
    });
}

#[test]
fn uncommitted_changes_are_not_overwritten() {
    both(|f| {
        f.main_moves();
        f.maw_ok(&["ws", "sync", "side"]);
        for (path, content) in [("a.txt", "edited\n"), ("untracked.txt", "u\n")] {
            f.write("side", path, content);
            f.refuses(path);
            git_ok(&f.ws, &["stash", "-q", "-u"]);
        }
        f.undo();
    });
}

#[test]
fn a_sync_that_is_not_the_last_thing_that_happened_is_not_undone() {
    both(|f| {
        f.refuses(NOTHING);
        f.main_moves();
        f.maw_ok(&["ws", "sync", "side"]);
        f.undo();
        f.refuses(NOTHING);

        f.maw_ok(&["ws", "sync", "side"]);
        // A sync without commits of its own.
        let base = git_ok(&f.ws, &["rev-parse", "refs/manifold/epoch/ws/side"]);
        git_ok(&f.ws, &["switch", "-q", "--detach", base.trim()]);
        f.main_does(|f, ws| f.write(ws, "more.txt", "more\n"));
        f.maw_ok(&["ws", "sync", "side"]);
        f.refuses(NOTHING);
    });
}

#[test]
fn main_keeps_what_was_merged_before_the_undo() {
    both(|f| {
        f.main_moves();
        let before = f.state();
        f.maw_ok(&["ws", "sync", "side"]);
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        let main = git_ok(&f.root, &["rev-parse", "main^{tree}"]);
        f.undo();
        assert_eq!(f.state(), before);
        f.maw_ok(&["ws", "sync", "side"]);
        f.write("side", "later.txt", "later\n");
        f.commit("side", "later");
        f.maw_ok(&["ws", "merge", "side", "--message", "side"]);
        let names = ["diff", "--name-status", main.trim(), "main"];
        assert_eq!(git_ok(&f.root, &names), "A\tlater.txt\n");
    });
}

#[test]
fn a_new_workspace_does_not_get_the_state_of_an_old_one() {
    both(|f| {
        f.main_moves();
        f.maw_ok(&["ws", "sync", "side"]);
        f.maw_ok(&["ws", "destroy", "side", "--force"]);
        f.maw_ok(&["ws", "create", "side", "--from", "main"]);
        f.refuses(NOTHING);
    });
}

#[test]
fn an_undo_that_fails_can_be_repeated() {
    both(|f| {
        f.main_moves();
        let before = f.state();
        f.maw_ok(&["ws", "sync", "side"]);
        let synced = f.state();

        // Another git process holds HEAD.
        let git_dir = f.git_dir();
        std::fs::write(git_dir.join("HEAD.lock"), "").expect("lock");
        let (ok, out, err) = f.maw(&["ws", "sync", "side", "--undo"]);
        assert!(!ok && err.contains("was not undone"), "{out}{err}");
        std::fs::remove_file(git_dir.join("HEAD.lock")).expect("unlock");
        assert_eq!(f.state(), synced);
        f.undo();
        assert_eq!(f.state(), before);
    });
}

/// The next sync fails: the last one that worked can still be undone.
#[test]
fn a_sync_that_fails_does_not_replace_the_last_one() {
    both(|f| {
        f.main_moves();
        let before = f.state();
        f.maw_ok(&["ws", "sync", "side"]);
        let synced = f.state();
        f.main_does(|f, ws| f.write(ws, "more.txt", "more\n"));
        let lock = f.git_dir().join("HEAD.lock");
        std::fs::write(&lock, "").expect("lock");
        let (ok, out, err) = f.maw(&["ws", "sync", "side"]);
        assert!(!ok && err.contains("was not rebased"), "{out}{err}");
        std::fs::remove_file(lock).expect("unlock");
        let restore = ["restore", "--source=HEAD", "--staged", "--worktree", ":/"];
        git_ok(&f.ws, &restore);
        assert_eq!(f.state(), synced);
        f.undo();
        assert_eq!(f.state(), before);

        // The same with one that was undone: it stays so.
        std::fs::write(f.git_dir().join("HEAD.lock"), "").expect("lock");
        assert!(!f.maw(&["ws", "sync", "side"]).0);
        std::fs::remove_file(f.git_dir().join("HEAD.lock")).expect("unlock");
        git_ok(&f.ws, &restore);
        let said = f.maw_ok(&["exec", "side", "--", "git", "status"]);
        assert!(said.contains("its last sync was undone"), "{said}");
        assert_eq!(f.state(), before);
    });
}

/// maw was killed after HEAD moved and before the base epoch did, in a sync or
/// in an undo: that is undone, and not an older sync.
#[test]
fn a_sync_that_was_interrupted_can_be_undone() {
    both(|f| {
        f.main_moves();
        f.maw_ok(&["ws", "sync", "side"]);
        f.main_does(|f, ws| f.write(ws, "more.txt", "more\n"));
        let before = f.state();
        f.maw_ok(&["ws", "sync", "side"]);
        for _ in 0..2 {
            let base = before.base.trim();
            git_ok(&f.ws, &["update-ref", "refs/manifold/epoch/ws/side", base]);
            f.undo();
            assert_eq!(f.state(), before);
            f.refuses(NOTHING);
            f.maw_ok(&["ws", "sync", "side"]);
        }
    });
}

/// Nothing moves if the undo cannot be recorded: the next command would sync
/// the workspace again.
#[test]
fn an_undo_that_cannot_be_recorded_is_refused() {
    both(|f| {
        f.main_moves();
        f.maw_ok(&["ws", "sync", "side"]);
        let in_the_way = f.git_dir().join(".maw-last-sync.json.tmp");
        std::fs::create_dir(&in_the_way).expect("mkdir");
        f.refuses("nothing changed: could not record it");
        std::fs::remove_dir(in_the_way).expect("rmdir");
        f.undo();
    });
}

/// As with a sync: a typo in the config is not taken for the default.
#[test]
fn an_invalid_config_is_refused() {
    both(|f| {
        f.main_moves();
        f.maw_ok(&["ws", "sync", "side"]);
        let config = f.repo.manifold_dir().join("config.toml");
        let valid = std::fs::read_to_string(&config).unwrap_or_default();
        std::fs::write(&config, "[merge]\nauto_absorb_f = false\n").expect("write");
        f.refuses("auto_absorb_f");
        std::fs::write(&config, valid).expect("write");
        f.undo();
    });
}

#[test]
fn json_names_the_command() {
    both(|f| {
        f.write("side", "a.txt", &numbers("side"));
        f.commit("side", "side 3");
        f.main_moves();
        for action in ["rebased", "residual_conflicts"] {
            let (ok, out, err) = f.maw(&["ws", "sync", "side", "--format", "json"]);
            assert!(ok, "{out}{err}");
            let json: serde_json::Value = serde_json::from_str(&out).expect("only JSON");
            assert_eq!(json["action"], action);
            assert_eq!(json["undo_command"], "maw ws sync side --undo");
        }
    });
}
