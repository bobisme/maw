//! bn-39cwb: maw runs commands only from a config that is local to the
//! checkout, never from a file that comes with a clone or a merge.
//!
//! Every config here would create the file `RAN` outside the repository.

#![cfg(unix)]

mod manifold_common;

use manifold_common::maw_bin;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const LOCAL: &str = ".maw/manifold/config.toml";

struct Fixture {
    dir: TempDir,
    root: PathBuf,
}

fn run(program: &str, dir: &Path, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@localhost")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@localhost")
        .env_remove("MAW_LAYOUT")
        .output()
        .expect("run")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = run("git", dir, args);
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).expect("mkdir");
        let f = Self { dir, root };
        f.maw_ok(&["init"]);
        f
    }

    /// A clone of this repository, set up for maw.
    fn cloned(&self) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        let (from, to) = (self.root.display().to_string(), root.display().to_string());
        git(dir.path(), &["clone", "-q", &from, &to]);
        Self { dir, root }
    }

    fn marker(&self) -> PathBuf {
        self.dir.path().join("RAN")
    }

    fn ran(&self) -> bool {
        self.marker().exists()
    }

    fn command(&self) -> String {
        format!("touch {}", self.marker().display())
    }

    fn validation(&self) -> String {
        format!("[merge.validation]\ncommand = \"{}\"\n", self.command())
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, content).expect("write");
    }

    fn maw(&self, args: &[&str]) -> Output {
        run(maw_bin().to_str().expect("path"), &self.root, args)
    }

    fn maw_ok(&self, args: &[&str]) -> String {
        let out = self.maw(args);
        assert!(out.status.success(), "maw {args:?}: {}", text(&out));
        text(&out)
    }

    /// maw refuses, and says all of `needles`.
    fn refused(&self, args: &[&str], needles: &[&str]) {
        let out = self.maw(args);
        let said = text(&out);
        assert!(!out.status.success(), "maw {args:?} must refuse: {said}");
        for needle in needles {
            assert!(said.contains(needle), "maw {args:?}, {needle}: {said}");
        }
    }

    fn ws(&self, name: &str) -> PathBuf {
        self.root.join(".maw/workspaces").join(name)
    }

    /// Workspace `name` with one commit.
    fn work(&self, name: &str) {
        self.maw_ok(&["ws", "create", name, "--from", "main"]);
        std::fs::write(self.ws(name).join(format!("{name}.txt")), "x\n").expect("write");
        git(&self.ws(name), &["add", "-A"]);
        git(&self.ws(name), &["commit", "-qm", name]);
    }

    const fn merge_args(name: &str) -> [&str; 7] {
        ["ws", "merge", name, "--into", "default", "--message", "m"]
    }

    const fn check_args(name: &str) -> [&str; 6] {
        ["ws", "merge", name, "--into", "default", "--check"]
    }
}

/// Each hook maw used to run: refused by commands that change something, with
/// the way out; nothing runs and nothing moves. Reading still works, with the
/// rest of the file.
#[test]
fn hooks_in_maw_toml_are_refused() {
    for hook in ["pre_merge", "post_merge", "post_sync"] {
        let f = Fixture::new();
        f.work("w");
        f.write(
            ".maw.toml",
            &format!(
                "[repo]\nbranch = \"main\"\n[hooks]\n{hook} = [\"{}\"]\n",
                f.command()
            ),
        );
        let main = git(&f.root, &["rev-parse", "main"]);
        let says = [hook, "no longer supported", LOCAL, "remove [hooks]"];
        f.refused(&Fixture::merge_args("w"), &says);
        f.refused(&Fixture::check_args("w"), &says);
        f.refused(&["ws", "create", "other", "--from", "main"], &says);
        f.refused(&["epoch", "sync"], &says);
        assert_eq!(git(&f.root, &["rev-parse", "main"]), main, "{hook}");
        let said = f.maw_ok(&["ws", "status"]);
        assert!(said.contains("no longer supported"), "{said}");
        assert!(!said.contains("unknown key"), "{said}");

        // The way out.
        f.write(".maw.toml", "[repo]\nbranch = \"main\"\n");
        f.write(LOCAL, &f.validation());
        assert!(!f.ran(), "{hook}");
        f.maw_ok(&Fixture::merge_args("w"));
        assert!(f.ran(), "the local validation runs");
    }
}

/// `[hooks]` without a command loses nothing: a warning.
#[test]
fn empty_hooks_only_warn() {
    let f = Fixture::new();
    f.work("w");
    f.write(".maw.toml", "[hooks]\npre_merge = []\n");
    let said = f.maw_ok(&Fixture::merge_args("w"));
    assert!(said.contains("unknown key `hooks`"), "{said}");
}

/// Validation in `.maw.toml` is refused, unless the local config has its own:
/// that one is used, so a repository can keep the line for older versions.
#[test]
fn validation_in_maw_toml_is_not_run() {
    let f = Fixture::new();
    f.work("w");
    f.write(".maw.toml", &f.validation());
    let main = git(&f.root, &["rev-parse", "main"]);
    let says = [".maw.toml", "[merge.validation]", "To fix: move", LOCAL];
    f.refused(&Fixture::merge_args("w"), &says);
    f.refused(&Fixture::check_args("w"), &says);
    assert_eq!(git(&f.root, &["rev-parse", "main"]), main);

    f.write(LOCAL, "[merge.validation]\ncommand = \"true\"\n");
    let said = f.maw_ok(&Fixture::merge_args("w"));
    assert!(said.contains("is not used"), "{said}");
    assert!(!f.ran());
}

/// The local config, committed by force, comes with a clone: not run. The
/// printed command takes it out of git, and then it is local.
#[test]
fn a_committed_local_config_is_refused_in_a_clone() {
    for (file, part) in [(LOCAL, LOCAL), (".maw/config.toml", ".maw/config.toml")] {
        let origin = Fixture::new();
        origin.write(file, &origin.validation());
        git(&origin.root, &["add", "-f", file]);
        git(&origin.root, &["commit", "-qm", "config"]);

        let f = origin.cloned();
        f.maw_ok(&["init"]);
        let work = f.maw(&["ws", "create", "w", "--from", "main"]);
        if work.status.success() {
            std::fs::write(f.ws("w").join("w.txt"), "x\n").expect("write");
            git(&f.ws("w"), &["add", "-A"]);
            git(&f.ws("w"), &["commit", "-qm", "w"]);
        }
        let says = ["is committed", part, "git rm -r --cached"];
        f.refused(&Fixture::merge_args("w"), &says);
        assert!(!origin.ran(), "{file}");

        // Out of the index is not enough: the last commit still has it.
        git(&f.root, &["rm", "-q", "-r", "--cached", part]);
        f.refused(&Fixture::merge_args("w"), &says);
        git(&f.root, &["commit", "-qm", "untrack"]);
        assert!(f.root.join(file).exists());
        f.maw_ok(&["epoch", "sync"]);
        f.work("late");
        f.maw_ok(&Fixture::merge_args("late"));
        assert!(origin.ran(), "{file}: the user kept it, so it runs");
    }
}

/// The local config, or a directory above it, is a link into the repository or
/// a repository of its own: the content can still come through git.
#[test]
fn a_config_that_is_only_a_way_to_committed_content_is_refused() {
    use std::os::unix::fs::symlink;
    type Setup = fn(&Fixture);
    let cases: [(&str, Setup); 5] = [
        ("config.toml is a symlink", |f| {
            std::fs::remove_file(f.root.join(LOCAL)).expect("remove");
            symlink("../../policy.toml", f.root.join(LOCAL)).expect("symlink");
        }),
        ("config.toml is a symlink", |f| {
            symlink("../policy.toml", f.root.join("tmp-link")).expect("symlink");
            std::fs::rename(f.root.join("tmp-link"), f.root.join(".maw/config.toml"))
                .expect("rename");
        }),
        (".maw/manifold is a symlink", |f| {
            let (at, away) = (f.root.join(".maw/manifold"), f.root.join("tools"));
            std::fs::rename(&at, &away).expect("rename");
            f.write("tools/config.toml", &f.validation());
            symlink("../tools", &at).expect("symlink");
        }),
        (".maw is a symlink", |f| {
            f.write(LOCAL, &f.validation());
            std::fs::rename(f.root.join(".maw"), f.dir.path().join("maw")).expect("rename");
            symlink(f.dir.path().join("maw"), f.root.join(".maw")).expect("symlink");
        }),
        (".maw/manifold is a git repository", |f| {
            f.write(LOCAL, &f.validation());
            git(&f.root.join(".maw/manifold"), &["init", "-q"]);
        }),
    ];
    for (says, setup) in cases {
        let f = Fixture::new();
        f.write("policy.toml", &f.validation());
        git(&f.root, &["add", "policy.toml"]);
        git(&f.root, &["commit", "-qm", "policy"]);
        f.maw_ok(&["epoch", "sync"]);
        f.work("w");
        setup(&f);
        let main = git(&f.root, &["rev-parse", "main"]);
        f.refused(&Fixture::merge_args("w"), &[says, "To fix"]);
        f.refused(&Fixture::check_args("w"), &[says]);
        assert_eq!(git(&f.root, &["rev-parse", "main"]), main, "{says}");
        assert!(!f.ran(), "{says}");
    }
}

/// The same in the v2 layout, whose root is a bare repository.
#[test]
fn a_v2_config_linked_into_a_worktree_is_refused() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-q", "--bare", ".git"]);
    std::fs::create_dir_all(root.join(".manifold")).expect("mkdir");
    std::fs::create_dir_all(root.join("ws/default")).expect("mkdir");
    std::fs::write(
        root.join("ws/default/policy.toml"),
        "[merge.validation]\ncommand = \"true\"\n",
    )
    .expect("write");
    let config = root.join(".manifold/config.toml");
    std::os::unix::fs::symlink("../ws/default/policy.toml", &config).expect("symlink");
    let load = || maw_core::config::ManifoldConfig::load_for_root(root);
    let err = load().expect_err("refused").to_string();
    assert!(err.contains(".manifold/config.toml is a symlink"), "{err}");

    std::fs::remove_file(&config).expect("remove");
    std::fs::write(&config, "[merge.validation]\ncommand = \"true\"\n").expect("write");
    assert!(
        load()
            .expect("a plain file")
            .config
            .merge
            .validation
            .has_commands()
    );
}

/// The path to the repository itself may contain links.
#[test]
fn a_linked_repository_root_is_fine() {
    let f = Fixture::new();
    f.work("w");
    f.write(LOCAL, &f.validation());
    let link = f.dir.path().join("link");
    std::os::unix::fs::symlink(&f.root, &link).expect("symlink");
    let out = run(
        maw_bin().to_str().expect("path"),
        &link,
        &Fixture::merge_args("w"),
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(f.ran());
}

/// A workspace adds the config: the merge that lands it does not run it, and
/// neither does the next one.
#[test]
fn a_merged_config_is_not_run() {
    let f = Fixture::new();
    f.work("next");
    f.maw_ok(&["ws", "create", "w", "--from", "main"]);
    let config = f.ws("w").join(LOCAL);
    std::fs::create_dir_all(config.parent().expect("parent")).expect("mkdir");
    std::fs::write(&config, f.validation()).expect("write");
    git(&f.ws("w"), &["add", "-f", LOCAL]);
    git(&f.ws("w"), &["commit", "-qm", "config"]);

    let first = text(&f.maw(&Fixture::merge_args("w")));
    assert!(!f.ran(), "{first}");
    let _ = f.maw(&["ws", "sync", "next"]);
    let second = f.maw(&Fixture::merge_args("next"));
    assert!(!f.ran(), "{}", text(&second));
    if git(&f.root, &["ls-tree", "-r", "--name-only", "main"]).contains(LOCAL) {
        assert!(!second.status.success(), "{}", text(&second));
        assert!(text(&second).contains("is committed"), "{}", text(&second));
    }
}

/// `.maw/config.toml` is meant to be committed. Without commands in it, the
/// local config next to it still works.
#[test]
fn a_committed_bootstrap_config_does_not_block_the_local_one() {
    let f = Fixture::new();
    f.write(".maw/config.toml", "[repo]\nbranch = \"main\"\n");
    git(&f.root, &["add", "-f", ".maw/config.toml"]);
    git(&f.root, &["commit", "-qm", "config"]);
    f.maw_ok(&["epoch", "sync"]);
    f.write(LOCAL, &f.validation());
    f.work("w");
    f.maw_ok(&Fixture::merge_args("w"));
    assert!(f.ran());
}

/// Merge drivers run commands too.
#[test]
fn committed_merge_drivers_are_refused() {
    let f = Fixture::new();
    f.work("w");
    let drivers = format!(
        "[[merge.drivers]]\nmatch = \"*.txt\"\nkind = \"regenerate\"\ncommand = \"{}\"\n",
        f.command()
    );
    f.write(LOCAL, &drivers);
    git(&f.root, &["add", "-f", LOCAL]);
    let says = ["is committed", "git rm -r --cached"];
    f.refused(&Fixture::merge_args("w"), &says);
    f.refused(&Fixture::check_args("w"), &says);
    f.refused(&["ws", "sync", "w"], &says);
    assert!(!f.ran());
}
