//! bn-302v: what moves a workspace onto a new epoch, in which order, and what
//! can get in between.
//!
//! FF-absorb used to move every clean sibling, and got two things wrong. Since
//! bn-1gy5s neither an absorb nor a merge writes to a sibling; a workspace moves
//! with its own sync, git command or merge (`move_to_replay`). The same two
//! defects would lose work there:
//!
//! * Defect A: the epoch ref used to be written FIRST. A crash, or an early
//!   warn-and-return in the materialize step, left the ref claiming the new
//!   epoch over an old HEAD/worktree. The next merge of that sibling diffed
//!   new-epoch -> old worktree, which is a clean-merging REVERT of the
//!   absorbed trunk commit.
//! * Defect B: the loop held no sibling lock and reused the classification
//!   time dirty set, so an agent edit to an absorbed path that landed after
//!   classification was overwritten, and a concurrent maw process on the
//!   sibling could race the HEAD move.
//!
//! The failpoint tests need `--features failpoints` (the `fp!()` sites compile
//! to nothing otherwise); run them with `just sg1-faithful-test` or
//! `cargo test -p maw-cli --features failpoints --test ff_absorb_sibling_order_bn_302v`.
//! The lock-contention test needs no failpoint and runs in the default gate.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MAW: &str = env!("CARGO_BIN_EXE_maw");

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_quiet(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn maw_raw(dir: &Path, args: &[&str], fp: Option<&str>) -> Output {
    let mut cmd = Command::new(MAW);
    cmd.current_dir(dir).args(args).env_remove("MAW_FP");
    if let Some(spec) = fp {
        cmd.env("MAW_FP", spec);
    }
    cmd.output().expect("run maw")
}

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn maw(dir: &Path, args: &[&str]) -> String {
    let out = maw_raw(dir, args, None);
    assert!(
        out.status.success(),
        "maw {args:?} failed:\n{}",
        combined(&out)
    );
    combined(&out)
}

fn ws_path(root: &Path, name: &str) -> PathBuf {
    root.join(".maw/workspaces").join(name)
}

fn epoch_ref(root: &Path, ws: &str) -> String {
    git(
        root,
        &["rev-parse", &format!("refs/manifold/epoch/ws/{ws}")],
    )
}

/// Repo with f1/f2 at base epoch E0, workspaces `sib` (one commit adding
/// `sib.txt`) and `src` (one commit adding `src.txt`), plus a direct trunk
/// commit that changes `f2.txt` so the next merge of `src` FF-absorbs it.
/// Returns (`sib` HEAD, epoch E0).
fn setup(root: &Path) -> (String, String) {
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("f1.txt"), "f1-base\n").expect("write f1");
    std::fs::write(root.join("f2.txt"), "f2-base\n").expect("write f2");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw init artifacts"]);
        maw(root, &["epoch", "sync"]);
    }

    maw(root, &["ws", "create", "sib", "--from", "main"]);
    maw(root, &["ws", "create", "src", "--from", "main"]);
    let base = git(root, &["rev-parse", "main"]);
    let sib = ws_path(root, "sib");
    std::fs::write(sib.join("sib.txt"), "sib\n").expect("write sib");
    git_quiet(&sib, &["add", "-A"]);
    git_quiet(&sib, &["commit", "-m", "sib work 0"]);
    let sib_head = git(&sib, &["rev-parse", "HEAD"]);

    // Direct trunk commit, NOT epoch-synced: the FF-absorb range.
    std::fs::write(root.join("f2.txt"), "f2-trunk\n").expect("write trunk f2");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "trunk: f2"]);

    let src = ws_path(root, "src");
    std::fs::write(src.join("src.txt"), "src work\n").expect("write src");
    maw(root, &["exec", "src", "--", "git", "add", "-A"]);
    maw(
        root,
        &["exec", "src", "--", "git", "commit", "-m", "src work"],
    );
    (sib_head, base)
}

fn merge_src(root: &Path, fp: Option<&str>) -> Output {
    maw_raw(
        root,
        &[
            "ws",
            "merge",
            "src",
            "--into",
            "default",
            "--message",
            "merge src",
        ],
        fp,
    )
}

/// The agent in `sib` does ordinary work afterwards and the lead merges it.
/// The trunk commit's `f2.txt` must survive: a revert here is the bn-302v
/// silent-data-loss symptom.
fn agent_work_then_merge_sib_keeps_trunk(root: &Path) {
    // The agent commits whatever it has, brings the workspace up to date
    // (the documented recovery for a stale workspace), and adds more work.
    let sib = ws_path(root, "sib");
    if !git(&sib, &["status", "--porcelain"]).is_empty() {
        git_quiet(&sib, &["add", "-A"]);
        git_quiet(&sib, &["commit", "-m", "sib wip"]);
    }
    maw(root, &["ws", "sync", "sib"]);
    std::fs::write(sib.join("f4.txt"), "sib work\n").expect("write sib f4");
    maw(root, &["exec", "sib", "--", "git", "add", "-A"]);
    maw(
        root,
        &["exec", "sib", "--", "git", "commit", "-m", "sib work"],
    );
    let out = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "sib",
            "--into",
            "default",
            "--message",
            "merge sib",
        ],
        None,
    );
    let text = combined(&out);
    assert!(out.status.success(), "merge sib failed:\n{text}");
    assert_eq!(
        git(root, &["show", "main:f2.txt"]),
        "f2-trunk",
        "merging the sibling silently reverted the absorbed trunk commit:\n{text}"
    );
    assert_eq!(git(root, &["show", "main:f4.txt"]), "sib work");
    assert_eq!(git(root, &["show", "main:sib.txt"]), "sib");
}

/// Invariant after ANY outcome for a workspace: its epoch ref is an
/// ancestor of (or equal to) its HEAD — never ahead of it.
fn assert_epoch_ref_not_ahead(root: &Path, ws: &str) {
    let base = epoch_ref(root, ws);
    let head = git(&ws_path(root, ws), &["rev-parse", "HEAD"]);
    let ok = Command::new("git")
        .current_dir(root)
        .args(["merge-base", "--is-ancestor", &base, &head])
        .status()
        .expect("git merge-base")
        .success();
    assert!(
        ok,
        "workspace '{ws}' epoch ref {base} is not an ancestor of HEAD {head} \
         (epoch ref ahead of HEAD: next merge would revert)"
    );
}

/// Defect A, the merge: whatever happens while it looks at the siblings, none
/// of them moves, and the merge itself landed.
#[cfg(feature = "failpoints")]
#[test]
fn a_failing_or_crashing_sibling_preview_leaves_it_alone_and_next_merge_keeps_trunk() {
    for (action, survives) in [("error:injected", true), ("abort", false)] {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        let (sib_head, base) = setup(root);
        let sib = ws_path(root, "sib");
        std::fs::write(sib.join("f1.txt"), "f1-agent\n").expect("edit f1");

        let out = merge_src(root, Some(&format!("FP_PREVIEW_BEFORE_REPLAY={action}")));
        let text = combined(&out);
        assert_eq!(out.status.success(), survives, "{action}:\n{text}");
        if survives {
            assert!(text.contains("sib \u{2014} failed: "), "{text}");
            assert_eq!(git(root, &["show", "main:src.txt"]), "src work");
        }
        assert_eq!(git(root, &["show", "main:f2.txt"]), "f2-trunk", "{action}");

        assert_eq!(git(&sib, &["rev-parse", "HEAD"]), sib_head, "{action}");
        assert_eq!(epoch_ref(root, "sib"), base, "{action}");
        assert_eq!(
            std::fs::read_to_string(sib.join("f1.txt")).expect("read f1"),
            "f1-agent\n",
            "{action}"
        );
        agent_work_then_merge_sib_keeps_trunk(root);
        assert_eq!(git(root, &["show", "main:f1.txt"]), "f1-agent", "{action}");
    }
}

/// Defect A, crash: the process dies before, between and after the steps that
/// move a workspace, in its own sync and in its own merge. Whatever the agent
/// then commits, the next merge must not undo the trunk commit.
#[cfg(feature = "failpoints")]
#[test]
fn a_crash_while_a_workspace_moves_never_makes_its_merge_undo_trunk() {
    for site in [
        "FP_REBASE_BEFORE_SETHEAD",
        "FP_REBASE_AFTER_CHECKOUT",
        "FP_REBASE_BEFORE_VERIFY",
    ] {
        for op in [
            &["ws", "sync", "sib"][..],
            &["exec", "sib", "--", "git", "status"],
            &[
                "ws",
                "merge",
                "sib",
                "--into",
                "default",
                "--message",
                "merge sib",
            ],
        ] {
            let td = tempfile::tempdir().expect("tempdir");
            let root = td.path();
            let (sib_head, base) = setup(root);
            maw(root, &["epoch", "sync"]);

            let crashed = maw_raw(root, op, Some(&format!("{site}=abort")));
            assert!(
                !crashed.status.success(),
                "{site} {op:?}: the injected abort must kill maw"
            );
            assert_epoch_ref_not_ahead(root, "sib");
            let sib = ws_path(root, "sib");
            let head = git(&sib, &["rev-parse", "HEAD"]);
            if site == "FP_REBASE_BEFORE_VERIFY" {
                assert_ne!(head, sib_head, "{site} {op:?}: fully moved");
                assert_eq!(git(&sib, &["status", "--porcelain"]), "");
            } else {
                assert_eq!(head, sib_head, "{site} {op:?}");
                assert_eq!(epoch_ref(root, "sib"), base, "{site} {op:?}");
            }
            assert!(
                git(root, &["ls-tree", "--name-only", "main", "sib.txt"]).is_empty(),
                "{site} {op:?}: nothing was merged"
            );
            agent_work_then_merge_sib_keeps_trunk(root);
        }
    }
}

/// The same for the undo of a sync (bn-ohrj3). It ends where it began, or as a
/// workspace that is behind and has main's changes uncommitted, which is not
/// merged as it is.
#[cfg(feature = "failpoints")]
#[test]
fn a_crash_while_a_sync_is_undone_never_makes_the_next_merge_undo_trunk() {
    for (action, finish) in [("abort", true), ("abort", false), ("error:injected", false)] {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        let (sib_head, base) = setup(root);
        maw(root, &["epoch", "sync"]);
        maw(root, &["ws", "sync", "sib"]);

        let fp = format!("FP_SYNC_UNDO_AFTER_HEAD={action}");
        let stopped = maw_raw(root, &["ws", "sync", "sib", "--undo"], Some(&fp));
        assert!(!stopped.status.success(), "{action}");
        let sib = ws_path(root, "sib");
        assert_eq!(git(&sib, &["rev-parse", "HEAD"]), sib_head);
        assert_eq!(epoch_ref(root, "sib"), base);
        assert_ne!(git(&sib, &["status", "--porcelain"]), "");

        let trunk = git(root, &["rev-parse", "main"]);
        for force in [&[][..], &["--force"]] {
            let args = ["ws", "merge", "sib", "--into", "default", "--message", "m"];
            let merge = maw_raw(root, &[&args[..], force].concat(), None);
            assert!(!merge.status.success(), "{}", combined(&merge));
            assert_eq!(git(root, &["rev-parse", "main"]), trunk);
        }
        if finish {
            git_quiet(
                &sib,
                &["restore", "--source=HEAD", "--staged", "--worktree", ":/"],
            );
            assert_eq!(git(&sib, &["status", "--porcelain"]), "");
            assert_eq!(
                std::fs::read_to_string(sib.join("f2.txt")).expect("read f2"),
                "f2-base\n"
            );
        }
        agent_work_then_merge_sib_keeps_trunk(root);
    }
}

/// The same for a sync that writes conflict markers: whenever it dies, they are
/// recorded (`exec` says so, `--force` does not merge them), they never nest,
/// and resolving them gets both sides to main. Killed between the files and
/// HEAD, that takes a resolution by hand and a commit: HEAD does not have the
/// markers, so `--keep` refuses.
#[cfg(feature = "failpoints")]
#[test]
fn a_crash_while_markers_are_written_never_leaves_them_unrecorded() {
    for site in ["FP_REBASE_BEFORE_SETHEAD", "FP_REBASE_AFTER_CHECKOUT"] {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        setup(root);
        let sib = ws_path(root, "sib");
        std::fs::write(sib.join("f2.txt"), "f2-sib\n").expect("write sib f2");
        git_quiet(&sib, &["commit", "-qam", "sib: f2"]);
        maw(root, &["epoch", "sync"]);

        let crashed = maw_raw(root, &["ws", "sync", "sib"], Some(&format!("{site}=abort")));
        assert!(!crashed.status.success(), "{site}");
        let said = maw(root, &["exec", "sib", "--", "true"]);
        assert!(
            said.contains("CONFLICT: 1 file(s)") && said.contains("f2.txt"),
            "{site}: {said}"
        );
        let forced = maw_raw(
            root,
            &[
                "ws",
                "merge",
                "sib",
                "--into",
                "default",
                "--force",
                "--message",
                "m",
            ],
            None,
        );
        assert!(!forced.status.success(), "{site}: {}", combined(&forced));

        follow_maw_until_resolved(root, site);
        agent_work_then_merge_sib_keeps_trunk_line(root, site);
    }
}

/// The same if the conflict was open before, from an earlier sync (bn-1c0yx):
/// main changes the line again, or takes its change back.
#[cfg(feature = "failpoints")]
#[test]
fn a_crash_while_open_markers_are_replaced_never_leaves_them_unrecorded() {
    for site in [
        "FP_REBASE_BEFORE_SETHEAD",
        "FP_REBASE_AFTER_CHECKOUT",
        "FP_REBASE_BEFORE_VERIFY",
    ] {
        for op in [
            &["ws", "sync", "sib"][..],
            &["exec", "sib", "--", "git", "status"],
            &["ws", "merge", "sib", "--into", "default", "--message", "m"],
        ] {
            for then in ["f2-trunk again\n", "f2-base\n"] {
                let what = format!("{site}, {op:?}, {then}");
                let td = tempfile::tempdir().expect("tempdir");
                let root = td.path();
                setup(root);
                let sib = ws_path(root, "sib");
                std::fs::write(sib.join("f2.txt"), "f2-sib\n").expect("write sib f2");
                git_quiet(&sib, &["commit", "-qam", "sib: f2"]);
                maw(root, &["epoch", "sync"]);
                maw(root, &["ws", "sync", "sib"]);
                std::fs::write(root.join("f2.txt"), then).expect("write trunk f2");
                std::fs::write(root.join("f1.txt"), "f1-trunk\n").expect("write trunk f1");
                git_quiet(root, &["commit", "-qam", "trunk: again"]);
                maw(root, &["epoch", "sync"]);

                // Only the sync moves the workspace while it conflicts.
                let _ = maw_raw(root, op, Some(&format!("{site}=abort")));
                let trunk = git(root, &["rev-parse", "main"]);
                assert_eq!(git(root, &["log", "-1", "--format=%s"]), "trunk: again");
                if then.contains("again") {
                    for force in [&[][..], &["--force"]] {
                        let args = ["ws", "merge", "sib", "--into", "default", "--message", "m"];
                        let merge = maw_raw(root, &[&args[..], force].concat(), None);
                        assert!(!merge.status.success(), "{what}: {}", combined(&merge));
                        assert_eq!(git(root, &["rev-parse", "main"]), trunk, "{what}");
                    }
                }

                follow_maw_until_resolved(root, &what);
                if !git(&sib, &["status", "--porcelain"]).is_empty() {
                    git_quiet(&sib, &["commit", "-qam", "sib: wip"]);
                }
                let args = ["ws", "merge", "sib", "--into", "default", "--message", "m"];
                maw(root, &args);
                let merged = git(root, &["show", "main:f2.txt"]);
                assert!(merged.contains("f2-sib"), "{what}: {merged}");
                assert!(!merged.contains("<<<<"), "{what}: {merged}");
                assert_eq!(git(root, &["show", "main:f1.txt"]), "f1-trunk", "{what}");
                assert_eq!(git(root, &["show", "main:sib.txt"]), "sib", "{what}");
            }
        }
    }
}

/// maw is killed while a sync, or its undo, replaces one open conflict by
/// another (bn-1c0yx). The recorded one can be that of the other main then: no
/// side is taken from it, and what maw says to do finishes the sync.
#[cfg(feature = "failpoints")]
#[test]
fn no_side_is_taken_from_the_conflict_of_another_main() {
    for (site, undo) in [
        ("FP_REBASE_AFTER_CHECKOUT", false),
        ("FP_SYNC_UNDO_AFTER_HEAD", true),
    ] {
        for restored in [false, true] {
            let what = format!("{site}, restored: {restored}");
            let td = tempfile::tempdir().expect("tempdir");
            let root = td.path();
            setup(root);
            let sib = ws_path(root, "sib");
            std::fs::write(sib.join("f2.txt"), "f2-sib\n").expect("write sib f2");
            git_quiet(&sib, &["commit", "-qam", "sib: f2"]);
            maw(root, &["epoch", "sync"]);
            maw(root, &["ws", "sync", "sib"]);
            std::fs::write(root.join("f2.txt"), "f2-newer\n").expect("write trunk f2");
            git_quiet(root, &["commit", "-qam", "trunk: newer"]);
            maw(root, &["epoch", "sync"]);
            let mut sync = vec!["ws", "sync", "sib"];
            if undo {
                maw(root, &sync);
                sync.push("--undo");
            }
            let stopped = maw_raw(root, &sync, Some(&format!("{site}=abort")));
            assert!(!stopped.status.success(), "{what}");

            let restore = ["restore", "--source=HEAD", "--staged", "--worktree", ":/"];
            if restored {
                git_quiet(&sib, &restore);
            }
            let state = || {
                let file = std::fs::read_to_string(sib.join("f2.txt")).expect("read f2");
                (git(&sib, &["rev-parse", "HEAD"]), file)
            };
            let before = state();
            for args in [
                &["--keep", "epoch"][..],
                &["--keep", "sib"],
                &["--keep", "both"],
                &["--list"],
            ] {
                let args = [&["ws", "resolve", "sib"], args].concat();
                let out = maw_raw(root, &args, None);
                let said = combined(&out);
                assert!(!out.status.success(), "{what}, {args:?}: {said}");
                assert!(said.contains("did not finish"), "{what}, {args:?}: {said}");
                assert!(said.contains(&restore.join(" ")), "{what}: {said}");
                assert_eq!(state(), before, "{what}, {args:?}");
            }
            git_quiet(&sib, &restore);
            maw(root, &["ws", "sync", "sib"]);
            maw(root, &["ws", "resolve", "sib", "--keep", "epoch"]);
            assert_eq!(state().1, "f2-newer\n", "{what}");
        }
    }
}

#[cfg(feature = "failpoints")]
fn follow_maw_until_resolved(root: &Path, site: &str) {
    let sib = ws_path(root, "sib");
    // Do what maw says until it has nothing to say.
    for _ in 0..4 {
        let said = maw(root, &["exec", "sib", "--", "true"]);
        if said.contains("Resolve: maw ws resolve sib --list") {
            let text = std::fs::read_to_string(sib.join("f2.txt")).expect("read f2");
            // On disk it can be resolved, and not yet committed.
            let head = git(&sib, &["show", "HEAD:f2.txt"]);
            let markers = [&text, &head].map(|t| t.matches("<<<<<<<").count());
            assert!(markers.contains(&1), "{site}: {text}{head}");
            assert!(markers.iter().all(|n| *n <= 1), "{site}: {text}{head}");
            let keep = maw_raw(root, &["ws", "resolve", "sib", "--keep", "both"], None);
            if !keep.status.success() {
                std::fs::write(sib.join("f2.txt"), "f2-trunk\nf2-sib\n").expect("resolve");
                maw(
                    root,
                    &["exec", "sib", "--", "git", "commit", "-qam", "resolved"],
                );
            }
        } else if said.contains("Resolve: maw ws sync sib") {
            maw(root, &["ws", "sync", "sib"]);
        } else if said
            .contains("resolved in the files, but not committed: maw exec sib -- git commit -am")
        {
            let message = "fix: resolve conflicts with main";
            maw(
                root,
                &["exec", "sib", "--", "git", "commit", "-am", message],
            );
        }
    }
    let said = maw(root, &["exec", "sib", "--", "true"]);
    assert!(!said.contains("CONFLICT:"), "{site}: {said}");
    assert!(!said.contains("not committed"), "{site}: {said}");
}

#[cfg(feature = "failpoints")]
fn agent_work_then_merge_sib_keeps_trunk_line(root: &Path, site: &str) {
    maw(
        root,
        &[
            "ws",
            "merge",
            "sib",
            "--into",
            "default",
            "--message",
            "merge sib",
        ],
    );
    let merged = git(root, &["show", "main:f2.txt"]);
    assert!(
        merged.contains("f2-trunk") && merged.contains("f2-sib") && !merged.contains("<<<<"),
        "{site}: {merged}"
    );
}

/// Defect B: an agent edits a path main changed AFTER the replay was judged
/// clean (the failpoint writes the file, standing in for the agent). The check
/// under the workspace's lock must see it and leave the workspace where it is
/// instead of overwriting the edit with the trunk blob.
#[cfg(feature = "failpoints")]
#[test]
fn agent_edit_after_the_judgement_is_never_overwritten() {
    for op in [
        &["ws", "sync", "sib"][..],
        &["exec", "sib", "--", "git", "status"],
        &[
            "ws",
            "merge",
            "sib",
            "--into",
            "default",
            "--message",
            "merge sib",
        ],
    ] {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        let (sib_head, base) = setup(root);
        let sib = ws_path(root, "sib");
        let victim = sib.join("f2.txt");
        maw(root, &["epoch", "sync"]);

        let spec = format!("FP_REBASE_BEFORE_SETHEAD=corrupt:{}", victim.display());
        let out = maw_raw(root, op, Some(&spec));
        let text = combined(&out);
        // `exec` runs the user's command whatever the sync did.
        assert_eq!(out.status.success(), op[0] == "exec", "{op:?}:\n{text}");
        assert!(
            text.contains("uncommitted changes") && text.contains("f2.txt"),
            "{op:?}: the edit must be named:\n{text}"
        );
        assert_eq!(
            std::fs::read(&victim).expect("read sib f2"),
            maw_core::failpoints::CORRUPT_BYTES,
            "{op:?}: the agent's edit was overwritten:\n{text}"
        );
        assert_eq!(git(&sib, &["rev-parse", "HEAD"]), sib_head, "{op:?}");
        assert_eq!(epoch_ref(root, "sib"), base, "{op:?}");
    }
}

/// Defect B: another maw process holds a workspace's rebase lock (e.g. a `maw
/// ws sync` or an auto-sync). A merge of another workspace neither needs it nor
/// touches the workspace. The workspace's own merge has to move it: it refuses
/// before anything moved, the absorb included.
#[test]
fn held_rebase_lock_stops_only_the_workspaces_own_merge() {
    use fs4::fs_std::FileExt;

    let td = tempfile::tempdir().expect("tempdir");
    let root = td.path();
    let (sib_head, base) = setup(root);
    let sib = ws_path(root, "sib");

    let lock_dir = root.join(".maw/manifold/locks/rebase");
    std::fs::create_dir_all(&lock_dir).expect("mkdir lock dir");
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_dir.join("sib.lock"))
        .expect("open lock");
    lock.try_lock_exclusive().expect("take sib rebase lock");

    let refused = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "sib",
            "--into",
            "default",
            "--message",
            "merge sib",
        ],
        None,
    );
    let text = combined(&refused);
    assert!(!refused.status.success(), "{text}");
    assert!(
        text.contains("Another rebase is in progress for workspace 'sib'"),
        "{text}"
    );
    assert_eq!(
        git(root, &["rev-parse", "refs/manifold/epoch/current"]),
        base,
        "a refused merge absorbs nothing:\n{text}"
    );

    let out = merge_src(root, None);
    let text = combined(&out);
    assert!(out.status.success(), "merge src failed:\n{text}");
    assert_eq!(
        git(&sib, &["rev-parse", "HEAD"]),
        sib_head,
        "moved HEAD of a sibling whose rebase lock is held:\n{text}"
    );
    assert_eq!(epoch_ref(root, "sib"), base);
    assert_eq!(
        std::fs::read_to_string(sib.join("f2.txt")).expect("read f2"),
        "f2-base\n",
        "the merge wrote files into a locked sibling"
    );

    drop(lock);
    agent_work_then_merge_sib_keeps_trunk(root);
}

/// A merge crashed inside COMMIT (journal written, refs not moved), then a
/// direct trunk commit landed. FF-absorb must NOT absorb the trunk commit
/// into the epoch while the journal exists: that would move the epoch away
/// from the journal's `epoch_before` and leave its recovery unable to prove
/// whether the commit landed. A `--dry-run` (which never runs recovery)
/// shows that refusal, pointing at `maw ws merge --recover`. A real merge
/// first runs that recovery under the epoch lock (bn-1fcox): the crashed
/// commit provably never landed, so it is aborted, and the merge then
/// FF-absorbs and succeeds.
#[cfg(feature = "failpoints")]
#[test]
fn ff_absorb_refuses_under_crashed_commit_journal_and_recovery_converges() {
    let td = tempfile::tempdir().expect("tempdir");
    let root = td.path();
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("f1.txt"), "f1-base\n").expect("write f1");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw init artifacts"]);
        maw(root, &["epoch", "sync"]);
    }
    for ws in ["a", "b"] {
        maw(root, &["ws", "create", ws, "--from", "main"]);
        std::fs::write(ws_path(root, ws).join(format!("{ws}.txt")), "work\n").expect("write");
        maw(root, &["exec", ws, "--", "git", "add", "-A"]);
        maw(root, &["exec", ws, "--", "git", "commit", "-m", "work"]);
    }
    let epoch0 = git(root, &["rev-parse", "refs/manifold/epoch/current"]);

    let out = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "a",
            "--into",
            "default",
            "--message",
            "merge a",
        ],
        Some("FP_COMMIT_BEFORE_BRANCH_CAS=abort"),
    );
    assert!(
        !out.status.success(),
        "the injected abort must kill the merge"
    );

    // Direct trunk commit while the crashed journal is still there.
    std::fs::write(root.join("trunk.txt"), "trunk\n").expect("write trunk");
    git_quiet(root, &["add", "trunk.txt"]);
    git_quiet(root, &["commit", "-m", "trunk"]);

    let out = maw_raw(
        root,
        &["ws", "merge", "b", "--into", "default", "--dry-run"],
        None,
    );
    let text = combined(&out);
    assert!(
        !out.status.success(),
        "FF-absorb must refuse under the journal:\n{text}"
    );
    assert!(
        text.contains("did not finish") && text.contains("maw ws merge --recover"),
        "unexpected refusal:\n{text}"
    );
    assert_eq!(
        git(root, &["rev-parse", "refs/manifold/epoch/current"]),
        epoch0,
        "the epoch must not be absorbed past the crashed merge's epoch_before"
    );

    let text = maw(
        root,
        &[
            "ws",
            "merge",
            "b",
            "--into",
            "default",
            "--message",
            "merge b",
        ],
    );
    assert!(
        text.contains("never landed"),
        "the merge must report aborting the crashed one:\n{text}"
    );
    assert!(
        ws_path(root, "a").exists(),
        "the never-landed merge destroyed nothing"
    );
    assert_eq!(git(root, &["show", "main:trunk.txt"]), "trunk");
    assert_eq!(git(root, &["show", "main:b.txt"]), "work");
}

/// bn-3rhz: the same stranding as above, for a merge that crashed BEFORE
/// COMMIT (journal in BUILD) whose owner PREPARE cannot prove dead (pid
/// reused, or no /proc). `maw ws merge --abort` refuses to clear ANY journal
/// once the epoch moved away from its `epoch_before` (the epoch-drift gate in
/// `abort_merge_state`), so FF-absorbing a trunk commit under such a journal
/// wedged the repo: PREPARE refused ("run --abort"), and --abort then refused
/// forever. FF-absorb may only proceed under a pre-COMMIT journal that
/// PREPARE will provably take over (owner dead).
#[cfg(feature = "failpoints")]
#[test]
fn ff_absorb_refuses_under_crashed_build_journal_and_recovery_converges() {
    crashed_build_journal_then_trunk_commit(true);
}

/// bn-3rhz control: a pre-COMMIT journal whose owner is provably dead is
/// taken over by PREPARE, so FF-absorb must NOT refuse — the next merge
/// absorbs the trunk commit and succeeds without any manual recovery.
#[cfg(feature = "failpoints")]
#[test]
fn ff_absorb_proceeds_under_provably_orphaned_build_journal() {
    crashed_build_journal_then_trunk_commit(false);
}

#[cfg(feature = "failpoints")]
fn crashed_build_journal_then_trunk_commit(owner_pid_reused: bool) {
    let td = tempfile::tempdir().expect("tempdir");
    let root = td.path();
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("f1.txt"), "f1-base\n").expect("write f1");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw init artifacts"]);
        maw(root, &["epoch", "sync"]);
    }
    for ws in ["a", "b"] {
        maw(root, &["ws", "create", ws, "--from", "main"]);
        std::fs::write(ws_path(root, ws).join(format!("{ws}.txt")), "work\n").expect("write");
        maw(root, &["exec", ws, "--", "git", "add", "-A"]);
        maw(root, &["exec", ws, "--", "git", "commit", "-m", "work"]);
    }
    let epoch0 = git(root, &["rev-parse", "refs/manifold/epoch/current"]);

    let out = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "a",
            "--into",
            "default",
            "--message",
            "merge a",
        ],
        Some("FP_BUILD_AFTER_MERGE_COMPUTE=abort"),
    );
    assert!(
        !out.status.success(),
        "the injected abort must kill the merge"
    );
    // The crashed owner's pid is reused by a live process (stand-in: pid 1).
    // PREPARE cannot prove the orphan dead and refuses; the same happens on a
    // platform without /proc (liveness Unknown -> Indeterminate).
    let journal = [".maw/manifold", ".manifold"]
        .iter()
        .map(|d| root.join(d).join("merge-state.json"))
        .find(|p| p.exists())
        .expect("crashed merge journal");
    let mut state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&journal).expect("read journal"))
            .expect("parse journal");
    assert_eq!(state["phase"], "build", "journal must be pre-COMMIT");
    if owner_pid_reused {
        state["owner_pid"] = serde_json::json!(1);
        std::fs::write(&journal, state.to_string()).expect("write journal");
    }

    std::fs::write(root.join("trunk.txt"), "trunk\n").expect("write trunk");
    git_quiet(root, &["add", "trunk.txt"]);
    git_quiet(root, &["commit", "-m", "trunk"]);

    let out = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "b",
            "--into",
            "default",
            "--message",
            "merge b",
        ],
        None,
    );
    let text = combined(&out);
    if !owner_pid_reused {
        assert!(out.status.success(), "orphan must be taken over:\n{text}");
        assert_eq!(git(root, &["show", "main:trunk.txt"]), "trunk");
        assert_eq!(git(root, &["show", "main:b.txt"]), "work");
        return;
    }
    assert!(
        !out.status.success(),
        "merge must refuse under the journal:\n{text}"
    );
    assert_eq!(
        git(root, &["rev-parse", "refs/manifold/epoch/current"]),
        epoch0,
        "the epoch must not be absorbed past the crashed merge's epoch_before:\n{text}"
    );

    maw(root, &["ws", "merge", "--abort"]);
    maw(
        root,
        &[
            "ws",
            "merge",
            "b",
            "--into",
            "default",
            "--message",
            "merge b",
        ],
    );
    assert_eq!(git(root, &["show", "main:trunk.txt"]), "trunk");
    assert_eq!(git(root, &["show", "main:b.txt"]), "work");
}

/// bn-3rhz: `maw epoch sync` (the documented fix after a direct trunk commit)
/// wrote the epoch unconditionally. Under a crashed COMMIT journal that moved
/// the epoch away from the journal's `epoch_before`, after which
/// `maw ws merge --abort` refuses forever. It must refuse like FF-absorb,
/// `doctor --repair` and `merge promote` do.
#[cfg(feature = "failpoints")]
#[test]
fn epoch_sync_refuses_under_crashed_commit_journal() {
    let td = tempfile::tempdir().expect("tempdir");
    let root = td.path();
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("f1.txt"), "f1-base\n").expect("write f1");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw init artifacts"]);
        maw(root, &["epoch", "sync"]);
    }
    maw(root, &["ws", "create", "a", "--from", "main"]);
    std::fs::write(ws_path(root, "a").join("a.txt"), "work\n").expect("write");
    maw(root, &["exec", "a", "--", "git", "add", "-A"]);
    maw(root, &["exec", "a", "--", "git", "commit", "-m", "work"]);
    let epoch0 = git(root, &["rev-parse", "refs/manifold/epoch/current"]);

    let out = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "a",
            "--into",
            "default",
            "--message",
            "merge a",
        ],
        Some("FP_COMMIT_BEFORE_BRANCH_CAS=abort"),
    );
    assert!(
        !out.status.success(),
        "the injected abort must kill the merge"
    );

    std::fs::write(root.join("trunk.txt"), "trunk\n").expect("write trunk");
    git_quiet(root, &["add", "trunk.txt"]);
    git_quiet(root, &["commit", "-m", "trunk"]);

    let out = maw_raw(root, &["epoch", "sync"], None);
    let text = combined(&out);
    assert!(
        !out.status.success(),
        "epoch sync must refuse under the journal:\n{text}"
    );
    assert_eq!(
        git(root, &["rev-parse", "refs/manifold/epoch/current"]),
        epoch0,
        "the epoch must not move past the crashed merge's epoch_before"
    );

    maw(root, &["ws", "merge", "--abort"]);
    maw(root, &["epoch", "sync"]);
    assert_eq!(
        git(root, &["rev-parse", "refs/manifold/epoch/current"]),
        git(root, &["rev-parse", "main"])
    );
}

/// bn-3rhz: `maw undo` moves the epoch back (CAS) — under a crashed COMMIT
/// journal that strands the journal's recovery exactly like epoch sync.
#[cfg(feature = "failpoints")]
#[test]
fn undo_refuses_under_crashed_commit_journal() {
    let td = tempfile::tempdir().expect("tempdir");
    let root = td.path();
    git_quiet(root, &["init", "-b", "main"]);
    git_quiet(root, &["config", "user.email", "test@example.com"]);
    git_quiet(root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("f1.txt"), "f1-base\n").expect("write f1");
    git_quiet(root, &["add", "-A"]);
    git_quiet(root, &["commit", "-m", "seed"]);
    maw(root, &["init"]);
    git_quiet(root, &["add", "-A"]);
    if !git(root, &["status", "--porcelain"]).is_empty() {
        git_quiet(root, &["commit", "-m", "maw init artifacts"]);
        maw(root, &["epoch", "sync"]);
    }
    for ws in ["a", "b"] {
        maw(root, &["ws", "create", ws, "--from", "main"]);
        std::fs::write(ws_path(root, ws).join(format!("{ws}.txt")), "work\n").expect("write");
        maw(root, &["exec", ws, "--", "git", "add", "-A"]);
        maw(root, &["exec", ws, "--", "git", "commit", "-m", "work"]);
    }
    maw(
        root,
        &[
            "ws",
            "merge",
            "a",
            "--into",
            "default",
            "--message",
            "merge a",
        ],
    );
    maw(root, &["ws", "sync", "b"]);
    let epoch1 = git(root, &["rev-parse", "refs/manifold/epoch/current"]);

    let out = maw_raw(
        root,
        &[
            "ws",
            "merge",
            "b",
            "--into",
            "default",
            "--message",
            "merge b",
        ],
        Some("FP_COMMIT_BEFORE_BRANCH_CAS=abort"),
    );
    assert!(
        !out.status.success(),
        "the injected abort must kill the merge"
    );

    let out = maw_raw(root, &["undo"], None);
    let text = combined(&out);
    assert!(
        !out.status.success(),
        "undo must refuse under the journal:\n{text}"
    );
    assert_eq!(
        git(root, &["rev-parse", "refs/manifold/epoch/current"]),
        epoch1,
        "the epoch must not move away from the crashed merge's epoch_before"
    );
    maw(root, &["ws", "merge", "--abort"]);
}
