use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use maw_git::GitRepo as _;

use crate::release_prepare::{PreflightArgs, PrepareArgs, run_preflight, run_prepare};
use crate::transport::carveout;
use crate::workspace::{MawConfig, git_cwd, repo_root};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct ReleaseArgs {
    /// Release sub-step (`prepare` / `preflight`). Omit for the bare tag+push.
    #[command(subcommand)]
    pub command: Option<ReleaseCommand>,

    /// Version tag to create (e.g., v0.30.1)
    ///
    /// Bare form: tag & push a release whose version bump is already committed.
    /// Must start with 'v' followed by a semver-like version.
    #[arg(value_name = "TAG")]
    pub tag: Option<String>,
}

#[derive(Subcommand)]
pub enum ReleaseCommand {
    /// Prepare a release: lockstep version bump + Cargo.lock + CHANGELOG scaffold (uncommitted)
    ///
    /// Bumps the workspace version and every internal path-dep version string
    /// across all Cargo.tomls, regenerates Cargo.lock, and scaffolds a
    /// CHANGELOG section header matching the file's own heading style.
    /// Leaves everything uncommitted for review. Idempotent; refuses on a
    /// dirty tree (outside its own edit surface).
    ///
    /// Works with either layout: `[workspace.package] version` inherited by
    /// members, or `[workspace]` plus a root `[package] version` where members
    /// pin their own. In the latter, only crates already sharing the root
    /// version move.
    #[command(verbatim_doc_comment)]
    Prepare(PrepareArgs),

    /// Check release readiness without mutating anything
    ///
    /// Verifies version consistency (workspace + internal path-deps +
    /// Cargo.lock), that the CHANGELOG has the target section, and that the
    /// tree is clean. Also runs in PR CI (`just release-preflight`).
    #[command(verbatim_doc_comment)]
    Preflight(PreflightArgs),
}

/// Tag and push a release in one step.
///
/// Does everything after the version bump commit:
///   1. Advance branch to current epoch (if needed)
///   2. Push branch to origin
///   3. Create git tag at the branch tip
///   4. Push git tag to origin
///
/// Assumes the version bump is already merged (via `maw ws merge`).
#[allow(clippy::too_many_lines)]
/// # Errors
///
/// Returns an error if release validation or git operations fail.
pub fn run(args: &ReleaseArgs) -> Result<()> {
    match &args.command {
        Some(ReleaseCommand::Prepare(a)) => return run_prepare(a),
        Some(ReleaseCommand::Preflight(a)) => return run_preflight(a),
        None => {}
    }

    let tag = args.tag.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "missing release tag\n  \
             Usage: maw release <vX.Y.Z>          (tag & push a committed bump)\n         \
             maw release prepare <vX.Y.Z>  (lockstep bump + CHANGELOG, uncommitted)\n         \
             maw release preflight [vX.Y.Z] (check release readiness)"
        )
    })?;

    // Validate tag format
    if !tag.starts_with('v') {
        bail!(
            "Tag must start with 'v' (e.g., v1.0.0)\n  \
             Got: {tag}"
        );
    }

    let root = repo_root()?;
    let _cwd = git_cwd()?;
    let config = MawConfig::load(&root)?;
    let branch = config.branch();

    // Step 1: Ensure branch is aligned safely with the current epoch
    println!("Ensuring {branch} is at current epoch...");
    let repo = maw_git::GixRepo::open(&root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;

    let epoch_oid = match repo.rev_parse_opt("refs/manifold/epoch/current") {
        Ok(Some(oid)) => oid.to_string(),
        _ => bail!(
            "No current epoch found.\n  \
             Run `maw init` and `maw ws merge` first."
        ),
    };

    // Read current branch position
    let branch_ref = format!("refs/heads/{branch}");
    let branch_oid = repo
        .rev_parse_opt(&branch_ref)
        .ok()
        .flatten()
        .map(|o| o.to_string())
        .unwrap_or_default();

    let release_oid = if branch_oid == epoch_oid {
        println!("  {branch} already at current epoch.");
        epoch_oid
    } else if branch_oid.is_empty() {
        println!(
            "  Creating {branch} at epoch ({})...",
            short_oid(&epoch_oid)
        );
        let ref_name = maw_git::RefName::new(&branch_ref)
            .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?;
        let oid: maw_git::GitOid = epoch_oid
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid epoch OID: {e}"))?;
        repo.write_ref(&ref_name, oid, &format!("release: create {branch}"))
            .map_err(|e| anyhow::anyhow!("Failed to set {branch}: {e}"))?;
        epoch_oid
    } else if git_is_ancestor(&root, &branch_oid, &epoch_oid)? {
        println!(
            "  Advancing {branch} to epoch ({})...",
            short_oid(&epoch_oid)
        );
        let ref_name = maw_git::RefName::new(&branch_ref)
            .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?;
        let oid: maw_git::GitOid = epoch_oid
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid epoch OID: {e}"))?;
        repo.write_ref(&ref_name, oid, &format!("release: advance {branch}"))
            .map_err(|e| anyhow::anyhow!("Failed to advance {branch}: {e}"))?;
        epoch_oid
    } else if git_is_ancestor(&root, &epoch_oid, &branch_oid)? {
        println!(
            "  {branch} is ahead of current epoch ({} > {}). Not rewinding.",
            &branch_oid[..12.min(branch_oid.len())],
            short_oid(&epoch_oid)
        );
        println!(
            "  WARNING: refs/manifold/epoch/current is stale for this branch tip; releasing from {branch}."
        );
        branch_oid
    } else {
        bail!(
            "Ref divergence detected: {branch} and refs/manifold/epoch/current do not have an ancestor relationship.\n  \
             Refusing to release to avoid tagging an ambiguous history.\n  \
             To inspect:\n    \
             git -C {} log --oneline --graph --decorate --max-count=30 {branch} refs/manifold/epoch/current",
            root.display()
        );
    };

    // bn-k8848: never publish a deletion the user could not see.
    crate::workspace::kept::refuse_trunk_dropping_kept(&root, &release_oid)?;

    // Get commit info for reporting
    let commit_info = get_commit_info(&root, &release_oid)?;
    println!("  {branch} -> {commit_info}");

    // Step 2: Push branch to origin (transport carveout via wrapper).
    println!("Pushing {branch} to origin...");
    let push = carveout::git_push_protocol(&root, &["origin", branch], branch)?;

    if !push.status.success() {
        let stderr = String::from_utf8_lossy(&push.stderr);
        bail!(
            "Push failed: {}\n  \
             Check: git -C {} log --oneline -5",
            stderr.trim(),
            root.display()
        );
    }

    let push_stderr = String::from_utf8_lossy(&push.stderr);
    if push_stderr.contains("Everything up-to-date") {
        println!("  {branch} was already up to date.");
    } else {
        println!("  Pushed.");
    }

    // Step 3: Create git tag at the branch tip
    println!("Creating tag {tag}...");
    create_or_verify_tag(&root, tag, &release_oid)?;

    // Step 4: Push git tag to origin (transport carveout via wrapper).
    println!("Pushing tag {tag} to origin...");
    let push_tag = carveout::git_push_protocol(&root, &["origin", tag], &format!("tag {tag}"))?;

    if !push_tag.status.success() {
        let stderr = String::from_utf8_lossy(&push_tag.stderr);
        bail!(
            "Failed to push tag: {}\n  \
             Try: git push origin {tag}",
            stderr.trim()
        );
    }

    println!();
    println!("Released {tag}!");
    println!("  Branch: {branch} -> {commit_info}");
    println!("  Tag:    {tag} pushed to origin");

    Ok(())
}

fn git_is_ancestor(root: &std::path::Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let ancestor_oid: maw_git::GitOid = ancestor
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid ancestor OID: {e}"))?;
    let descendant_oid: maw_git::GitOid = descendant
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid descendant OID: {e}"))?;
    repo.is_ancestor(ancestor_oid, descendant_oid)
        .map_err(|e| anyhow::anyhow!("is_ancestor failed: {e}"))
}

/// Get a short commit info line for a commit hash.
fn get_commit_info(root: &std::path::Path, oid: &str) -> Result<String> {
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    let git_oid: maw_git::GitOid = oid
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid OID: {e}"))?;
    match repo.read_commit(git_oid) {
        Ok(info) => {
            let short_oid = &oid[..12.min(oid.len())];
            let subject = info.message.lines().next().unwrap_or("").to_string();
            Ok(format!("{short_oid} {subject}"))
        }
        Err(_) => Ok(oid[..12.min(oid.len())].to_string()),
    }
}

fn short_oid(oid: &str) -> &str {
    &oid[..12.min(oid.len())]
}

/// Returns true when `err` is a ref-update CAS conflict.
///
/// Classifies by the typed [`maw_git::GitError::RefConflict`] variant rather
/// than substring-matching the error's `Display` text (bn-2gbv, follow-up to
/// bn-36id). `create_or_verify_tag`'s retry path exists specifically for the
/// create-only CAS failure (tag ref already exists), which is exactly what
/// `RefConflict` represents.
const fn is_ref_cas_conflict(err: &maw_git::GitError) -> bool {
    matches!(err, maw_git::GitError::RefConflict { .. })
}

fn create_or_verify_tag(root: &std::path::Path, tag: &str, release_oid: &str) -> Result<()> {
    if let Some(existing_oid) = resolve_tag_target_oid(root, tag)? {
        if existing_oid == release_oid {
            println!(
                "  Git tag {tag} already exists at {}.",
                short_oid(release_oid)
            );
            return Ok(());
        }
        bail!(
            "Git tag {tag} already exists at {}, but this release targets {}.\n  \
             Refusing to push a tag that points at the wrong commit.\n  \
             Inspect locally:\n    \
             git -C {} show --no-patch --decorate {tag}\n    \
             git -C {} show --no-patch --decorate {}",
            short_oid(&existing_oid),
            short_oid(release_oid),
            root.display(),
            root.display(),
            short_oid(release_oid)
        );
    }

    // Create a lightweight tag via gix: write refs/tags/<tag> pointing at the
    // release commit. Atomic ref update gives us the same "create-if-not-exists"
    // semantics as `git tag <name> <oid>` (errors out if the ref already exists).
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;

    let tag_ref = format!("refs/tags/{tag}");
    let ref_name = maw_git::RefName::new(&tag_ref)
        .map_err(|e| anyhow::anyhow!("invalid tag ref '{tag_ref}': {e}"))?;
    let oid: maw_git::GitOid = release_oid
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid release OID '{release_oid}': {e}"))?;

    // Use atomic_ref_update with `expected_old_oid = ZERO` to assert the tag
    // does not yet exist — matches `git tag <name>` "already exists" behavior.
    let edit = maw_git::RefEdit {
        name: ref_name,
        new_oid: oid,
        expected_old_oid: maw_git::GitOid::ZERO,
    };
    match repo.atomic_ref_update(&[edit]) {
        Ok(()) => Ok(()),
        Err(e) => {
            let msg = e.to_string();
            if is_ref_cas_conflict(&e) {
                // Race: another process just wrote the tag. Re-check.
                let existing_oid = resolve_tag_target_oid(root, tag)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Git reported that tag {tag} exists, but it could not be resolved"
                    )
                })?;
                if existing_oid == release_oid {
                    println!(
                        "  Git tag {tag} already exists at {}.",
                        short_oid(release_oid)
                    );
                    return Ok(());
                }
                bail!(
                    "Git tag {tag} was created concurrently at {}, but this release targets {}.\n  \
                     Refusing to push a tag that points at the wrong commit.",
                    short_oid(&existing_oid),
                    short_oid(release_oid)
                );
            }
            bail!("Failed to create git tag: {msg}");
        }
    }
}

fn resolve_tag_target_oid(root: &std::path::Path, tag: &str) -> Result<Option<String>> {
    let repo = maw_git::GixRepo::open(root)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", root.display()))?;
    // `<ref>^{}` peels annotated tags to the underlying commit; for lightweight
    // tags the peel is the commit itself. Use rev_parse_opt to mirror the
    // previous `git rev-parse --verify --quiet refs/tags/<tag>^{}` behavior.
    let spec = format!("refs/tags/{tag}^{{}}");
    let oid = repo
        .rev_parse_opt(&spec)
        .map_err(|e| anyhow::anyhow!("Failed to inspect git tag: {e}"))?;
    Ok(oid.map(|o| o.to_string()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use super::{create_or_verify_tag, is_ref_cas_conflict, resolve_tag_target_oid};

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap_or_else(|e| panic!("failed to run git {}: {e}", args.join(" ")));
        assert!(
            output.status.success(),
            "git {} failed:\nstdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn repo_with_two_commits() -> (TempDir, String, String) {
        let dir = TempDir::new().expect("operation should succeed");
        let root = dir.path();
        git(root, &["init"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test User"]);

        std::fs::write(root.join("file.txt"), "one\n").expect("operation should succeed");
        git(root, &["add", "file.txt"]);
        git(root, &["commit", "-m", "first"]);
        let first = git(root, &["rev-parse", "HEAD"]);

        std::fs::write(root.join("file.txt"), "two\n").expect("operation should succeed");
        git(root, &["commit", "-am", "second"]);
        let second = git(root, &["rev-parse", "HEAD"]);

        (dir, first, second)
    }

    #[test]
    fn create_or_verify_tag_accepts_existing_tag_at_release_commit() {
        let (dir, first, _) = repo_with_two_commits();
        let root = dir.path();
        git(root, &["tag", "v1.0.0", &first]);

        create_or_verify_tag(root, "v1.0.0", &first).expect("operation should succeed");

        assert_eq!(
            resolve_tag_target_oid(root, "v1.0.0")
                .expect("operation should succeed")
                .as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn create_or_verify_tag_rejects_existing_tag_at_different_commit() {
        let (dir, first, second) = repo_with_two_commits();
        let root = dir.path();
        git(root, &["tag", "v1.0.0", &first]);

        let err = create_or_verify_tag(root, "v1.0.0", &second)
            .expect_err("tag mismatch must be rejected")
            .to_string();

        assert!(err.contains("already exists at"), "{err}");
        assert!(err.contains("release targets"), "{err}");
        assert_eq!(
            resolve_tag_target_oid(root, "v1.0.0")
                .expect("operation should succeed")
                .as_deref(),
            Some(first.as_str())
        );
    }

    // -- is_ref_cas_conflict: typed classification (bn-2gbv) --

    #[test]
    fn is_ref_cas_conflict_true_for_ref_conflict_variant() {
        let err = maw_git::GitError::RefConflict {
            ref_name: "refs/tags/v1.0.0".to_string(),
            message: "was not supposed to exist".to_string(),
        };
        assert!(is_ref_cas_conflict(&err));
    }

    #[test]
    fn is_ref_cas_conflict_false_for_lookalike_backend_error() {
        // A BackendError whose message happens to contain the words the old
        // substring check looked for ("conflict", "exists", "expected",
        // "MustNotExist") must NOT be classified as a ref CAS conflict —
        // only the typed RefConflict variant should match.
        let err = maw_git::GitError::BackendError {
            message: "conflict: tag exists, expected MustNotExist semantics".to_string(),
        };
        assert!(!is_ref_cas_conflict(&err));
    }

    #[test]
    fn is_ref_cas_conflict_false_for_unrelated_variants() {
        assert!(!is_ref_cas_conflict(&maw_git::GitError::NotFound {
            message: "conflict".to_string(),
        }));
        assert!(!is_ref_cas_conflict(&maw_git::GitError::PushFailed {
            remote: "origin".to_string(),
            message: "exists and expected MustNotExist".to_string(),
        }));
    }
}
