//! A worktree never takes its last commit with it (bn-2rwzt).
//!
//! HEAD of a detached worktree is often the only thing that names its commits.
//! Without the worktree they are on no ref, and git deletes them one day. So
//! [`keep_commit`] puts such a commit on a recovery ref, and nothing in this
//! crate removes the record of a worktree before that.

use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::GitError;
use crate::gix_repo::GixRepo;
use crate::repo::GitRepo as _;
use crate::types::{GitOid, RefName};

/// Where the recovery refs are: `<prefix><workspace>/<timestamp>`.
pub const RECOVERY_PREFIX: &str = "refs/manifold/recovery/";

const EPOCH: &str = "refs/manifold/epoch/current";

/// Recovery refs are deleted some time after their creation. One that is older
/// than this says nothing about whether the commit is kept from now on.
const FRESH: Duration = Duration::from_hours(1);

/// A commit that would have been on no ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptCommit {
    /// Name of the worktree that had it.
    pub worktree: String,
    pub commit: GitOid,
    /// The recovery ref that has it now.
    pub ref_name: String,
}

/// Make sure that `commit` stays when the worktree `name` goes. Returns the
/// recovery ref that has it, which is a new one unless there was a fresh one;
/// `None` if it needs none, because a branch or a tag has it.
///
/// # Errors
///
/// Returns an error if the commit does not exist or the ref cannot be written.
/// The worktree must not go then.
pub fn keep_commit(
    repo: &GixRepo,
    name: &str,
    commit: GitOid,
) -> Result<Option<KeptCommit>, GitError> {
    repo.read_commit(commit)?;
    if on_a_lasting_ref(repo, commit) {
        return Ok(None);
    }
    let kept = |ref_name: String| KeptCommit {
        worktree: name.to_owned(),
        commit,
        ref_name,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let prefix = format!("{RECOVERY_PREFIX}{name}/");
    let fresh = format!("{prefix}{}", ref_timestamp(now.saturating_sub(FRESH)));
    for (pin, oid) in repo.list_refs(&prefix)? {
        // The timestamps sort like the times. `<kind>-<timestamp>` has a letter
        // there, and is a snapshot of something else.
        let is_fresh = pin.as_str() >= fresh.as_str()
            && pin.as_str()[prefix.len()..].starts_with(|c: char| c.is_ascii_digit());
        if is_fresh && repo.is_ancestor(commit, oid).unwrap_or(false) {
            return Ok(Some(kept(pin.as_str().to_owned())));
        }
    }
    let ref_name = format!("{prefix}{}", ref_timestamp(now));
    let message = format!("maw: keep the commits of worktree {name}");
    let pin = RefName::new(&ref_name).map_err(|e| GitError::BackendError {
        message: format!("{ref_name}: {e}"),
    })?;
    repo.write_ref(&pin, commit, &message)?;
    Ok(Some(kept(ref_name)))
}

/// Whether a branch, a remote branch, a tag or the epoch contains `commit`. If
/// that cannot be told: no, which costs one ref too many.
pub fn on_a_lasting_ref(repo: &GixRepo, commit: GitOid) -> bool {
    // What it is nearly always, and without another process.
    let epoch = repo.rev_parse_opt(EPOCH).ok().flatten();
    if epoch.is_some_and(|epoch| repo.is_ancestor(commit, epoch).unwrap_or(false)) {
        return true;
    }
    let mut git = Command::new("git");
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        git.env_remove(variable);
    }
    // Not in the directory of the caller: git fails if that is gone, and a
    // workspace that is being removed can be the one the user is in.
    git.current_dir(repo.common_dir())
        .args(["--git-dir", "."])
        .args(["for-each-ref", "--count=1", "--format=%(refname)"])
        .arg(format!("--contains={commit}"))
        .args(["refs/heads", "refs/remotes", "refs/tags"])
        .output()
        .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
}

/// UTC with nanoseconds, as in the name of a recovery ref:
/// `2026-12-26T10-47-49.674989811Z`.
#[must_use]
pub fn ref_timestamp(since_epoch: Duration) -> String {
    utc_timestamp(since_epoch).replace(':', "-")
}

/// UTC with nanoseconds: `2026-12-26T10:47:49.674989811Z`.
#[must_use]
pub fn utc_timestamp(since_epoch: Duration) -> String {
    let secs = since_epoch.as_secs();
    let (year, month, day) = days_to_ymd(secs / 86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:09}Z",
        (secs / 3_600) % 24,
        (secs / 60) % 60,
        secs % 60,
        since_epoch.subsec_nanos()
    )
}

/// Year, month and day of a day since 1970-01-01.
#[must_use]
pub const fn days_to_ymd(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo {
        dir: tempfile::TempDir,
        repo: GixRepo,
    }

    impl Repo {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let git = |args: &[&str]| run(dir.path(), args);
            git(&["init", "-q", "-b", "main"]);
            git(&["commit", "-q", "--allow-empty", "-m", "base"]);
            let repo = GixRepo::open(dir.path()).expect("open");
            Self { dir, repo }
        }

        fn git(&self, args: &[&str]) -> String {
            run(self.dir.path(), args)
        }

        /// A commit on no ref.
        fn stray(&self) -> GitOid {
            let oid = self.git(&["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "stray"]);
            oid.parse().expect("oid")
        }

        fn pin(&self, leaf: &str, oid: GitOid) {
            let name = format!("{RECOVERY_PREFIX}w/{leaf}");
            self.git(&["update-ref", &name, &oid.to_string()]);
        }

        /// Whether it gets a new recovery ref.
        fn keeps(&self, oid: GitOid) -> bool {
            let refs = || self.git(&["for-each-ref", RECOVERY_PREFIX]);
            let before = refs();
            let kept = keep_commit(&self.repo, "w", oid).expect("keep");
            let new = refs() != before;
            if let Some(kept) = kept {
                assert_eq!(self.git(&["rev-parse", &kept.ref_name]), oid.to_string());
            } else {
                assert!(!new);
            }
            new
        }
    }

    fn run(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn only_a_commit_on_no_lasting_ref_is_kept() {
        for lasting in [
            "refs/heads/b",
            "refs/tags/t",
            "refs/remotes/origin/b",
            "refs/manifold/epoch/current",
        ] {
            let r = Repo::new();
            let stray = r.stray();
            r.git(&["update-ref", lasting, &stray.to_string()]);
            assert!(!r.keeps(stray), "{lasting}");
        }
        for passing in ["refs/manifold/ws/w", "refs/manifold/epoch/ws/w"] {
            let r = Repo::new();
            let stray = r.stray();
            r.git(&["update-ref", passing, &stray.to_string()]);
            assert!(r.keeps(stray), "{passing}");
        }
        let r = Repo::new();
        let head: GitOid = r.git(&["rev-parse", "HEAD"]).parse().expect("oid");
        assert!(!r.keeps(head));
    }

    #[test]
    fn a_new_recovery_ref_of_the_same_worktree_is_enough() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("now");
        let at = |ago| ref_timestamp(now.saturating_sub(Duration::from_secs(ago)));
        for (leaf, enough) in [
            (at(60), true),
            (at(86_400), false),
            (format!("materialize-{}", at(60)), false),
        ] {
            let r = Repo::new();
            let stray = r.stray();
            r.pin(&leaf, stray);
            assert_eq!(!r.keeps(stray), enough, "{leaf}");
        }
        let r = Repo::new();
        let stray = r.stray();
        assert!(r.keeps(stray));
        assert!(!r.keeps(stray), "once is enough");
    }

    #[test]
    fn a_commit_that_does_not_exist_is_an_error() {
        let r = Repo::new();
        let missing = "1234567890123456789012345678901234567890"
            .parse()
            .expect("oid");
        assert!(keep_commit(&r.repo, "w", missing).is_err());
    }

    #[test]
    fn timestamps() {
        let t = Duration::new(1_798_282_069, 674_989_811);
        assert_eq!(utc_timestamp(t), "2026-12-26T10:47:49.674989811Z");
        assert_eq!(ref_timestamp(t), "2026-12-26T10-47-49.674989811Z");
        assert_eq!(
            utc_timestamp(Duration::ZERO),
            "1970-01-01T00:00:00.000000000Z"
        );
    }
}
