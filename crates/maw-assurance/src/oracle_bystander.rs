//! **Bystander oracle** (bn-1ldwy): content git cannot see must survive ops
//! that do not own it.
//!
//! bn-38xw0 shipped two bugs no SG1 oracle could see. The checkout's
//! stale-file sweep walked the WHOLE target worktree and `rmdir`ed every empty
//! directory it reached — on the consolidated root that descended into
//! `.maw/workspaces/*/target/` — and `maw ws merge --into ws:<name>` checked
//! the target branch out over the repo root. Oracle A judges committed
//! reachability, the worktree oracles judge only git-visible (tracked) state,
//! and an empty or ignored directory is neither.
//!
//! The oracle plants, in every live workspace (and the repo root), three
//! things git never tracks:
//!
//! - [`EMPTY_DIR`] — an empty untracked directory;
//! - [`IGNORED_NESTED_DIR`] — a nested empty directory under an ignored
//!   `target/` (a sibling's build scratch dir, the bn-38xw0 casualty);
//! - [`IGNORED_FILE`] — an ignored regular file with fixed bytes.
//!
//! After every op each planted workspace must still hold all three, unless
//! the workspace was destroyed (the driver calls [`BystanderPlants::forget`]).
//! The plant names are outside every generator path namespace (`ws-<n>/…`,
//! `shared/…`, `trunk/…`) and never tracked, so no merge legitimately changes
//! them — not even in the op's own target workspace — and there is no
//! per-target carve-out.
//!
//! Ignore rules go in the repo's common `info/exclude` ([`install_exclude_rules`]),
//! so the tracked trees — and with them every commit OID and op-stream digest
//! — are unchanged.
#![allow(clippy::doc_markdown)]
#![allow(clippy::missing_errors_doc)]

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Empty untracked directory planted at each workspace root.
pub const EMPTY_DIR: &str = "sg1-bystander-empty";
/// Nested empty directory under the ignored `target/`.
pub const IGNORED_NESTED_DIR: &str = "target/sg1-bystander/nested";
/// Ignored regular file planted at each workspace root.
pub const IGNORED_FILE: &str = "sg1-bystander.ignored";
/// The ignored file's bytes.
pub const IGNORED_FILE_BYTES: &[u8] = b"sg1 bystander plant: ignored, must survive every op\n";
/// The `info/exclude` rules that make [`IGNORED_NESTED_DIR`] and
/// [`IGNORED_FILE`] ignored in every worktree of the repo.
pub const EXCLUDE_RULES: &str =
    "# sg1 bystander plants (bn-1ldwy)\n/target/\n/sg1-bystander.ignored\n";

/// `true` iff `rel` (`/`-separated, workspace-relative) is or is under a plant.
///
/// Harness code that snapshots a workspace directory wholesale (the in-proc
/// model's commit) skips these, as git would.
#[must_use]
pub fn is_plant_path(rel: &str) -> bool {
    rel == IGNORED_FILE
        || rel == EMPTY_DIR
        || rel == "target"
        || rel.starts_with("target/")
        || rel.starts_with(&format!("{EMPTY_DIR}/"))
}

/// Append [`EXCLUDE_RULES`] to the `info/exclude` of the repository whose
/// common git dir is `git_common_dir` (shared by every linked worktree).
pub fn install_exclude_rules(git_common_dir: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    let info = git_common_dir.join("info");
    std::fs::create_dir_all(&info)?;
    let path = info.join("exclude");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.contains(EXCLUDE_RULES) {
        return Ok(());
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        f.write_all(b"\n")?;
    }
    f.write_all(EXCLUDE_RULES.as_bytes())
}

/// A bystander plant that did not survive an op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BystanderViolation {
    /// Workspace whose plant is gone (`"<root>"` for the repo root).
    pub workspace: String,
    /// The plant ([`EMPTY_DIR`], [`IGNORED_NESTED_DIR`], [`IGNORED_FILE`]),
    /// or `"<workspace dir>"` when the whole directory vanished.
    pub plant: &'static str,
    /// What was found instead.
    pub detail: String,
}

impl fmt::Display for BystanderViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BystanderSurvival (bn-1ldwy): workspace '{}' lost its untracked/ignored plant \
             '{}' ({})",
            self.workspace, self.plant, self.detail
        )
    }
}

/// The planted workspaces and the per-step check. See the module docs.
#[derive(Debug, Default)]
pub struct BystanderPlants {
    planted: BTreeMap<String, PathBuf>,
    checks: u64,
}

impl BystanderPlants {
    /// An empty set (nothing planted).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Plant all three bystanders in `dir` (workspace `ws`) and start
    /// expecting them. A workspace already planted is left alone: its plants
    /// are judged by [`Self::check`], never silently re-created.
    pub fn plant(&mut self, ws: &str, dir: &Path) -> std::io::Result<()> {
        if self.planted.contains_key(ws) {
            return Ok(());
        }
        std::fs::create_dir_all(dir.join(EMPTY_DIR))?;
        std::fs::create_dir_all(dir.join(IGNORED_NESTED_DIR))?;
        std::fs::write(dir.join(IGNORED_FILE), IGNORED_FILE_BYTES)?;
        self.planted.insert(ws.to_owned(), dir.to_path_buf());
        Ok(())
    }

    /// Stop expecting `ws`'s plants (the workspace was legitimately
    /// destroyed).
    pub fn forget(&mut self, ws: &str) {
        self.planted.remove(ws);
    }

    /// Whether `ws` is planted.
    #[must_use]
    pub fn is_planted(&self, ws: &str) -> bool {
        self.planted.contains_key(ws)
    }

    /// Names of the planted workspaces.
    pub fn planted(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.planted.iter().map(|(k, v)| (k.as_str(), v.as_path()))
    }

    /// Per-plant judgements made so far (non-vacuity evidence).
    #[must_use]
    pub const fn checks(&self) -> u64 {
        self.checks
    }

    /// Every planted workspace must still hold all three plants.
    pub fn check(&mut self) -> Vec<BystanderViolation> {
        let mut out = Vec::new();
        for (ws, dir) in &self.planted {
            if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
                out.push(BystanderViolation {
                    workspace: ws.clone(),
                    plant: "<workspace dir>",
                    detail: format!(
                        "{} is gone, but the workspace was not destroyed",
                        dir.display()
                    ),
                });
                continue;
            }
            for plant in [EMPTY_DIR, IGNORED_NESTED_DIR] {
                self.checks += 1;
                match std::fs::symlink_metadata(dir.join(plant)) {
                    Ok(m) if m.is_dir() => {}
                    Ok(m) => out.push(BystanderViolation {
                        workspace: ws.clone(),
                        plant,
                        detail: format!("replaced by a {:?}", m.file_type()),
                    }),
                    Err(e) => out.push(BystanderViolation {
                        workspace: ws.clone(),
                        plant,
                        detail: format!("directory gone ({e})"),
                    }),
                }
            }
            self.checks += 1;
            let file = dir.join(IGNORED_FILE);
            let ok = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file())
                && std::fs::read(&file).is_ok_and(|b| b == IGNORED_FILE_BYTES);
            if !ok {
                out.push(BystanderViolation {
                    workspace: ws.clone(),
                    plant: IGNORED_FILE,
                    detail: "file gone or its bytes changed".to_owned(),
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BystanderPlants, EMPTY_DIR, IGNORED_FILE, IGNORED_NESTED_DIR, install_exclude_rules,
        is_plant_path,
    };

    #[test]
    fn planted_workspace_is_clean_until_a_plant_goes() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = BystanderPlants::new();
        b.plant("ws-0", dir.path()).unwrap();
        assert!(b.check().is_empty());
        assert_eq!(b.checks(), 3);
        std::fs::remove_dir(dir.path().join(IGNORED_NESTED_DIR)).unwrap();
        let v = b.check();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].plant, IGNORED_NESTED_DIR);
        std::fs::remove_dir(dir.path().join(EMPTY_DIR)).unwrap();
        std::fs::write(dir.path().join(IGNORED_FILE), "x").unwrap();
        assert_eq!(b.check().len(), 3);
    }

    #[test]
    fn vanished_workspace_is_flagged_unless_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("w");
        std::fs::create_dir(&ws).unwrap();
        let mut b = BystanderPlants::new();
        b.plant("w", &ws).unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
        assert_eq!(b.check()[0].plant, "<workspace dir>");
        b.forget("w");
        assert!(b.check().is_empty());
    }

    #[test]
    fn plants_are_invisible_to_git_status() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q"]);
        install_exclude_rules(&root.join(".git")).unwrap();
        install_exclude_rules(&root.join(".git")).unwrap();
        let excl = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert_eq!(excl.matches("bn-1ldwy").count(), 1, "rules appended once");
        BystanderPlants::new().plant("default", root).unwrap();
        assert_eq!(git(&["status", "--porcelain", "--untracked-files=all"]), "");
        assert!(is_plant_path(IGNORED_FILE));
        assert!(is_plant_path("target/sg1-bystander/nested/x"));
        assert!(!is_plant_path("shared/file-0.txt"));
    }
}
