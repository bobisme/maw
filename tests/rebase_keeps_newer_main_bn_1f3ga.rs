//! bn-1f3ga: a rebase must not put a file's old content over the epoch's newer
//! one, and a workspace damaged that way must not reach main.
//!
//! Each case runs through the three ways a workspace is replayed: before its
//! next git command (`maw exec`), `maw ws sync` and `maw ws advance`. The merge
//! of a workspace that is behind replays it too; `land_side` covers that.

mod manifold_common;

use std::path::PathBuf;

use manifold_common::{TestRepo, git_ok, git_raw};

fn lines(edits: &[(usize, &str)]) -> String {
    (1..=40)
        .map(|n| {
            edits
                .iter()
                .find(|(at, _)| *at == n)
                .map_or_else(|| format!("{n}\n"), |(_, text)| format!("{text}\n"))
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Replay {
    Exec,
    Sync,
    Advance,
}

const REPLAYS: [Replay; 3] = [Replay::Exec, Replay::Sync, Replay::Advance];

struct Fixture {
    repo: TestRepo,
    side: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let repo = TestRepo::new();
        let plain = lines(&[]);
        repo.seed_files(&[("a.txt", &plain), ("b.txt", &plain), ("gone.txt", &plain)]);
        for ws in ["side", "mover"] {
            repo.maw_ok(&["ws", "create", "--persistent", ws]);
        }
        let side = repo.workspace_path("side");
        Self { repo, side }
    }

    fn commit(&self, ws: &str, message: &str) {
        self.repo.git_in_workspace(ws, &["add", "-A"]);
        self.repo.git_in_workspace(ws, &["commit", "-qm", message]);
    }

    /// Main moves; `side` stays on its old base.
    fn main_moves(&self, edit: impl FnOnce(&TestRepo)) {
        self.repo.maw_ok(&["ws", "sync", "mover"]);
        edit(&self.repo);
        self.commit("mover", "main moves");
        self.repo.maw_ok(&[
            "ws",
            "merge",
            "mover",
            "--no-auto-rebase",
            "--message",
            "main moves",
        ]);
    }

    /// Main moves and `side` is replayed onto it.
    fn main_moves_and_replays(&self, how: Replay, edit: impl FnOnce(&TestRepo)) {
        self.main_moves(edit);
        let _ = self.repo.maw_raw(match how {
            Replay::Exec => &["exec", "side", "--", "git", "status"][..],
            Replay::Sync => &["ws", "sync", "side"],
            Replay::Advance => &["ws", "advance", "side"],
        });
    }

    fn side_merges_main(&self) {
        let epoch = self.repo.current_epoch();
        git_ok(&self.side, &["merge", "-q", "-m", "merge main", &epoch]);
    }

    fn at_head(&self, path: &str) -> Option<String> {
        let out = git_raw(&self.side, &["show", &format!("HEAD:{path}")]);
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn land_side(&self) {
        self.repo
            .maw_ok(&["ws", "merge", "side", "--message", "side"]);
    }

    fn on_main(&self, path: &str) -> Option<String> {
        self.repo.read_file("default", path)
    }
}

/// The script of the bone: side merges main by itself, main changes the same
/// file again.
#[test]
fn newer_main_survives_after_side_merged_main() {
    for how in REPLAYS {
        let f = Fixture::new();
        f.repo.modify_file("side", "a.txt", &lines(&[(5, "side")]));
        f.commit("side", "side edits a");
        f.main_moves(|r| r.modify_file("mover", "b.txt", &lines(&[(30, "first")])));
        f.side_merges_main();
        f.main_moves_and_replays(how, |r| {
            r.modify_file("mover", "b.txt", &lines(&[(20, "second"), (30, "first")]));
        });
        let want = lines(&[(20, "second"), (30, "first")]);
        assert_eq!(f.at_head("b.txt"), Some(want.clone()), "{how:?}");
        f.land_side();
        assert_eq!(f.on_main("b.txt"), Some(want), "{how:?}");
        assert_eq!(f.on_main("a.txt"), Some(lines(&[(5, "side")])), "{how:?}");
    }
}

/// A conflict resolved by hand in the merge commit stays resolved, and what
/// main changed elsewhere in the file since then is kept.
#[test]
fn a_hand_resolved_merge_stays_resolved() {
    for how in REPLAYS {
        let f = Fixture::new();
        f.repo.modify_file("side", "b.txt", &lines(&[(5, "side")]));
        f.commit("side", "side edits b");
        f.main_moves(|r| r.modify_file("mover", "b.txt", &lines(&[(5, "main")])));
        let epoch = f.repo.current_epoch();
        assert!(!git_raw(&f.side, &["merge", &epoch]).status.success());
        f.repo.modify_file("side", "b.txt", &lines(&[(5, "both")]));
        f.commit("side", "merge main, resolved by hand");

        f.main_moves_and_replays(how, |r| {
            r.modify_file("mover", "b.txt", &lines(&[(5, "main"), (30, "later")]));
        });
        let want = lines(&[(5, "both"), (30, "later")]);
        assert_eq!(f.at_head("b.txt"), Some(want.clone()), "{how:?}");
        f.land_side();
        assert_eq!(f.on_main("b.txt"), Some(want), "{how:?}");
    }
}

/// Files main deletes, or adds and then changes, after side merged main.
#[test]
fn files_main_deletes_or_adds_later_follow_main() {
    for how in REPLAYS {
        let f = Fixture::new();
        f.repo.modify_file("side", "a.txt", &lines(&[(5, "side")]));
        f.commit("side", "side edits a");
        f.main_moves(|r| {
            r.modify_file("mover", "gone.txt", &lines(&[(1, "edited")]));
            r.add_file("mover", "new.txt", "one\n");
            r.add_file("mover", "brief.txt", "brief\n");
        });
        f.side_merges_main();
        f.main_moves_and_replays(how, |r| {
            r.delete_file("mover", "gone.txt");
            r.delete_file("mover", "brief.txt");
            r.modify_file("mover", "new.txt", "two\n");
        });
        assert_eq!(f.at_head("gone.txt"), None, "{how:?}");
        assert_eq!(f.at_head("brief.txt"), None, "{how:?}");
        assert_eq!(f.at_head("new.txt").as_deref(), Some("two\n"), "{how:?}");
        f.land_side();
        assert_eq!(f.on_main("gone.txt"), None, "{how:?}");
        assert_eq!(f.on_main("new.txt").as_deref(), Some("two\n"), "{how:?}");
    }
}

/// No merge commit: side changes a file and takes the change back.
#[test]
fn an_edit_taken_back_leaves_main_alone() {
    for how in REPLAYS {
        let f = Fixture::new();
        f.repo.modify_file("side", "b.txt", &lines(&[(5, "side")]));
        f.commit("side", "edit");
        git_ok(&f.side, &["revert", "--no-edit", "HEAD"]);
        f.main_moves_and_replays(how, |r| {
            // On the same line, so that the first commit alone conflicts.
            r.modify_file("mover", "b.txt", &lines(&[(5, "main")]));
        });
        assert_eq!(f.at_head("b.txt"), Some(lines(&[(5, "main")])), "{how:?}");
        // side has nothing of its own left.
        let out = f
            .repo
            .maw_fails(&["ws", "merge", "side", "--message", "side"]);
        assert!(out.contains("Nothing to merge"), "{how:?}: {out}");
        assert_eq!(f.on_main("b.txt"), Some(lines(&[(5, "main")])), "{how:?}");
    }
}

/// side adds a file and deletes it again; main adds one at the same path.
#[test]
fn a_file_added_and_deleted_again_leaves_mains_alone() {
    for how in REPLAYS {
        let f = Fixture::new();
        f.repo.add_file("side", "x.txt", "side\n");
        f.commit("side", "add");
        f.repo.delete_file("side", "x.txt");
        f.commit("side", "delete");
        f.main_moves_and_replays(how, |r| r.add_file("mover", "x.txt", "main\n"));
        assert_eq!(f.at_head("x.txt").as_deref(), Some("main\n"), "{how:?}");
    }
}

/// side only makes a file executable; main edits it. Both survive.
#[cfg(unix)]
#[test]
fn a_mode_change_keeps_mains_content() {
    use std::os::unix::fs::PermissionsExt as _;
    for how in REPLAYS {
        let f = Fixture::new();
        std::fs::set_permissions(f.side.join("b.txt"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        f.commit("side", "chmod +x");
        f.main_moves_and_replays(how, |r| {
            r.modify_file("mover", "b.txt", &lines(&[(20, "main")]));
        });
        assert_eq!(f.at_head("b.txt"), Some(lines(&[(20, "main")])), "{how:?}");
        let entry = git_ok(&f.side, &["ls-tree", "HEAD", "b.txt"]);
        assert!(entry.starts_with("100755"), "{how:?}: {entry}");
    }
}

/// side renames a file to a path where main adds one: a conflict, not a
/// silent overwrite of main's file.
#[test]
fn a_rename_onto_a_file_main_added_is_a_conflict() {
    for how in REPLAYS {
        let f = Fixture::new();
        git_ok(&f.side, &["mv", "b.txt", "x.txt"]);
        f.commit("side", "rename");
        f.main_moves_and_replays(how, |r| r.add_file("mover", "x.txt", "main's own\n"));
        let refused = f
            .repo
            .maw_fails(&["ws", "merge", "side", "--message", "side"]);
        assert!(refused.contains("x.txt"), "{how:?}: {refused}");
        assert_eq!(f.on_main("x.txt").as_deref(), Some("main's own\n"));
    }
}

/// main renames a file and edits it; side has a file of its own at the new
/// name, with the content the renamed file used to have (or another).
#[test]
fn an_own_file_where_main_renames_to_is_a_conflict() {
    for how in REPLAYS {
        for own in [lines(&[]), lines(&[(1, "own")]), "bin\0ary\n".to_owned()] {
            let f = Fixture::new();
            f.repo.add_file("side", "x.txt", &own);
            f.commit("side", "add x");
            f.main_moves_and_replays(how, |r| {
                r.git_in_workspace("mover", &["mv", "b.txt", "x.txt"]);
                r.modify_file("mover", "x.txt", &lines(&[(30, "main")]));
            });
            let refused = f
                .repo
                .maw_fails(&["ws", "merge", "side", "--message", "side"]);
            assert!(refused.contains("x.txt"), "{how:?}: {refused}");
            assert_eq!(f.on_main("x.txt"), Some(lines(&[(30, "main")])), "{how:?}");
        }
    }
}

/// Both sides rename the same file to the same name; side edits it in a later
/// commit. That has a common base, and merges.
#[test]
fn the_same_rename_on_both_sides_still_merges() {
    for how in REPLAYS {
        let f = Fixture::new();
        git_ok(&f.side, &["mv", "b.txt", "x.txt"]);
        f.commit("side", "rename");
        f.repo.modify_file("side", "x.txt", &lines(&[(5, "side")]));
        f.commit("side", "edit");
        f.main_moves_and_replays(how, |r| {
            r.git_in_workspace("mover", &["mv", "b.txt", "x.txt"]);
            r.modify_file("mover", "x.txt", &lines(&[(30, "main")]));
        });
        let want = lines(&[(5, "side"), (30, "main")]);
        assert_eq!(f.at_head("x.txt"), Some(want.clone()), "{how:?}");
        f.land_side();
        assert_eq!(f.on_main("x.txt"), Some(want), "{how:?}");
        assert_eq!(f.on_main("b.txt"), None, "{how:?}");
    }
}

/// side renames a file main edits under the old name. main's edit follows the
/// rename, whatever side does to the file afterwards.
#[test]
fn mains_edit_follows_a_rename_through_later_commits() {
    for how in REPLAYS {
        // Renamed, then edited in a later commit, then renamed again.
        let f = Fixture::new();
        git_ok(&f.side, &["mv", "b.txt", "x.txt"]);
        f.commit("side", "rename");
        f.repo.modify_file("side", "x.txt", &lines(&[(5, "side")]));
        f.commit("side", "edit");
        git_ok(&f.side, &["mv", "x.txt", "y.txt"]);
        f.commit("side", "rename again");
        f.main_moves_and_replays(how, |r| {
            r.modify_file("mover", "b.txt", &lines(&[(30, "main")]));
        });
        let want = lines(&[(5, "side"), (30, "main")]);
        assert_eq!(f.at_head("y.txt"), Some(want.clone()), "{how:?}");
        assert_eq!(f.at_head("x.txt"), None, "{how:?}");
        f.land_side();
        assert_eq!(f.on_main("y.txt"), Some(want), "{how:?}");
        assert_eq!(f.on_main("b.txt"), None, "{how:?}");
    }
}

/// The same with an edit of the same line, and with the renamed file deleted
/// in a later commit: conflicts, not a silent loss of main's edit.
#[test]
fn a_rename_that_cannot_take_mains_edit_is_a_conflict() {
    for how in REPLAYS {
        for delete in [false, true] {
            let f = Fixture::new();
            git_ok(&f.side, &["mv", "b.txt", "x.txt"]);
            f.commit("side", "rename");
            if delete {
                f.repo.delete_file("side", "x.txt");
            } else {
                f.repo.modify_file("side", "x.txt", &lines(&[(30, "side")]));
            }
            f.commit("side", "second");
            f.main_moves_and_replays(how, |r| {
                r.modify_file("mover", "b.txt", &lines(&[(30, "main")]));
            });
            let refused = f
                .repo
                .maw_fails(&["ws", "merge", "side", "--message", "side"]);
            // A git command does not replay a conflict (bn-1gy5s): no markers yet.
            let why = match how {
                Replay::Exec => "conflicts with main",
                Replay::Sync | Replay::Advance => "unresolved",
            };
            assert!(
                refused.contains(if delete { "b.txt" } else { "x.txt" }) && refused.contains(why),
                "{how:?} {delete}: {refused}"
            );
        }
    }
}

/// side edits a file and deletes it later; main deletes it too.
#[test]
fn a_file_both_sides_deleted_is_no_conflict() {
    for how in REPLAYS {
        let f = Fixture::new();
        f.repo.modify_file("side", "b.txt", &lines(&[(5, "side")]));
        f.commit("side", "edit");
        f.repo.delete_file("side", "b.txt");
        f.commit("side", "delete");
        f.repo.modify_file("side", "a.txt", &lines(&[(5, "side")]));
        f.commit("side", "edit a");
        f.main_moves_and_replays(how, |r| r.delete_file("mover", "b.txt"));
        assert_eq!(f.at_head("b.txt"), None, "{how:?}");
        f.land_side();
        assert_eq!(f.on_main("b.txt"), None, "{how:?}");
    }
}

/// side renames a file and puts a new one at the old name. main's edit goes
/// where the file went, and is not lost at the old name either.
#[test]
fn a_new_file_at_the_old_name_does_not_stop_mains_edit() {
    for how in REPLAYS {
        let f = Fixture::new();
        git_ok(&f.side, &["mv", "b.txt", "x.txt"]);
        f.commit("side", "rename");
        f.repo.add_file("side", "b.txt", "something else\n");
        f.commit("side", "new b");
        f.main_moves_and_replays(how, |r| {
            r.modify_file("mover", "b.txt", &lines(&[(30, "main")]));
        });
        // b.txt conflicts, and a git command does not replay that.
        let want = match how {
            Replay::Exec => lines(&[]),
            Replay::Sync | Replay::Advance => lines(&[(30, "main")]),
        };
        assert_eq!(f.at_head("x.txt"), Some(want), "{how:?}");
        let refused = f
            .repo
            .maw_fails(&["ws", "merge", "side", "--message", "side"]);
        assert!(refused.contains("b.txt"), "{how:?}: {refused}");
    }
}

/// main makes a file executable that side renames.
#[cfg(unix)]
#[test]
fn mains_mode_change_follows_a_rename() {
    use std::os::unix::fs::PermissionsExt as _;
    for how in REPLAYS {
        let f = Fixture::new();
        git_ok(&f.side, &["mv", "b.txt", "x.txt"]);
        f.commit("side", "rename");
        f.main_moves_and_replays(how, |r| {
            let path = r.workspace_path("mover").join("b.txt");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        });
        let entry = git_ok(&f.side, &["ls-tree", "HEAD", "x.txt"]);
        assert!(entry.starts_with("100755"), "{how:?}: {entry}");
    }
}

/// What maw up to pre.21 left behind: the replayed merge commit has main's old
/// version of `b.txt`, and no other commit of side touches it.
fn damaged() -> Fixture {
    damaged_by(|f, first| {
        git_ok(&f.side, &["checkout", first, "--", "b.txt"]);
    })
}

/// A merge commit of side that makes `damage` on its own. `damage` gets the
/// epoch commit with the first version of `b.txt`.
fn damaged_by(damage: impl FnOnce(&Fixture, &str)) -> Fixture {
    let f = Fixture::new();
    f.main_moves(|r| r.modify_file("mover", "b.txt", &lines(&[(30, "first")])));
    let first = f.repo.current_epoch();
    f.main_moves(|r| {
        r.modify_file("mover", "b.txt", &lines(&[(20, "second"), (30, "first")]));
        r.delete_file("mover", "gone.txt");
    });
    f.repo.maw_ok(&["ws", "sync", "side"]);
    f.repo.modify_file("side", "a.txt", &lines(&[(5, "side")]));
    f.commit("side", "side edits a");
    damage(&f, &first);
    let tree = git_ok(&f.side, &["write-tree"]);
    let merge = git_ok(
        &f.side,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            "HEAD",
            "-p",
            &first,
            "-m",
            "merge main",
        ],
    );
    git_ok(&f.side, &["reset", "-q", "--hard", merge.trim()]);
    f
}

/// Run the repair commands a refusal prints.
fn repair(f: &Fixture, refused: &str) {
    let commands: Vec<Vec<&str>> = refused
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("maw exec side -- git"))
        .map(|l| l.split_whitespace().skip(1).collect())
        .collect();
    let (commit, fixes) = commands.split_last().expect("commands");
    assert!(commit.contains(&"commit") && !fixes.is_empty(), "{refused}");
    for fix in fixes {
        f.repo.maw_ok(fix);
    }
    f.repo
        .maw_ok(&["exec", "side", "--", "git", "commit", "-m", "keep main's"]);
}

/// Every way a merge commit alone can undo the target: refused, and repaired
/// by the printed commands.
#[test]
fn a_merge_commit_cannot_delete_change_modes_or_bring_back_files() {
    type Damage = fn(&Fixture, &str);
    let cases: [(&str, Damage); 3] = [
        ("b.txt", |f, _| {
            git_ok(&f.side, &["rm", "-q", "b.txt"]);
        }),
        ("b.txt", |f, _| {
            git_ok(&f.side, &["update-index", "--chmod=+x", "b.txt"]);
        }),
        ("gone.txt", |f, first| {
            git_ok(&f.side, &["checkout", first, "--", "gone.txt"]);
        }),
    ];
    for (path, damage) in cases {
        let f = damaged_by(damage);
        let refused = f
            .repo
            .maw_fails(&["ws", "merge", "side", "--message", "side"]);
        assert!(refused.contains(&format!("  - {path}")), "{refused}");
        let check = f.repo.maw_fails(&["ws", "merge", "side", "--check"]);
        assert!(check.contains(path), "{check}");
        repair(&f, &refused);
        f.land_side();
        assert_eq!(
            f.on_main("b.txt"),
            Some(lines(&[(20, "second"), (30, "first")]))
        );
        assert_eq!(f.on_main("gone.txt"), None);
        let entry = f
            .repo
            .git_in_workspace("default", &["ls-tree", "HEAD", "b.txt"]);
        assert!(entry.starts_with("100644"), "{entry}");
    }
}

/// The old version is found however long ago the target replaced it.
#[test]
fn old_content_is_recognized_in_the_whole_history() {
    let f = Fixture::new();
    let first = f.repo.current_epoch();
    let main = f.repo.workspace_path("default");
    f.repo
        .modify_file("default", "b.txt", &lines(&[(20, "second")]));
    git_ok(&main, &["commit", "-qam", "newer b"]);
    for i in 0..120 {
        git_ok(
            &main,
            &["commit", "-q", "--allow-empty", "-m", &format!("{i}")],
        );
    }
    f.repo.add_file("default", "last.txt", "last\n");
    let epoch = f.repo.advance_epoch("last");
    let range = format!("{first}..{epoch}");
    assert_eq!(
        git_ok(&main, &["rev-list", "--count", &range]).trim(),
        "122"
    );
    f.repo.maw_ok(&["ws", "sync", "side"]);
    f.repo.modify_file("side", "a.txt", &lines(&[(5, "side")]));
    f.commit("side", "side edits a");
    git_ok(&f.side, &["checkout", &first, "--", "b.txt"]);
    let tree = git_ok(&f.side, &["write-tree"]);
    let merge = git_ok(
        &f.side,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            "HEAD",
            "-p",
            &first,
            "-m",
            "merge",
        ],
    );
    git_ok(&f.side, &["reset", "-q", "--hard", merge.trim()]);
    let refused = f
        .repo
        .maw_fails(&["ws", "merge", "side", "--message", "side"]);
    assert!(refused.contains("  - b.txt"), "{refused}");
}

/// A merge that git resolves by moving main's new file along with a directory
/// side renamed loses nothing, and is not refused.
#[test]
fn a_file_moved_along_with_a_renamed_directory_is_accepted() {
    let f = Fixture::new();
    f.main_moves(|r| {
        for n in 1..4 {
            r.add_file("mover", &format!("d/{n}.txt"), &lines(&[(n, "d")]));
        }
    });
    f.repo.maw_ok(&["ws", "sync", "side"]);
    git_ok(&f.side, &["mv", "d", "e"]);
    f.commit("side", "rename d");
    f.main_moves(|r| r.add_file("mover", "d/new.txt", "new\n"));
    let epoch = f.repo.current_epoch();
    git_ok(
        &f.side,
        &[
            "-c",
            "merge.directoryRenames=true",
            "merge",
            "-q",
            "-m",
            "merge main",
            &epoch,
        ],
    );
    assert_eq!(f.at_head("e/new.txt").as_deref(), Some("new\n"));
    f.repo.maw_ok(&["ws", "sync", "side"]);
    f.land_side();
    assert_eq!(f.on_main("e/new.txt").as_deref(), Some("new\n"));
    assert_eq!(f.on_main("d/new.txt"), None);
}

#[test]
fn a_damaged_workspace_is_refused_until_repaired() {
    let f = damaged();
    let main = lines(&[(20, "second"), (30, "first")]);
    let refused = f
        .repo
        .maw_fails(&["ws", "merge", "side", "--message", "side"]);
    assert!(
        refused.contains("b.txt") && !refused.contains("a.txt"),
        "{refused}"
    );
    let check = f.repo.maw_fails(&["ws", "merge", "side", "--check"]);
    assert!(check.contains("b.txt"), "{check}");
    assert_eq!(f.on_main("b.txt"), Some(main.clone()));

    repair(&f, &refused);
    f.land_side();
    assert_eq!(f.on_main("b.txt"), Some(main));
    assert_eq!(f.on_main("a.txt"), Some(lines(&[(5, "side")])));
}

#[test]
fn force_merges_old_content_and_says_so() {
    let f = damaged();
    let out = f
        .repo
        .maw_raw(&["ws", "merge", "side", "--force", "--message", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("WARNING: --force") && stderr.contains("b.txt"),
        "{stderr}"
    );
    assert_eq!(f.on_main("b.txt"), Some(lines(&[(30, "first")])));
}

/// A plain commit that restores old content is a decision: warned about, not
/// refused, also in a workspace that has a merge commit.
#[test]
fn a_revert_of_main_still_merges() {
    let f = Fixture::new();
    f.main_moves(|r| r.modify_file("mover", "b.txt", &lines(&[(30, "first")])));
    f.repo.modify_file("side", "a.txt", &lines(&[(5, "side")]));
    f.commit("side", "side edits a");
    f.side_merges_main();
    f.repo.maw_ok(&["ws", "sync", "side"]);
    f.repo.modify_file("side", "b.txt", &lines(&[]));
    f.commit("side", "undo main's edit on purpose");
    f.land_side();
    assert_eq!(f.on_main("b.txt"), Some(lines(&[])));
}

/// Names are compared as git stores them: a literal U+FFFD is a valid name, and
/// a name that is not valid UTF-8 is checked like any other.
#[cfg(target_os = "linux")]
#[test]
fn odd_names_are_compared_exactly() {
    use std::os::unix::ffi::OsStrExt as _;
    let f = damaged_by(|f, _| {
        f.repo.add_file("side", "note\u{FFFD}.txt", "new\n");
        git_ok(&f.side, &["add", "-A"]);
    });
    f.land_side();
    assert_eq!(f.on_main("note\u{FFFD}.txt").as_deref(), Some("new\n"));

    // main replaced "\xff.txt"; a merge commit brings the old one back, next to
    // a new file whose name decodes to the same text.
    let f = Fixture::new();
    let main = f.repo.workspace_path("default");
    let name = std::ffi::OsStr::from_bytes(b"\xff.txt");
    std::fs::write(main.join(name), "old\n").expect("write");
    let old = f.repo.advance_epoch("old");
    std::fs::write(main.join(name), "newer\n").expect("write");
    let epoch = f.repo.advance_epoch("newer");
    git_ok(&f.side, &["reset", "-q", "--hard", &epoch]);
    std::fs::write(f.side.join(name), "old\n").expect("write");
    std::fs::write(f.side.join("\u{FFFD}.txt"), "other\n").expect("write");
    git_ok(&f.side, &["add", "-A"]);
    let tree = git_ok(&f.side, &["write-tree"]);
    let merge = git_ok(
        &f.side,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            "HEAD",
            "-p",
            &old,
            "-m",
            "merge",
        ],
    );
    git_ok(&f.side, &["reset", "-q", "--hard", merge.trim()]);
    let check = f.repo.maw_fails(&["ws", "merge", "side", "--check"]);
    assert!(check.contains("$'\\xff.txt'"), "{check}");
    assert!(check.contains("1 path(s)"), "{check}");
}

/// The same content somewhere else does not excuse a deletion.
#[test]
fn a_copy_elsewhere_does_not_excuse_a_deletion() {
    for copy in ["c.txt", "d/b.txt"] {
        for in_merge in [false, true] {
            let f = damaged_by(|f, _| {
                let content = f.at_head("b.txt").expect("b.txt");
                f.repo.add_file("side", copy, &content);
                git_ok(&f.side, &["add", "-A"]);
                if !in_merge {
                    git_ok(&f.side, &["commit", "-qm", "an independent copy"]);
                }
                git_ok(&f.side, &["rm", "-q", "b.txt"]);
            });
            let refused = f
                .repo
                .maw_fails(&["ws", "merge", "side", "--message", "side"]);
            assert!(refused.contains("  - b.txt"), "{copy}: {refused}");
            f.repo.maw_fails(&["ws", "merge", "side", "--check"]);
        }
    }
}
