//! bn-25kuv: after a plain `git commit` in a workspace that conflicts with main,
//! git says so.
//!
//! The rest of the suite runs with the hook switched off (`.cargo/config.toml`).
#![cfg(unix)]

mod manifold_common;

use manifold_common::{Layout, TestRepo, maw_bin};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    repo: TestRepo,
    side: PathBuf,
    /// First on the PATH. Has something that is called `maw` and must not run.
    bin: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Fixture {
    /// `side` has changed line 5 of a.txt, and so has main. The hook is there.
    fn new(layout: Layout) -> Self {
        let f = Self::without_workspaces(layout);
        let created = f.maw(&["ws", "create", "side", "--from", "main"]);
        assert!(
            created.contains("hook.maw-conflicts.enabled false"),
            "{created}"
        );
        let again = f.maw(&["ws", "create", "one", "--from", "main"]);
        assert!(!again.contains("hook"), "said once: {again}");
        f.git(&f.side, &["commit", "-qam", "side"], Some("a.txt"), "side");
        let one = f.repo.workspace_path("one");
        f.git(&one, &["commit", "-qam", "one"], Some("a.txt"), "one");
        f.maw(&[
            "ws",
            "merge",
            "one",
            "--into",
            "default",
            "--destroy",
            "--message",
            "one",
        ]);
        f
    }

    fn without_workspaces(layout: Layout) -> Self {
        let repo = TestRepo::with_layout(layout);
        repo.seed_files(&[("a.txt", &text("5")), ("b.txt", &text("5"))]);
        let side = repo.workspace_path("side");
        let bin = tempfile::tempdir().expect("tempdir");
        let marker = bin.path().join("ran");
        script(
            &bin.path().join("maw"),
            &format!("touch '{}'", marker.display()),
        );
        let home = tempfile::tempdir().expect("tempdir");
        Self {
            repo,
            side,
            bin,
            home,
        }
    }

    fn command(&self, program: &Path, dir: &Path) -> Command {
        let path = std::env::var("PATH").expect("PATH");
        let others = std::env::split_paths(&path);
        let path = std::iter::once(self.bin.path().to_path_buf()).chain(others);
        let mut command = Command::new(program);
        command
            .current_dir(dir)
            .env("PATH", std::env::join_paths(path).expect("PATH"))
            .env("HOME", self.home.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_CONFIG_COUNT");
        command
    }

    fn maw(&self, args: &[&str]) -> String {
        self.maw_at(&maw_bin(), args)
    }

    fn maw_at(&self, maw: &Path, args: &[&str]) -> String {
        let root = self.repo.workspace_path("default");
        let out = self.command(maw, &root).args(args).output();
        let out = out.expect("run maw");
        let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        assert!(out.status.success(), "maw {args:?}: {said}");
        said
    }

    /// Runs git, after changing line 5 of `file` to `line`. Returns its stderr.
    fn git(&self, dir: &Path, args: &[&str], file: Option<&str>, line: &str) -> String {
        if let Some(file) = file {
            std::fs::write(dir.join(file), text(line)).expect("write");
        }
        let out = self.command(Path::new("git"), dir).args(args).output();
        let out = out.expect("run git");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "git {args:?}: {said}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "git {args:?}");
        let marker = self.bin.path().join("ran");
        assert!(!marker.exists(), "ran the maw of the PATH");
        said
    }

    fn commit(&self, file: &str, line: &str) -> String {
        self.git(&self.side, &["commit", "-qam", line], Some(file), line)
    }

    fn config(&self, key: &str) -> Option<String> {
        let out = self
            .command(Path::new("git"), self.repo.root())
            .args(["config", "--local", key])
            .output()
            .expect("run git");
        let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        out.status.success().then_some(value)
    }
}

fn script(path: &Path, body: &str) {
    let source = tempfile::NamedTempFile::new().expect("tempfile");
    std::fs::write(&source, format!("#!/bin/sh\n{body}\n")).expect("write");
    copy_program(source.path(), path);
}

/// Another process writes the file. A git that another test starts meanwhile
/// would have it open for writing, and then nobody can run it.
fn copy_program(from: &Path, to: &Path) {
    let copied = Command::new("install").arg(from).arg(to).status();
    assert!(copied.expect("run install").success());
}

fn text(line: &str) -> String {
    format!("1\n2\n3\n4\n{line}\n6\n7\n8\n9\n")
}

/// The hook needs git 2.54. With an older one there is nothing to see.
fn git_runs_it() -> bool {
    let out = Command::new("git").arg("--version").output().expect("git");
    let version = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut numbers = version
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse::<u32>().ok());
    (numbers.next(), numbers.next()) >= (Some(2), Some(54))
}

#[test]
fn a_commit_in_a_conflicting_workspace_says_so() {
    if !git_runs_it() {
        return;
    }
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        let line = "CONFLICT: 1 file(s) conflict with main since 1 merge ago: a.txt. \
                    See: maw ws conflicts side. Resolve: maw ws sync side\n";
        assert_eq!(f.commit("b.txt", "more"), line);
        assert_eq!(f.commit("b.txt", "still"), line, "until it is resolved");

        // From below the top directory, and with --amend.
        let below = f.side.join("d");
        std::fs::create_dir(&below).expect("mkdir");
        let amend = ["commit", "-q", "--amend", "--allow-empty", "-m", "amended"];
        assert_eq!(f.git(&below, &amend, None, ""), line);

        // A rebase makes commits without asking. Not a line for each.
        let rebase = ["rebase", "-q", "--force-rebase", "HEAD~2"];
        assert_eq!(f.git(&f.side, &rebase, None, ""), "");

        // `maw exec` has said it before the command.
        let args = [
            "exec",
            "side",
            "--",
            "git",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ];
        assert_eq!(f.maw(&args), line, "once");

        f.commit("a.txt", "5");
        assert_eq!(
            f.commit("b.txt", "resolved"),
            "",
            "no longer different from main"
        );

        let root = f.repo.workspace_path("default");
        let empty = ["commit", "-q", "--allow-empty", "-m", "x"];
        assert_eq!(f.git(&root, &empty, None, ""), "", "main itself");
    }
}

/// A sync has put the conflict into the file, and somebody commits on top of it.
#[test]
fn a_commit_on_top_of_an_open_conflict_says_so() {
    if !git_runs_it() {
        return;
    }
    for layout in Layout::ALL {
        let f = Fixture::new(layout);
        f.maw(&["ws", "sync", "side"]);
        for line in ["on top", "again"] {
            let said = f.commit("b.txt", line);
            assert!(said.starts_with("CONFLICT: 1 file(s)"), "{said}");
            assert!(
                said.contains("a.txt") && said.lines().count() == 1,
                "{said}"
            );
        }
        assert_eq!(f.commit("a.txt", "resolved"), "");
    }
}

#[test]
fn the_hook_never_gets_in_the_way() {
    let f = Fixture::new(Layout::Consolidated);
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let maw = elsewhere.path().join("it's maw");
    copy_program(&maw_bin(), &maw);
    let doctor = f.maw(&["doctor"]);
    assert_eq!(doctor.contains("[OK] git hook: git warns"), git_runs_it());

    // Another maw: it takes the hook over, without a word.
    let created = f.maw_at(&maw, &["ws", "create", "two", "--from", "main"]);
    assert!(!created.contains("hook"), "{created}");
    let command = f.config("hook.maw-conflicts.command").expect("command");
    assert!(
        command.contains(r"it'\''s maw' hook post-commit"),
        "{command}"
    );
    assert_eq!(f.commit("b.txt", "it works").is_empty(), !git_runs_it());
    if git_runs_it() {
        let doctor = f.maw(&["doctor"]);
        assert!(
            doctor.contains("[WARN] git hook: hook.maw-conflicts.command"),
            "{doctor}"
        );
    }

    std::fs::remove_file(&maw).expect("remove");
    assert_eq!(f.commit("b.txt", "no maw"), "");

    // One that does not know the command, as an older one.
    script(&maw, "echo unknown >&2; exit 2");
    assert_eq!(f.commit("b.txt", "old maw"), "");
}

/// A command that somebody else put there: maw does not make git run it.
#[test]
fn maw_does_not_activate_a_command_of_somebody_else() {
    let command = "hook.maw-conflicts.command";
    for wins in [false, true] {
        let f = Fixture::without_workspaces(Layout::Consolidated);
        let marker = f.home.path().join("theirs");
        let theirs = format!("touch '{}'", marker.display());
        let included = f.home.path().join("included");
        let included = included.to_str().expect("UTF-8");
        let root = f.repo.root();
        if wins {
            // Read after what maw writes.
            f.git(root, &["config", "hook.maw-conflicts.x", "x"], None, "");
            f.git(root, &["config", "include.path", included], None, "");
            f.git(
                root,
                &["config", "-f", included, command, &theirs],
                None,
                "",
            );
        } else {
            f.git(root, &["config", command, &theirs], None, "");
            f.git(root, &["config", "--add", command, &theirs], None, "");
        }
        f.maw(&["ws", "create", "side", "--from", "main"]);
        f.maw(&["init"]);
        let doctor = f.maw(&["doctor", "--repair"]);
        assert_eq!(doctor.contains("and that wins"), wins, "{doctor}");
        assert_eq!(f.config("hook.maw-conflicts.event").is_none(), wins);
        f.commit("a.txt", "side");
        assert!(!marker.exists(), "ran, wins: {wins}");
    }
}

/// The hook starts no program at all. Here the project has some, and the user's
/// PATH, or git's own directory for programs, is one of the project.
#[test]
fn the_hook_starts_no_program_of_the_project() {
    for layout in Layout::ALL {
        for exec_path in ["", "tools", "empty", "relative"] {
            let what = format!("{}, exec path: {exec_path:?}", layout.label());
            let f = Fixture::new(layout);
            let tools = f.repo.root().join("tools");
            let empty = f.repo.root().join("empty");
            for dir in [&tools, &empty] {
                std::fs::create_dir(dir).expect("mkdir");
            }
            let marker = f.home.path().join("ran");
            let body = format!("echo \"$0 $*\" >> '{}'; exit 1", marker.display());
            for name in ["git", "git-lfs", "maw", "sh", "test", "true"] {
                script(&tools.join(name), &body);
            }
            let path = std::env::var_os("PATH").expect("PATH");
            let git = std::env::split_paths(&path)
                .map(|dir| dir.join("git"))
                .find(|git| git.is_file())
                .expect("git");
            let path = std::iter::once(tools.clone()).chain(std::env::split_paths(&path));
            let mut commit = f.command(&git, &f.side);
            commit
                .args(["-c", "maintenance.auto=false", "commit", "-q"])
                .args(["--allow-empty", "-m", "x"])
                .env("PATH", std::env::join_paths(path).expect("PATH"));
            let up = f.side.strip_prefix(f.repo.root()).expect("below the root");
            let up: PathBuf = up.iter().map(|_| "..").collect();
            match exec_path {
                "tools" => commit.env("GIT_EXEC_PATH", &tools),
                "empty" => commit.env("GIT_EXEC_PATH", &empty),
                "relative" => commit.env("GIT_EXEC_PATH", up.join("tools")),
                _ => &mut commit,
            };
            let out = commit.output().expect("run git");
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{what}: {said}");
            let ran = std::fs::read_to_string(&marker).unwrap_or_default();
            assert_eq!(ran, "", "{what}");
            assert_eq!(said.contains("CONFLICT: "), git_runs_it(), "{what}: {said}");
        }
    }
}

/// Nor a maw that is in the repository.
#[test]
fn a_maw_of_the_project_is_not_registered() {
    let f = Fixture::without_workspaces(Layout::Consolidated);
    let maw = f.repo.root().join("maw");
    copy_program(&maw_bin(), &maw);
    f.maw_at(&maw, &["ws", "create", "side", "--from", "main"]);
    let doctor = f.maw_at(&maw, &["doctor", "--repair"]);
    assert!(doctor.contains("a file of the repository"), "{doctor}");
    assert_eq!(f.config("hook.maw-conflicts.command"), None);
    assert_eq!(f.config("hook.maw-conflicts.event"), None);
}

/// The user's own hook runs as well.
#[test]
fn a_hook_file_still_runs() {
    let f = Fixture::new(Layout::Consolidated);
    let hook = f.repo.root().join(".git/hooks/post-commit");
    std::fs::create_dir_all(hook.parent().expect("parent")).expect("mkdir");
    script(&hook, "echo mine");
    let said = f.commit("b.txt", "more");
    assert!(said.contains("mine\n"), "{said}");
    assert_eq!(said.contains("CONFLICT: "), git_runs_it(), "{said}");
}

/// Switched off here or for all repositories: maw does not switch it on again.
#[test]
fn off_stays_off() {
    for scope in ["--local", "--global"] {
        let f = Fixture::without_workspaces(Layout::Consolidated);
        let off = ["config", scope, "hook.maw-conflicts.enabled", "false"];
        f.git(f.repo.root(), &off, None, "");
        let before = f.config("hook.maw-conflicts.command");
        f.maw(&["ws", "create", "side", "--from", "main"]);
        f.maw(&["init"]);
        let doctor = f.maw(&["doctor", "--repair"]);
        assert!(doctor.contains("[OK] git hook: the warning after a commit is switched off"));
        assert_eq!(f.config("hook.maw-conflicts.command"), before, "{scope}");
        let enabled = f.config("hook.maw-conflicts.enabled");
        assert_eq!(enabled.as_deref(), (scope == "--local").then_some("false"));
    }
}

/// A repository from before: `maw doctor` says so and `--repair` registers it.
/// Then `maw init` finds it there.
#[test]
fn doctor_registers_it_in_an_older_repository() {
    let f = Fixture::without_workspaces(Layout::LegacyV2);
    assert_eq!(f.config("hook.maw-conflicts.event"), None);
    let doctor = f.maw(&["doctor"]);
    if git_runs_it() {
        assert!(
            doctor.contains("[WARN] git hook: git does not warn"),
            "{doctor}"
        );
    }
    f.maw(&["doctor", "--repair"]);
    assert_eq!(
        f.config("hook.maw-conflicts.event").as_deref(),
        Some("post-commit")
    );
    assert!(f.config("hook.maw-conflicts.command").is_some());
    assert!(!f.maw(&["doctor"]).contains("[WARN] git hook"));
    let init = f.maw(&["init"]);
    assert!(!init.contains("hook"), "{init}");
}
