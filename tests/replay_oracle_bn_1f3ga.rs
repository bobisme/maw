//! bn-1f3ga: replaying a workspace onto a newer epoch must not put old
//! content over the epoch's.
//!
//! Random histories, driven through the real `maw` binary: a workspace edits
//! files, takes edits back, changes modes, adds and deletes files and merges
//! main by itself, while main moves on. The replay oracle
//! (`maw::assurance::oracle_replay`) judges every replay.
//!
//! Knobs: `REPLAY_SEEDS` (default 16), `REPLAY_FIRST_SEED` (default 0).
#![cfg(feature = "assurance")]

mod manifold_common;

use std::fmt::Write as _;
use std::path::Path;

use manifold_common::{TestRepo, git_ok, git_raw};
use maw::assurance::oracle_replay::{ReplayFaithfulness, check_replay};

const FILES: [&str; 7] = [
    "f0.txt",
    "f1.txt",
    "f2.txt",
    "dir/f3.txt",
    "dir/f4.txt",
    "r5.txt",
    "dir/r6.txt",
];
const LINES: u64 = 30;

/// `SplitMix64`: a fixed stream per seed, with no dependency.
struct Rng(u64);

impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    const fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn file(&mut self) -> &'static str {
        FILES[usize::try_from(self.below(FILES.len() as u64)).expect("small")]
    }
}

fn env(var: &str, default: u64) -> u64 {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn commit(dir: &Path, message: &str) {
    git_ok(dir, &["add", "-A"]);
    if !git_ok(dir, &["status", "--porcelain"]).trim().is_empty() {
        git_ok(dir, &["commit", "-qm", message]);
    }
}

/// One random change of one file in `dir`, committed.
fn change(dir: &Path, rng: &mut Rng, tag: &str) -> String {
    let file = rng.file();
    let path = dir.join(file);
    let to = rng.file();
    let what = match rng.below(12) {
        10 | 11 if path.exists() && !dir.join(to).exists() => {
            std::fs::create_dir_all(dir.join(to).parent().expect("parent")).expect("mkdir");
            std::fs::rename(&path, dir.join(to)).expect("rename");
            commit(dir, &format!("{tag}: rename {file} to {to}"));
            return format!("{tag} renames {file} to {to}");
        }
        0 if path.exists() => {
            std::fs::remove_file(&path).expect("delete");
            "delete"
        }
        1 | 2 if path.exists() => {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode ^ 0o111))
                .expect("chmod");
            "chmod"
        }
        _ => {
            let old = std::fs::read_to_string(&path).unwrap_or_default();
            let mut lines: Vec<String> = old.lines().map(ToOwned::to_owned).collect();
            // No two lines alike: else there is more than one right merge.
            for i in lines.len()..usize::try_from(LINES).expect("small") {
                lines.push(format!("new {i}"));
            }
            let at = usize::try_from(rng.below(LINES)).expect("small");
            lines[at] = format!("{tag} {}", rng.below(1000));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, lines.join("\n") + "\n").expect("write");
            "edit"
        }
    };
    commit(dir, &format!("{tag}: {what} {file}"));
    format!("{tag} {what} {file}")
}

fn run_seed(seed: u64, merges: &mut u64) -> (u64, Vec<String>) {
    let mut rng = Rng(seed);
    let repo = TestRepo::new();
    let body: String = (0..LINES).fold(String::new(), |mut s, i| {
        let _ = writeln!(s, "line {i}");
        s
    });
    let seeded: Vec<(&str, String)> = FILES[..4]
        .iter()
        .enumerate()
        .map(|(i, f)| (*f, format!("file {i}\n{body}")))
        .collect();
    let seeded: Vec<(&str, &str)> = seeded.iter().map(|(f, c)| (*f, c.as_str())).collect();
    repo.seed_files(&seeded);
    for ws in ["side", "mover"] {
        repo.maw_ok(&["ws", "create", "--persistent", ws]);
    }
    let side = repo.workspace_path("side");
    let mover = repo.workspace_path("mover");

    let mut oracle = ReplayFaithfulness::new();
    let mut log: Vec<String> = Vec::new();
    for step in 0..20 {
        match rng.below(10) {
            0..=2 => log.push(change(&side, &mut rng, "side")),
            3 | 4 => {
                // Take the workspace's changes to one file back.
                let file = rng.file();
                let base = git_ok(&side, &["merge-base", "HEAD", &repo.current_epoch()]);
                let restored = git_raw(&side, &["checkout", base.trim(), "--", file]);
                if restored.status.success() {
                    commit(&side, &format!("side: take back {file}"));
                    log.push(format!("side takes back {file}"));
                }
            }
            5 | 6 => {
                let epoch = repo.current_epoch();
                let before = repo.workspace_head("side");
                let pull = git_raw(
                    &side,
                    &[
                        "merge",
                        "-q",
                        "--no-ff",
                        "-X",
                        "ours",
                        "-m",
                        "side: merge main",
                        &epoch,
                    ],
                );
                if pull.status.success() {
                    // Not if it was already up to date.
                    if repo.workspace_head("side") != before {
                        *merges += 1;
                        log.push("side merges main".to_owned());
                    }
                } else {
                    git_ok(&side, &["merge", "--abort"]);
                }
            }
            _ => {
                repo.maw_ok(&["ws", "sync", "mover"]);
                log.push(change(&mover, &mut rng, "main"));
                if rng.below(2) == 0 {
                    log.push(change(&mover, &mut rng, "main"));
                }
                // side is replayed before its next git command (or by sync, if
                // that conflicts), or by sync, or stays behind (only then does
                // it have something of main to merge itself).
                let (exec, sync) = match rng.below(4) {
                    0 => (true, true),
                    1 => (false, true),
                    _ => (false, false),
                };
                oracle.before(repo.root()).expect("heads");
                let _ = repo.maw_raw(&["ws", "merge", "mover", "--message", "main moves"]);
                if exec {
                    let _ = repo.maw_raw(&["exec", "side", "--", "git", "status"]);
                }
                if sync {
                    let _ = repo.maw_raw(&["ws", "sync", "side"]);
                }
                log.push(format!("main moves (exec: {exec}, sync: {sync})"));
                let found = oracle.after(repo.root()).expect("judged");
                if !found.is_empty() {
                    let mut out: Vec<String> = found.iter().map(ToString::to_string).collect();
                    out.push(format!("seed {seed}, step {step}: {}", log.join("; ")));
                    return (oracle.replays_judged(), out);
                }
                // Settle conflicts, so that the next steps start clean.
                let _ = repo.maw_raw(&["ws", "resolve", "side", "--keep", "side"]);
                commit(&side, "side: resolve");
            }
        }
    }
    (oracle.replays_judged(), Vec::new())
}

#[test]
fn random_replays_keep_both_sides_changes() {
    let first = env("REPLAY_FIRST_SEED", 0);
    let seeds = env("REPLAY_SEEDS", 16);
    let mut judged = 0;
    let mut merges = 0;
    let mut violations = Vec::new();
    for seed in first..first + seeds {
        let (n, v) = run_seed(seed, &mut merges);
        judged += n;
        violations.extend(v);
    }
    eprintln!("replay oracle: {judged} replays judged, {merges} merges of main, {seeds} seeds");
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(judged > seeds, "too few replays judged: {judged}");
    assert!(merges > 0, "no workspace ever merged main");
}

/// The workspace and main delete a file, and main adds it again. In between, a
/// commit of the workspace that is not its last had a conflict. So the original
/// commits are replayed, and main's new file conflicts with the deletion.
#[test]
fn a_replay_of_the_original_commits_is_right() {
    let (judged, violations) = run_seed(90084, &mut 0);
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(judged > 6, "{judged}");
}

/// The files of a workspace's HEAD. Markers have the name of the workspace.
fn files_of(dir: &Path, name: &str) -> Vec<String> {
    let list = git_ok(dir, &["ls-tree", "-r", "HEAD"]);
    list.lines()
        .map(|line| {
            let (meta, path) = line.split_once('\t').expect("ls-tree");
            let (mode, blob) = (&meta[..6], &meta[12..]);
            let content = git_ok(dir, &["cat-file", "-p", blob]);
            format!("{mode} {path}\n{}", content.replace(name, "side"))
        })
        .collect()
}

/// bn-1c0yx: `side` is synced each time main moves, with its conflicts open.
/// Returns how many syncs left a conflict and how many ended one, and what is
/// wrong.
#[expect(clippy::too_many_lines, reason = "one history, step by step")]
fn run_open_seed(seed: u64) -> (u64, u64, Vec<String>) {
    let mut rng = Rng(seed);
    let repo = TestRepo::new();
    let body: String = (0..LINES).fold(String::new(), |mut s, i| {
        let _ = writeln!(s, "line {i}");
        s
    });
    let seeded: Vec<(&str, String)> = FILES[..4]
        .iter()
        .enumerate()
        .map(|(i, f)| (*f, format!("file {i}\n{body}")))
        .collect();
    let seeded: Vec<(&str, &str)> = seeded.iter().map(|(f, c)| (*f, c.as_str())).collect();
    repo.seed_files(&seeded);
    for ws in ["side", "twin", "mover"] {
        repo.maw_ok(&["ws", "create", "--persistent", ws]);
    }
    let [side, twin, mover] = ["side", "twin", "mover"].map(|ws| repo.workspace_path(ws));
    let base = repo.current_epoch();
    let head = |dir: &Path| git_ok(dir, &["rev-parse", "HEAD"]).trim().to_owned();
    let is_open = |dir: &Path| {
        let grep = ["grep", "-qE", "^(<<<<<<< |# modify/delete)", "HEAD"];
        git_raw(dir, &grep).status.success()
    };

    let mut log: Vec<String> = Vec::new();
    for _ in 0..=rng.below(3) {
        log.push(change(&side, &mut rng, "side"));
    }
    // The last commit that somebody made in `side`: what every replay is of.
    let mut own = head(&side);
    git_ok(&twin, &["checkout", "-q", "--detach", &own]);
    let (mut open, mut ended) = (0, 0);
    let mut was_open = false;
    let mut resolved = false;
    for step in 0..8 {
        repo.maw_ok(&["ws", "sync", "mover"]);
        if rng.below(6) == 0 {
            git_ok(&mover, &["rm", "-rqf", "--ignore-unmatch", "."]);
            git_ok(&mover, &["checkout", &base, "--", "."]);
            commit(&mover, "main: take everything back");
            log.push("main takes everything back".to_owned());
        }
        for _ in 0..rng.below(3) {
            let back = rng.file();
            let restores = rng.below(3) == 0
                && git_raw(&mover, &["checkout", &base, "--", back])
                    .status
                    .success();
            if restores {
                commit(&mover, "main: take back");
                log.push(format!("main takes back {back}"));
            } else {
                log.push(change(&mover, &mut rng, "main"));
            }
        }
        // Refused if there is nothing to merge.
        let _ = repo.maw_raw(&["ws", "merge", "mover", "--message", "main moves"]);
        if rng.below(3) == 0 {
            repo.maw_ok(&["exec", "side", "--", "git", "status"]);
        }
        let sync = repo.maw_raw(&["ws", "sync", "side"]);
        log.push("sync".to_owned());

        let epoch = repo.current_epoch();
        let new = head(&side);
        let mut wrong: Vec<String> = Vec::new();
        if git_raw(&side, &["merge-base", "--is-ancestor", &epoch, "HEAD"])
            .status
            .success()
        {
            let found = check_replay(repo.root(), "side", &own, &new, &epoch).expect("judged");
            wrong.extend(found.iter().map(ToString::to_string));
        } else {
            wrong.push(String::from_utf8_lossy(&sync.stderr).into_owned());
        }
        for file in files_of(&side, "side") {
            if file
                .lines()
                .filter(|l| l.starts_with("# structured"))
                .count()
                > 1
            {
                wrong.push(format!("nested: {file}"));
            }
        }
        let is_open_now = is_open(&side);
        if !resolved {
            // The way does not matter: one sync at the end gives the same.
            let _ = repo.maw_raw(&["ws", "sync", "twin"]);
            let (a, b) = (files_of(&side, "side"), files_of(&twin, "twin"));
            for (a, b) in a.iter().zip(&b).filter(|(a, b)| a != b) {
                wrong.push(format!("synced each time:\n{a}\nsynced once:\n{b}"));
            }
            if a.len() != b.len() {
                wrong.push(format!("{} files, {} with one sync", a.len(), b.len()));
            }
            // Without a conflict, its commits are now based on this main.
            if is_open(&twin) {
                repo.maw_ok(&["ws", "sync", "twin", "--undo"]);
            }
        }
        if !wrong.is_empty() {
            wrong.push(format!("seed {seed}, step {step}: {}", log.join("; ")));
            return (open, ended, wrong);
        }
        open += u64::from(is_open_now);
        ended += u64::from(was_open && !is_open_now);
        was_open = is_open_now;
        // Made from `own` still, or a normal commit now.
        let table = format!("refs/manifold/conflicts/{new}");
        let table = git_raw(&side, &["rev-parse", "-q", "--verify", &table]);
        if !table.status.success() {
            own = new;
        }
        if is_open_now && rng.below(5) == 0 {
            let _ = repo.maw_raw(&["ws", "resolve", "side", "--keep", "side"]);
            commit(&side, "side: resolve");
            if is_open(&side) {
                let what = format!("seed {seed}: not resolved: {}", log.join("; "));
                return (open, ended, vec![what]);
            }
            log.push("side resolves".to_owned());
            own = head(&side);
            (resolved, was_open) = (true, false);
        }
    }
    (open, ended, Vec::new())
}

#[test]
fn random_replays_of_open_conflicts() {
    let first = env("REPLAY_FIRST_SEED", 0);
    let seeds = env("REPLAY_SEEDS", 16);
    let (mut open, mut ended) = (0, 0);
    let mut violations = Vec::new();
    for seed in first..first + seeds {
        let (o, e, wrong) = run_open_seed(seed);
        open += o;
        ended += e;
        violations.extend(wrong);
    }
    eprintln!("open conflicts: {open} syncs left one, {ended} ended one, {seeds} seeds");
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(open > seeds && ended > 0, "too few: {open}, {ended}");
}

/// Runs jj without the user's configuration.
fn jj(dir: &Path, args: &[&str]) -> std::process::Output {
    let mut jj = std::process::Command::new("jj");
    jj.args(args)
        .current_dir(dir)
        .env("JJ_CONFIG", "/dev/null")
        .env("JJ_USER", "t")
        .env("JJ_EMAIL", "t@example.invalid");
    jj.output().expect("run jj")
}

fn jj_ok(dir: &Path, args: &[&str]) -> String {
    let out = jj(dir, args);
    assert!(out.status.success(), "jj {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A new commit on `parent` with the files that `commit` of the maw repository
/// has. Returns its change id.
fn jj_commit(dir: &Path, parent: &str, maw: &Path, commit: &str) -> String {
    jj_ok(dir, &["new", "--quiet", parent, "-m", "x"]);
    for file in FILES {
        let path = dir.join(file);
        let content = git_raw(maw, &["show", &format!("{commit}:{file}")]);
        if content.status.success() {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, content.stdout).expect("write");
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    let id = jj_ok(dir, &["log", "--no-graph", "-r", "@", "-T", "change_id"]);
    id.trim().to_owned()
}

/// One change without what jj and maw see differently: jj does not follow a
/// rename, and two edits next to each other are a conflict for only one of them.
///
/// Only changes a file of `files`, and only deletes one of `may_go`. Returns which.
fn plain_change(
    dir: &Path,
    rng: &mut Rng,
    tag: &str,
    files: &[&'static str],
    may_go: &[&str],
) -> &'static str {
    let file = files[usize::try_from(rng.below(files.len() as u64)).expect("small")];
    let path = dir.join(file);
    if rng.below(5) == 0 && path.exists() && may_go.contains(&file) {
        std::fs::remove_file(&path).expect("delete");
    } else {
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let mut lines: Vec<String> = old.lines().map(ToOwned::to_owned).collect();
        for i in lines.len()..usize::try_from(LINES).expect("small") {
            lines.push(format!("new {i} in {}", path.display()));
        }
        // Few places, so that they often meet.
        let at = usize::try_from(rng.below(3) * 10 + 3).expect("small");
        lines[at] = format!("{tag} {}", rng.below(1000));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, lines.join("\n") + "\n").expect("write");
    }
    commit(dir, tag);
    file
}

/// Whether `git merge` of `commit` and main has a conflict in this file.
fn merge_conflicts(dir: &Path, commit: &str, file: &str) -> bool {
    let main = git_ok(dir, &["rev-parse", "refs/manifold/epoch/current"]);
    let merge = ["merge-tree", "--write-tree", "--name-only", "--no-messages"];
    let merged = git_raw(dir, &[&merge[..], &[main.trim(), commit]].concat());
    // The first line is the tree. 1: there are conflicts.
    let files = String::from_utf8_lossy(&merged.stdout).into_owned();
    merged.status.code() == Some(1) && files.lines().skip(1).any(|line| line == file)
}

/// bn-1c0yx: the reference. After each move of main, `maw ws sync` leaves a
/// conflict in the same files as `jj rebase`, and the others are the same.
///
/// jj, too, starts from the original commits as long as there is a conflict: a
/// second `jj rebase` of the result can lose a change. If main makes the same one
/// and then takes it back, jj has forgotten that the workspace made it ("same-change
/// rule" in jj's documentation). maw has not.
///
/// jj goes commit by commit, and so forgets what a commit and main both changed also
/// if a later commit changes the same place again. maw compares the ends, as `git
/// merge` does, and has a conflict there (bn-2clti). That is right only if `git
/// merge` of the original commits has one in the same file.
///
/// If `on_top` (bn-2n1lm), the workspace also commits on top of open conflicts:
/// changes to other files, and resolutions of one of them. From then on jj cannot
/// start from the original commits, so main deletes nothing there. And a resolution
/// takes nothing of main back: if main does so too, and a later commit changes the
/// same place, that is a conflict for maw and git merge, not for jj (bn-2clti).
#[expect(clippy::too_many_lines, reason = "one history, step by step")]
fn run_jj_seed(seed: u64, on_top: bool) -> (u64, u64, Vec<String>) {
    let mut rng = Rng(seed);
    let repo = TestRepo::new();
    let body = |i: usize| {
        (0..LINES).fold(format!("file {i}\n"), |mut s, n| {
            let _ = writeln!(s, "line {n}");
            s
        })
    };
    let seeded: Vec<(&str, String)> = FILES[..4]
        .iter()
        .enumerate()
        .map(|(i, f)| (*f, body(i)))
        .collect();
    let seeded: Vec<(&str, &str)> = seeded.iter().map(|(f, c)| (*f, c.as_str())).collect();
    repo.seed_files(&seeded);
    for ws in ["side", "mover"] {
        repo.maw_ok(&["ws", "create", "--persistent", ws]);
    }
    let (side, mover) = (repo.workspace_path("side"), repo.workspace_path("mover"));
    let base = repo.current_epoch();

    let tmp = tempfile::tempdir().expect("tempdir");
    let reference = tmp.path();
    jj_ok(reference, &["git", "init", "--quiet", "--no-colocate", "."]);
    let mut main = jj_commit(reference, "root()", &side, &base);
    let mut tip = main.clone();
    let mut first = None;
    for _ in 0..=rng.below(3) {
        let before = repo.workspace_head("side");
        plain_change(&side, &mut rng, "side", &FILES, &FILES);
        let head = repo.workspace_head("side");
        if head != before {
            tip = jj_commit(reference, &tip, &side, &head);
            first.get_or_insert_with(|| tip.clone());
        }
    }
    let first = first.expect("a commit");
    // The last commit that somebody made, or a replay of it without a conflict.
    let mut own = repo.workspace_head("side");

    let (mut open, mut ended, mut was_open) = (0, 0, false);
    let main_deletes: &[&str] = if on_top { &[] } else { &FILES };
    let mut is_on_top = false;
    let mut log = Vec::new();
    for step in 0..6 {
        repo.maw_ok(&["ws", "sync", "mover"]);
        if rng.below(4) == 0 {
            git_ok(&mover, &["rm", "-rqf", "--ignore-unmatch", "."]);
            git_ok(&mover, &["checkout", &base, "--", "."]);
            commit(&mover, "main: take everything back");
            log.push("main takes everything back".to_owned());
        } else {
            let file = plain_change(&mover, &mut rng, "main", &FILES, main_deletes);
            log.push(format!("main: {file}"));
        }
        let _ = repo.maw_raw(&["ws", "merge", "mover", "--message", "main moves"]);
        let _ = repo.maw_raw(&["ws", "sync", "side"]);
        main = jj_commit(reference, &main, &side, &repo.current_epoch());
        let originals = jj_ok(reference, &["op", "log", "--no-graph", "-n1", "-T", "id"]);
        jj_ok(reference, &["rebase", "--quiet", "-s", &first, "-d", &main]);

        let list = jj(reference, &["resolve", "--list", "-r", &tip]);
        let list = String::from_utf8_lossy(&list.stdout).into_owned();
        let conflicts: Vec<&str> = list.lines().filter_map(|l| l.split(' ').next()).collect();
        let mut wrong = Vec::new();
        let mut only_in_maw = false;
        for file in FILES {
            let maw = git_raw(&side, &["show", &format!("HEAD:{file}")]);
            let maw = maw
                .status
                .success()
                .then(|| String::from_utf8_lossy(&maw.stdout).into_owned());
            let is_open = maw.as_ref().is_some_and(|c| c.contains("<<<<<<< "));
            let is_open_in_jj = conflicts.contains(&file);
            if is_open && !is_open_in_jj && !is_on_top && merge_conflicts(&side, &own, file) {
                only_in_maw = true;
                continue;
            }
            if is_open != is_open_in_jj {
                wrong.push(format!("{file}: conflict in maw {is_open}, in jj {list:?}"));
            } else if !is_open {
                let show = jj(reference, &["file", "show", "-r", &tip, file]);
                let jj = show
                    .status
                    .success()
                    .then(|| String::from_utf8_lossy(&show.stdout).into_owned());
                if jj != maw {
                    wrong.push(format!("{file}: maw {maw:?}, jj {jj:?}"));
                }
            }
        }
        if !wrong.is_empty() {
            wrong.push(format!("seed {seed}, step {step}: {}", log.join("; ")));
            return (open, ended, wrong);
        }
        open += u64::from(!conflicts.is_empty() && (is_on_top || !on_top));
        ended += u64::from(was_open && conflicts.is_empty() && (is_on_top || !on_top));
        was_open = !conflicts.is_empty();
        let new = repo.workspace_head("side");
        let table = format!("refs/manifold/conflicts/{new}");
        let table = git_raw(&side, &["rev-parse", "-q", "--verify", &table]);
        if !table.status.success() {
            own = new;
        }
        if on_top && was_open && rng.below(2) == 0 {
            is_on_top = true;
            let mut left = conflicts;
            for _ in 0..=rng.below(2) {
                let before = repo.workspace_head("side");
                let file = if rng.below(3) == 0 && !left.is_empty() {
                    let which = usize::try_from(rng.below(left.len() as u64)).expect("small");
                    let file = left.swap_remove(which);
                    let file = FILES.into_iter().find(|f| *f == file).expect("a file");
                    let main = git_raw(
                        &side,
                        &["show", &format!("{}:{file}", repo.current_epoch())],
                    );
                    let main = String::from_utf8_lossy(&main.stdout).into_owned();
                    let mut lines: Vec<String> = main.lines().map(ToOwned::to_owned).collect();
                    for i in lines.len()..usize::try_from(LINES).expect("small") {
                        lines.push(format!("resolved {i} in {file}"));
                    }
                    let at = usize::try_from(rng.below(3) * 10 + 3).expect("small");
                    lines[at] = format!("resolved {}", rng.below(1000));
                    std::fs::write(side.join(file), lines.join("\n") + "\n").expect("write");
                    commit(&side, "resolve");
                    log.push(format!("side resolves {file}"));
                    file
                } else {
                    let mut others = FILES.to_vec();
                    others.retain(|file| !left.contains(file));
                    let file = plain_change(&side, &mut rng, "top", &others, &FILES[..4]);
                    log.push(format!("side on top: {file}"));
                    file
                };
                if repo.workspace_head("side") == before {
                    continue;
                }
                jj_ok(reference, &["new", "--quiet", &tip, "-m", "on top"]);
                let to = reference.join(file);
                if let Ok(content) = std::fs::read(side.join(file)) {
                    std::fs::create_dir_all(to.parent().expect("parent")).expect("mkdir");
                    std::fs::write(&to, content).expect("write");
                } else {
                    std::fs::remove_file(&to).expect("delete");
                }
                let id = jj_ok(
                    reference,
                    &["log", "--no-graph", "-r", "@", "-T", "change_id"],
                );
                id.trim().clone_into(&mut tip);
            }
        }
        if is_on_top {
            continue;
        }
        let any = format!("conflicts() & {first}::{tip}");
        let any = jj_ok(
            reference,
            &["log", "--no-graph", "-r", &any, "-T", "commit_id"],
        );
        if only_in_maw || !any.trim().is_empty() {
            jj_ok(reference, &["op", "restore", "--quiet", originals.trim()]);
        }
    }
    (open, ended, Vec::new())
}

fn agrees_with_jj(on_top: bool) {
    if std::process::Command::new("jj")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: jj is not installed");
        return;
    }
    let first = env("REPLAY_FIRST_SEED", 0);
    let seeds = env("REPLAY_SEEDS", 16);
    let (mut open, mut ended) = (0, 0);
    let mut violations = Vec::new();
    for seed in first..first + seeds {
        let (o, e, wrong) = run_jj_seed(seed, on_top);
        open += o;
        ended += e;
        violations.extend(wrong);
    }
    eprintln!(
        "like jj, on top: {on_top}: {open} syncs left a conflict, {ended} ended one, {seeds} seeds"
    );
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(open > 0 && ended > 0, "too few: {open}, {ended}");
}

#[test]
fn random_replays_agree_with_jj() {
    agrees_with_jj(false);
}

/// The workspace deletes a file and adds it again, and main deletes it too.
#[test]
fn a_conflict_that_only_jj_does_not_have_is_one_of_git_merge() {
    if std::process::Command::new("jj")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    for seed in [60093, 110_039] {
        let (_, _, wrong) = run_jj_seed(seed, false);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

#[test]
fn random_replays_on_top_of_a_conflict_agree_with_jj() {
    agrees_with_jj(true);
}

/// A commit on top of `parent` with exactly these files.
#[cfg(target_os = "linux")]
fn snapshot(dir: &Path, parent: Option<&str>, files: &[(&[u8], &str)]) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    for entry in std::fs::read_dir(dir).expect("list") {
        let entry = entry.expect("entry");
        if entry.file_name() != ".git" {
            std::fs::remove_file(entry.path()).expect("remove");
        }
    }
    for (name, content) in files {
        std::fs::write(dir.join(std::ffi::OsStr::from_bytes(name)), content).expect("write");
    }
    git_ok(dir, &["add", "-A"]);
    let tree = git_ok(dir, &["write-tree"]);
    let mut args = vec!["commit-tree", tree.trim(), "-m", "x"];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    git_ok(dir, &args).trim().to_owned()
}

/// The oracle sees a lost file next to a possible rename, a lost renamed file,
/// and a lost file whose name is not valid UTF-8.
#[cfg(target_os = "linux")]
#[expect(clippy::too_many_lines, reason = "one repository, many cases")]
#[test]
fn the_oracle_reports_each_lost_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    git_ok(dir, &["init", "-q"]);
    for (key, value) in [("user.name", "t"), ("user.email", "t@example.invalid")] {
        git_ok(dir, &["config", key, value]);
    }
    let text: String = (0..20).fold(String::new(), |s, i| s + &format!("{i}\n"));
    let edited = text.clone() + "epoch\n";
    let base = snapshot(dir, None, &[(b"x.txt", &text)]);
    let epoch = snapshot(dir, Some(&base), &[(b"x.txt", &edited)]);
    let lost = |old: &str, new: &str| -> Vec<String> {
        check_replay(dir, "side", old, new, &epoch)
            .expect("judged")
            .into_iter()
            .map(|v| v.path)
            .collect()
    };

    // x.txt deleted, an unrelated y.txt added; the replay drops y.txt.
    let old = snapshot(dir, Some(&base), &[(b"y.txt", "unrelated\n")]);
    let oid = |commit: &str, path: &str| {
        let oid = git_ok(dir, &["rev-parse", &format!("{commit}:{path}")]);
        oid.trim().to_owned()
    };
    let deleted = format!(
        "# modify/delete conflict at x.txt\n# modifier: epoch @ {}\n\n<<<<<<< epoch (current)\n\
         {edited}||||||| base\n=======\n(deleted by side)\n>>>>>>> side (workspace changes)\n",
        oid(&epoch, "x.txt")
    );
    let new = snapshot(dir, Some(&epoch), &[(b"x.txt", &deleted)]);
    assert_eq!(lost(&old, &new), ["y.txt"]);

    // x.txt renamed: the epoch's edit may follow it, but it must exist.
    let old = snapshot(dir, Some(&base), &[(b"y.txt", &text)]);
    let new = snapshot(dir, Some(&epoch), &[(b"y.txt", &edited)]);
    assert!(lost(&old, &new).is_empty());
    let new = snapshot(dir, Some(&epoch), &[]);
    assert_eq!(lost(&old, &new), ["y.txt"]);
    // ... with exactly that content, and the workspace's mode.
    for wrong in [&text, "arbitrary\n"] {
        let new = snapshot(dir, Some(&epoch), &[(b"y.txt", wrong)]);
        assert_eq!(lost(&old, &new), ["y.txt"]);
    }
    let new = snapshot(dir, Some(&epoch), &[(b"y.txt", &edited)]);
    git_ok(dir, &["read-tree", &new]);
    git_ok(dir, &["update-index", "--chmod=+x", "y.txt"]);
    let tree = git_ok(dir, &["write-tree"]);
    let new = git_ok(dir, &["commit-tree", tree.trim(), "-p", &epoch, "-m", "x"]);
    assert_eq!(lost(&old, new.trim()), ["y.txt"]);

    // x.txt renamed and edited: the merge of both, or a conflict.
    let renamed = "side\n".to_owned() + &text;
    let old = snapshot(dir, Some(&base), &[(b"y.txt", &renamed)]);
    let merged = "side\n".to_owned() + &edited;
    for (content, wrong) in [
        (merged.as_str(), false),
        ("<<<<<<< epoch\n", true),
        (&renamed, true),
        (&edited, true),
        ("arbitrary\n", true),
    ] {
        let new = snapshot(dir, Some(&epoch), &[(b"y.txt", content)]);
        assert_eq!(!lost(&old, &new).is_empty(), wrong, "{content}");
    }

    // A conflict must be whole: a plain file, both blobs named, both contents
    // there, each on its side and in order.
    let theirs = edited.replace("\n7\n", "\ntheir 7\n");
    let ours = renamed.replace("\n7\n", "\nour 7\n");
    let epoch2 = snapshot(dir, Some(&base), &[(b"x.txt", &theirs)]);
    let old2 = snapshot(dir, Some(&base), &[(b"y.txt", &ours)]);
    let (theirs_7, ours_7) = (oid(&epoch2, "x.txt"), oid(&old2, "y.txt"));
    let whole = "# structured conflict at y.txt\n# side epoch blob: THEIRS\n# side side blob: OURS\n\n"
        .replace("THEIRS", &theirs_7)
        .replace("OURS", &ours_7)
        + &merged.replace(
            "\n7\n",
            "\n<<<<<<< epoch (current)\ntheir 7\n||||||| base\n7\n=======\nour 7\n>>>>>>> side (workspace changes)\n",
        );
    let judge = |new: &str| {
        !check_replay(dir, "side", &old2, new, &epoch2)
            .expect("judged")
            .is_empty()
    };
    for (content, wrong) in [
        (whole.clone(), false),
        ("<<<<<<< epoch\n".to_owned(), true),
        (whole.replace(&theirs_7, "?"), true),
        (whole.replace("their 7\n", ""), true),
        (whole.replace("our 7\n", ""), true),
        (whole.replace("our 7\n", "their 7\n"), true),
        (whole.replace("epoch\n", ""), true),
        (whole.replace("\nside\n", "\n"), true),
        (whole.replace("\n3\n4\n", "\n4\n3\n"), true),
        (whole.replace("\n3\n", "\n"), true),
        (whole.replace("\n3\n", "\n3\narbitrary\n"), true),
        (
            whole.replace(">>>>>>> side (workspace changes)\n", ""),
            true,
        ),
    ] {
        let new = snapshot(dir, Some(&epoch2), &[(b"y.txt", &content)]);
        assert_eq!(judge(&new), wrong, "{content}");
    }
    for mode in ["100755", "120000"] {
        let new = snapshot(dir, Some(&epoch2), &[(b"y.txt", &whole)]);
        git_ok(dir, &["read-tree", &new]);
        let info = format!("{mode},{},y.txt", oid(&new, "y.txt"));
        git_ok(dir, &["update-index", "--cacheinfo", &info]);
        let tree = git_ok(dir, &["write-tree"]);
        let new = git_ok(dir, &["commit-tree", tree.trim(), "-p", &epoch2, "-m", "x"]);
        assert!(judge(new.trim()), "{mode}");
    }

    // A side that is itself an unresolved conflict cannot be told apart from
    // the new one: never confirmed, whether a line is missing or not.
    let prior = "<<<<<<< prior\nleft\n||||||| base\nbase\n=======\nright\n>>>>>>> prior\n";
    let base3 = snapshot(dir, None, &[(b"x.txt", "keep\n")]);
    let epoch3 = snapshot(dir, Some(&base3), &[(b"x.txt", "epoch\n")]);
    let old3 = snapshot(dir, Some(&base3), &[(b"x.txt", &format!("keep\n{prior}"))]);
    let header = format!(
        "# side epoch blob: {}\n# side side blob: {}\n\n",
        oid(&epoch3, "x.txt"),
        oid(&old3, "x.txt")
    );
    for body in [format!("{prior}epoch\n"), format!("keep\n{prior}epoch\n")] {
        let new = snapshot(dir, Some(&epoch3), &[(b"x.txt", &(header.clone() + &body))]);
        let found = check_replay(dir, "side", &old3, &new, &epoch3).expect("judged");
        assert_eq!(found.len(), 1, "{body}");
    }

    // Lines next to each other: git calls it a conflict, maw may merge it.
    let next = text.replace("19\n", "side\n");
    let old = snapshot(dir, Some(&base), &[(b"y.txt", &next)]);
    let both = edited.replace("19\n", "side\n");
    for (content, wrong) in [(&both, false), (&next, true), (&edited, true)] {
        let new = snapshot(dir, Some(&epoch), &[(b"y.txt", content)]);
        assert_eq!(!lost(&old, &new).is_empty(), wrong, "{content}");
    }

    // x.txt edited here too, or deleted.
    let old = snapshot(dir, Some(&base), &[(b"x.txt", &renamed)]);
    let new = snapshot(dir, Some(&epoch), &[(b"x.txt", &merged)]);
    assert!(lost(&old, &new).is_empty());
    let new = snapshot(dir, Some(&epoch), &[(b"x.txt", &renamed)]);
    assert_eq!(lost(&old, &new), ["x.txt"]);
    let old = snapshot(dir, Some(&base), &[]);
    let new = snapshot(dir, Some(&epoch), &[]);
    assert_eq!(lost(&old, &new), ["x.txt"]);

    // Two names that both decode to U+FFFD.
    let old = snapshot(
        dir,
        Some(&base),
        &[(b"x.txt", &text), (b"\xfe", "one\n"), (b"\xff", "two\n")],
    );
    let new = snapshot(
        dir,
        Some(&epoch),
        &[(b"x.txt", &edited), (b"\xff", "two\n")],
    );
    assert_eq!(lost(&old, &new), ["\\xfe"]);
}
