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
