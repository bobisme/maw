//! Resolve working-copy conflicts in a workspace.
//!
//! After a merge produces local-vs-merge conflicts (the target workspace had
//! uncommitted edits overlapping with merged files), this module resolves
//! them by parsing diff3 conflict markers and replacing file content with the
//! chosen side.
//!
//! Conflict markers use labeled sides (workspace names) so agents and humans
//! can resolve by name rather than ours/theirs.
//!
//! `--keep` accepts two forms:
//! - `NAME` — resolve all conflicted files to NAME's version
//! - `PATH=NAME` — resolve one file
//!
//! Per-block resolution via `cf-N=NAME` is not currently supported on the
//! structured sidecar path; the legacy path still parses it internally for
//! backward compatibility but the CLI surface advertises only NAME and
//! PATH=NAME.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use maw_core::merge::materialize::{EPOCH_SIDE, main_side, side_of_label};

use maw_git::GitRepo as _;

use crate::format::OutputFormat;

use super::repo_root;

// ---------------------------------------------------------------------------
// Placeholder header reconstruction (bn-39i8)
// ---------------------------------------------------------------------------

/// Result of attempting to reconstruct a conflict sidecar from placeholder headers.
enum ReconstructionResult {
    /// Successfully reconstructed N conflicts from headers; sidecar written.
    Ok(usize),
    /// One or more placeholders had headers that could not be parsed (e.g. OID
    /// lines removed). Returns a description of the first failure so the caller
    /// can emit the graceful-refusal message.
    ParseFailure(String),
}

/// Try to reconstruct the structured conflict sidecar by parsing the header
/// lines embedded in each placeholder blob (bn-36zz / bn-39i8).
///
/// # Supported header formats
///
/// **Text conflict** (first line: `<prefix> structured conflict at <path>`):
/// ```text
/// # structured conflict at src/foo.rs
/// # base blob: <oid>          ← optional (absent for add/add)
/// # side epoch blob: <oid>
/// # side <ws> blob: <oid>
/// ```
///
/// **Binary conflict** (first line: `<prefix> BINARY CONFLICT at <path>`):
/// ```text
/// # BINARY CONFLICT at src/img.png — inlined markers would corrupt the file.
/// # Pick a side with: maw ws resolve <workspace> --keep <side-name>
/// # side: <ws>  @  <oid>
/// ```
///
/// **Modify/delete** (first line: `# modify/delete conflict at <path>`):
/// ```text
/// # modify/delete conflict at src/old.rs
/// # modifier: <name> @ <oid>
/// # deleter:  <name> @ <oid>
/// ```
///
/// `<prefix>` is one of [`maw_core::merge::materialize::HEADER_PREFIXES`]
/// (`#`, `//`, or `--`) — bn-drk3 made the structured-conflict and
/// binary-conflict headers comment-syntax-aware based on the conflicted
/// file's extension (e.g. `.rs` gets `//` so a conflicted Rust file's first
/// line stays legal source instead of producing a mystery rustc syntax
/// error — see bn-1m4d item 2). Whichever prefix the header's first line
/// used is also the prefix its continuation lines (`base blob:`, `side …
/// blob:`) use, since materialize.rs picks the prefix once per file and
/// applies it consistently. Workspaces created before bn-drk3 — and any
/// conflict at an extension the map still sends to `#` — keep using the
/// legacy `#` form forever; this parser accepts all three prefixes for both
/// the structured and binary forms. The modify/delete form is unaffected by
/// bn-drk3 and always uses `#` (out of scope — see bn-drk3 for rationale).
///
/// # Safety
///
/// Reconstruction ONLY writes sidecars that match reality: every OID extracted
/// from a header is verified against the object store before being accepted.
/// Placeholders that cannot be parsed or whose OIDs are absent from the store
/// are refused and the function returns `ParseFailure` for those paths, leaving
/// the caller to emit the graceful-refusal guidance instead.
///
/// Reconstruction does NOT happen inside the merge gate — it is only triggered
/// through `maw ws resolve`, preserving the bn-28d1 tripwire.
#[expect(
    clippy::too_many_lines,
    reason = "placeholder parsing covers 4 conflict formats with per-format error handling"
)]
fn try_reconstruct_sidecar_from_placeholders(
    root: &Path,
    workspace: &str,
    ws_path: &Path,
    placeholder_paths: &[PathBuf],
) -> ReconstructionResult {
    use maw_core::merge::types::ConflictTree;
    use maw_core::model::conflict::{Conflict, ConflictSide};
    use maw_core::model::ordering::OrderingKey;
    use maw_core::model::patch::FileId;
    use maw_core::model::types::{EpochId, GitOid, WorkspaceId};

    // Open the repo at the workspace path for OID verification.
    let repo = match maw_git::GixRepo::open(ws_path) {
        Ok(r) => r,
        Err(e) => {
            return ReconstructionResult::ParseFailure(format!(
                "could not open workspace git repo for OID verification: {e}"
            ));
        }
    };

    // Build a synthetic OrderingKey using a dummy epoch/workspace — these
    // fields are display-only; correctness is in the OIDs, not timestamps.
    // We use the all-zeros OID as a placeholder epoch ID (40 zeros is a valid
    // 40-char hex OID string) and the workspace name as the workspace ID.
    let dummy_epoch_str = "0".repeat(40);
    let dummy_epoch = match EpochId::new(&dummy_epoch_str) {
        Ok(e) => e,
        Err(e) => {
            return ReconstructionResult::ParseFailure(format!(
                "internal: could not construct dummy epoch ID: {e}"
            ));
        }
    };
    let dummy_ws_id = match WorkspaceId::new(workspace) {
        Ok(w) => w,
        Err(e) => {
            return ReconstructionResult::ParseFailure(format!(
                "internal: could not construct workspace ID from '{workspace}': {e}"
            ));
        }
    };
    let dummy_ordering = || OrderingKey::new(dummy_epoch.clone(), dummy_ws_id.clone(), 0, 0);

    let mut tree = ConflictTree::new(dummy_epoch.clone());
    let mut file_id_counter: u128 = 1;

    for rel_path in placeholder_paths {
        let full_path = ws_path.join(rel_path);
        let content = match std::fs::read_to_string(&full_path) {
            Ok(c) => c,
            Err(e) => {
                return ReconstructionResult::ParseFailure(format!(
                    "could not read placeholder at {}: {e}",
                    rel_path.display()
                ));
            }
        };

        // Parse the first line to determine conflict kind.
        let first_line = content.lines().next().unwrap_or("");

        // bn-drk3: the structured-conflict and BINARY-CONFLICT headers are
        // comment-syntax-aware — the prefix depends on the conflicted
        // file's extension (see `header_prefix_for`). Detect which of the
        // known prefixes THIS file's header actually used so the
        // continuation-line parsing below strips the same one; legacy
        // workspaces (and any extension the map still sends to `#`) keep
        // working because `#` is always tried. `# add/add conflict at` and
        // `# modify/delete conflict at` are unaffected by bn-drk3 and stay
        // `#`-only.
        let structured_prefix = maw_core::merge::materialize::HEADER_PREFIXES
            .iter()
            .find(|p| first_line.starts_with(&format!("{p} structured conflict at ")))
            .copied();
        let is_add_add = first_line.starts_with("# add/add conflict at ");

        if let Some(prefix) = structured_prefix.or_else(|| is_add_add.then_some("#")) {
            // Text conflict or add/add: parse base blob and side blobs.
            let mut base_oid: Option<GitOid> = None;
            let mut sides: Vec<ConflictSide> = Vec::new();
            let base_blob_marker = format!("{prefix} base blob: ");
            let side_marker = format!("{prefix} side ");

            for line in content.lines() {
                if let Some(rest) = line.strip_prefix(base_blob_marker.as_str()) {
                    let oid_str = rest.trim();
                    match verify_oid_exists(oid_str, &repo, rel_path) {
                        Ok(oid) => base_oid = Some(oid),
                        Err(msg) => return ReconstructionResult::ParseFailure(msg),
                    }
                } else if let Some(rest) = line.strip_prefix(side_marker.as_str()) {
                    // Format: `<prefix> side <ws-name> blob: <oid>`
                    if let Some((ws_part, oid_part)) = rest.split_once(" blob: ") {
                        let ws_name = side_of_label(ws_part.trim()).to_owned();
                        let oid_str = oid_part.trim();
                        match verify_oid_exists(oid_str, &repo, rel_path) {
                            Ok(oid) => {
                                // bn-1mn0: thread base_content into each side so
                                // the per-hunk keep paths (--keep epoch / --keep <ws>
                                // / --keep both) in resolve_structured.rs can run a
                                // 3-way merge after reconstruction rather than
                                // silently degrading to whole-blob replace.
                                sides.push(ConflictSide::with_base(
                                    ws_name,
                                    oid,
                                    dummy_ordering(),
                                    base_oid.clone(),
                                ));
                            }
                            Err(msg) => return ReconstructionResult::ParseFailure(msg),
                        }
                    }
                    // Lines like `<prefix> side: <ws>  @  <oid>` are binary format — handled below.
                }
                // Stop reading past the blank separator line.
                if line.is_empty() {
                    break;
                }
            }

            if sides.len() < 2 {
                return ReconstructionResult::ParseFailure(format!(
                    "placeholder at {} has fewer than 2 parseable side OIDs \
                     (found {}). The header may have been truncated or corrupted.",
                    rel_path.display(),
                    sides.len()
                ));
            }

            let conflict = if is_add_add {
                Conflict::AddAdd {
                    path: rel_path.clone(),
                    sides,
                }
            } else {
                Conflict::Content {
                    path: rel_path.clone(),
                    file_id: FileId::new(file_id_counter),
                    base: base_oid,
                    sides,
                    atoms: vec![],
                }
            };
            tree.conflicts.insert(rel_path.clone(), conflict);
            file_id_counter += 1;
        } else if let Some(prefix) = maw_core::merge::materialize::HEADER_PREFIXES
            .iter()
            .find(|p| first_line.starts_with(&format!("{p} BINARY CONFLICT at ")))
        {
            // Binary conflict: parse `<prefix> side: <ws>  @  <oid>` lines.
            let mut sides: Vec<ConflictSide> = Vec::new();
            let side_marker = format!("{prefix} side: ");

            for line in content.lines() {
                if let Some(rest) = line.strip_prefix(side_marker.as_str()) {
                    // Format: `<prefix> side: <ws-name>  @  <oid>`
                    if let Some((ws_part, oid_part)) = rest.split_once("  @  ") {
                        let ws_name = side_of_label(ws_part.trim()).to_owned();
                        let oid_str = oid_part.trim();
                        match verify_oid_exists(oid_str, &repo, rel_path) {
                            Ok(oid) => {
                                sides.push(ConflictSide::new(ws_name, oid, dummy_ordering()));
                            }
                            Err(msg) => return ReconstructionResult::ParseFailure(msg),
                        }
                    }
                }
                if line.is_empty() {
                    break;
                }
            }

            if sides.len() < 2 {
                return ReconstructionResult::ParseFailure(format!(
                    "binary placeholder at {} has fewer than 2 parseable side OIDs \
                     (found {}). The header may have been truncated or corrupted.",
                    rel_path.display(),
                    sides.len()
                ));
            }

            tree.conflicts.insert(
                rel_path.clone(),
                Conflict::Content {
                    path: rel_path.clone(),
                    file_id: FileId::new(file_id_counter),
                    base: None,
                    sides,
                    atoms: vec![],
                },
            );
            file_id_counter += 1;
        } else if first_line.starts_with("# modify/delete conflict at ") {
            // Modify/delete: parse `# modifier: <name> @ <oid>` and
            // `# deleter:  <name> @ <oid>` lines.
            let mut modifier: Option<ConflictSide> = None;
            let mut deleter: Option<ConflictSide> = None;

            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("# modifier: ") {
                    if let Some((ws_part, oid_part)) = rest.split_once(" @ ") {
                        let ws_name = side_of_label(ws_part.trim()).to_owned();
                        let oid_str = oid_part.trim();
                        match verify_oid_exists(oid_str, &repo, rel_path) {
                            Ok(oid) => {
                                modifier = Some(ConflictSide::new(ws_name, oid, dummy_ordering()));
                            }
                            Err(msg) => return ReconstructionResult::ParseFailure(msg),
                        }
                    }
                } else if let Some(rest) = line.strip_prefix("# deleter:  ")
                    && let Some((ws_part, oid_part)) = rest.split_once(" @ ")
                {
                    let ws_name = side_of_label(ws_part.trim()).to_owned();
                    let oid_str = oid_part.trim();
                    match verify_oid_exists(oid_str, &repo, rel_path) {
                        Ok(oid) => {
                            deleter = Some(ConflictSide::new(ws_name, oid, dummy_ordering()));
                        }
                        Err(msg) => return ReconstructionResult::ParseFailure(msg),
                    }
                }
                if line.is_empty() {
                    break;
                }
            }

            let (Some(modifier), Some(deleter)) = (modifier, deleter) else {
                return ReconstructionResult::ParseFailure(format!(
                    "modify/delete placeholder at {} is missing modifier and/or \
                     deleter OID lines. The header may have been corrupted.",
                    rel_path.display()
                ));
            };

            let modified_content = modifier.content.clone();
            tree.conflicts.insert(
                rel_path.clone(),
                Conflict::ModifyDelete {
                    path: rel_path.clone(),
                    file_id: FileId::new(file_id_counter),
                    modifier,
                    deleter,
                    modified_content,
                    rename_hint: None, // legacy reconstruction path; no rename context available
                    df_hint: None,
                },
            );
            file_id_counter += 1;
        } else {
            return ReconstructionResult::ParseFailure(format!(
                "placeholder at {} has an unrecognized header: {:?}\n  \
                 (expected '<#|//|--> structured conflict at', \
                 '<#|//|--> BINARY CONFLICT at', '# add/add conflict at', \
                 or '# modify/delete conflict at')",
                rel_path.display(),
                first_line
            ));
        }
    }

    // Write the reconstructed sidecar.
    let sidecar_path = super::resolve_structured::structured_sidecar_path(root, workspace);
    if let Some(dir) = sidecar_path.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        return ReconstructionResult::ParseFailure(format!(
            "could not create sidecar directory {}: {e}",
            dir.display()
        ));
    }
    let json = match serde_json::to_string_pretty(&tree) {
        Ok(j) => j,
        Err(e) => {
            return ReconstructionResult::ParseFailure(format!(
                "could not serialize reconstructed conflict tree: {e}"
            ));
        }
    };
    if let Err(e) = std::fs::write(&sidecar_path, &json) {
        return ReconstructionResult::ParseFailure(format!(
            "could not write reconstructed sidecar to {}: {e}",
            sidecar_path.display()
        ));
    }

    ReconstructionResult::Ok(tree.conflicts.len())
}

/// Verify that `oid_str` is a valid hex OID that exists in the object store.
///
/// Returns the parsed `GitOid` on success, or an error message string on
/// failure (invalid hex format or object not found in the store).
fn verify_oid_exists(
    oid_str: &str,
    repo: &maw_git::GixRepo,
    rel_path: &Path,
) -> Result<maw_core::model::types::GitOid, String> {
    use maw_core::model::types::GitOid;
    use maw_git::GitRepo as _;

    let Ok(oid) = GitOid::new(oid_str) else {
        return Err(format!(
            "placeholder at {} contains an invalid OID: {:?}",
            rel_path.display(),
            oid_str
        ));
    };

    // Verify the OID exists in the object store by attempting to read it.
    let git_oid: maw_git::GitOid = match oid_str.parse() {
        Ok(o) => o,
        Err(_) => {
            return Err(format!(
                "placeholder at {} contains an unparseable OID: {:?}",
                rel_path.display(),
                oid_str
            ));
        }
    };
    if let Err(e) = repo.read_blob(git_oid) {
        return Err(format!(
            "placeholder at {} references OID {oid_str} that is not in the object store: {e}\n  \
             The blob may have been garbage-collected or the OID line may be corrupted.",
            rel_path.display()
        ));
    }

    Ok(oid)
}

// ---------------------------------------------------------------------------
// Parsed conflict block
// ---------------------------------------------------------------------------

/// One conflict block parsed from diff3 markers in a file.
#[derive(Debug, Clone)]
struct ConflictBlock {
    /// Left side label (from `<<<<<<<`), e.g. "bn-2sc3"
    left_name: String,
    /// Left side content
    left_content: String,
    /// Base content (from `|||||||`)
    base_content: String,
    /// Right side label (from `>>>>>>>`), e.g. "default"
    right_name: String,
    /// Right side content
    right_content: String,
}

/// A parsed file: interleaved context lines and conflict blocks.
#[derive(Debug)]
enum FileChunk {
    Context(String),
    Conflict(ConflictBlock),
}

// ---------------------------------------------------------------------------
// Keep spec parsing
// ---------------------------------------------------------------------------

/// Parsed `--keep` value.
enum KeepSpec {
    /// `--keep NAME` — resolve all to this side
    All(String),
    /// `--keep PATH=NAME` — resolve one file
    File(PathBuf, String),
    /// `--keep cf-N=NAME` — resolve one block
    Block(String, String),
}

fn parse_keep_specs(raw: &[String]) -> Result<Vec<KeepSpec>> {
    let mut specs = Vec::new();
    for s in raw {
        if let Some((left, right)) = s.split_once('=') {
            let left = left.trim();
            let right = right.trim();
            if right.is_empty() {
                bail!("Invalid --keep '{s}': empty side name after '='");
            }
            if left.starts_with("cf-") {
                specs.push(KeepSpec::Block(left.to_string(), right.to_string()));
            } else {
                specs.push(KeepSpec::File(PathBuf::from(left), right.to_string()));
            }
        } else {
            specs.push(KeepSpec::All(s.clone()));
        }
    }
    Ok(specs)
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "resolve command coordinates legacy and structured resolution paths"
)]
pub fn run(
    workspace: &str,
    paths: &[String],
    keep: &[String],
    accept_current: bool,
    list: bool,
    format: OutputFormat,
) -> Result<()> {
    let root = repo_root()?;
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(&root);
    let config = super::MawConfig::load_or_warn(&root);
    let ws_path = flavor.target_workspace_path(&root, workspace, config.default_workspace());
    // bn-k8848: in the consolidated layout the default workspace is the repo
    // root. It has no rebase conflicts, only kept paths.
    let is_root = ws_path == root;
    if !ws_path.exists() {
        bail!(
            "Workspace '{}' not found at {}\n  To fix: check workspace name with `maw ws list`",
            workspace,
            ws_path.display()
        );
    }

    // bn-k8848: kept dir<->file conflicts (a checkout kept the user's entry
    // in place of the merged one) are listed with their commands, and
    // `--accept-current -- <path>` on one accepts the user's entry: the
    // merged entry is no longer held back, so the workspace's real state
    // there (usually a deletion of the merged entry) is captured.
    if list {
        let kept = super::kept::print_section(&ws_path, workspace, format == OutputFormat::Json);
        if is_root {
            if kept == 0 || format == OutputFormat::Json {
                return list_conflicts_empty(workspace, format);
            }
            return Ok(());
        }
    }
    let remaining: Vec<String>;
    let paths: &[String] = if accept_current && keep.is_empty() && !paths.is_empty() {
        let kept = super::kept::current(&ws_path)?;
        // A path can also be a conflict of `ws advance` (bn-k02to): then it
        // goes on to be accepted there too.
        let advance = super::advance_conflicts::read(&ws_path)?
            .map(|r| r.paths())
            .unwrap_or_default();
        let is_kept = |p: &str| kept.iter().any(|c| c.path == Path::new(p));
        let kept_paths: Vec<&String> = paths.iter().filter(|p| is_kept(p)).collect();
        let rest: Vec<&String> = paths
            .iter()
            .filter(|p| !is_kept(p) || advance.iter().any(|a| a.starts_with(p.as_str())))
            .collect();
        if !kept_paths.is_empty() {
            let repo = maw_git::GixRepo::open(&ws_path)
                .map_err(|e| anyhow::anyhow!("cannot open workspace '{workspace}': {e}"))?;
            let as_paths: Vec<PathBuf> = kept_paths.iter().map(PathBuf::from).collect();
            let forgotten = repo
                .forget_kept_paths(&as_paths)
                .map_err(|e| anyhow::anyhow!("cannot accept the kept path(s): {e}"))?;
            for p in &forgotten {
                println!(
                    "Accepted your entry at '{}' in '{workspace}': the merged version is no \
                     longer held back; the next merge of '{workspace}' carries your entry \
                     there (deleting the merged version).",
                    p.display()
                );
            }
        }
        if rest.is_empty() {
            return Ok(());
        }
        remaining = rest.into_iter().cloned().collect();
        &remaining
    } else {
        paths
    };
    if is_root {
        bail!(
            "'{workspace}' is the main checkout: only its kept paths can be resolved here, with \
             --accept-current -- <path>.\n  \
             See them: maw ws resolve {workspace} --list\n  \
             Edit conflict markers in {} by hand.",
            ws_path.display()
        );
    }

    // bn-8zqz: verify recorded conflict metadata against reality before
    // consuming it. A sidecar whose every conflict was manually resolved and
    // committed is stale — the shared helper clears it here, so this command
    // immediately agrees with `maw ws merge --check` and `maw ws conflicts`
    // (no follow-up `maw ws sync` required). The helper also reports
    // tool-authored placeholder blobs in HEAD (bn-28d1) so a deleted sidecar
    // can't make `--list` claim "clean" while the merge gate refuses.
    let effective = super::conflict_state::effective_conflict_state(&root, workspace, &ws_path)
        .unwrap_or_default();
    if effective.cleared_stale_sidecar {
        if format == OutputFormat::Json {
            eprintln!("{}", super::conflict_state::STALE_CLEAR_NOTICE);
        } else {
            println!("{}", super::conflict_state::STALE_CLEAR_NOTICE);
        }
    }

    if !accept_current
        && let Some(message) = super::conflict_state::unfinished_sync(&root, workspace, &ws_path)
    {
        bail!("{message}");
    }

    // bn-k02to: conflicts of `ws advance` without markers. There is no side
    // to pick from the file, only what is on disk to accept.
    let accepted_rest;
    let mut paths = paths;
    if accept_current {
        if paths.is_empty() && !effective.advance_paths.is_empty() {
            bail!("{}", advance_conflicts_message(workspace, &ws_path)?);
        }
        if super::advance_conflicts::read(&ws_path)?.is_some() {
            accepted_rest = super::advance_conflicts::accept(&ws_path, workspace, paths)?;
            if accepted_rest.is_empty() {
                return Ok(());
            }
            paths = &accepted_rest;
        }
    }
    let advance_record = super::advance_conflicts::read(&ws_path)?;
    let advance_count = advance_record.as_ref().map_or(0, |r| r.conflicts.len());

    // bn-3rah: prefer the structured sidecar when present. Falls back to the
    // legacy marker-scan below only when the sidecar file does not exist.
    // This keeps pre-gjm8 workspaces working unchanged.
    //
    // bn-24tl: if the sidecar file *does* exist but is unparseable JSON, do
    // NOT silently fall through to the legacy marker-scan stripper — that
    // path was designed for real diff3 markers and leaves half-stripped
    // placeholder garbage on disk. Emit a clear error instead so the user
    // knows to regenerate the sidecar (e.g. by re-running `maw ws sync
    // --rebase <ws>`).
    let sidecar_path = super::resolve_structured::structured_sidecar_path(&root, workspace);
    if sidecar_path.exists() {
        match super::resolve_structured::read_conflict_tree_sidecar(&root, workspace) {
            Some(tree) => {
                if let Some(record) = &advance_record {
                    // stderr: `--list --format json` prints one document.
                    eprint!(
                        "{}",
                        super::advance_conflicts::instructions(workspace, record)
                    );
                }
                return super::resolve_structured::run_structured_with_state(
                    &root,
                    workspace,
                    &ws_path,
                    paths,
                    keep,
                    accept_current,
                    list,
                    format,
                    tree,
                    &effective.placeholder_paths,
                )
                .map(|_| ());
            }
            None => {
                bail!(
                    "Structured conflict sidecar at {} exists but is unreadable or \
                     malformed JSON.\n  \
                     The legacy marker-scan fallback cannot safely resolve files \
                     rendered by the structured engine, so it has been suppressed \
                     to avoid leaving half-stripped placeholder markers on disk.\n  \
                     To fix: regenerate the sidecar by re-running\n    \
                         maw ws sync {workspace}\n  \
                     or remove the sidecar manually (files will then be treated \
                     as legacy marker conflicts):\n    \
                         rm {}",
                    sidecar_path.display(),
                    sidecar_path.display(),
                );
            }
        }
    }

    // bn-16x2 / bn-lm3i: with no structured sidecar present, a workspace is
    // legitimately conflicted in EITHER of two ways:
    //
    //   1. a legacy rebase-conflicts sidecar recorded a conflict
    //      (`recorded_conflict_count > 0`) — the signal the merge gate uses; or
    //   2. an operation INTRODUCED conflict markers into the WORKING COPY with
    //      no sidecar — the dirty-default merge-overlap case. `maw ws merge`
    //      can leave `<<<<<<<` markers as uncommitted edits in the default
    //      workspace; `maw ws resolve default --keep <path>=both` must clear
    //      them even though nothing wrote a sidecar.
    //
    // bn-16x2's caution still holds: a file whose marker literals are COMMITTED
    // (clean working tree — docs, tutorials, this file's own fixtures) must NOT
    // be flagged. `find_genuine_working_copy_conflicts` keys off the
    // diff-vs-base scan (operation-introduced markers only) and additionally
    // gates on the file being dirty-vs-HEAD, so committed fixtures never trip
    // it. Only bail when BOTH signals are empty — then `--list` still agrees
    // with `merge --check`.
    let recorded = recorded_conflict_count(&root, workspace);
    let working_copy_conflicts = if recorded == 0 {
        find_genuine_working_copy_conflicts(&ws_path)?
    } else {
        Vec::new()
    };
    if recorded == 0 && working_copy_conflicts.is_empty() {
        // bn-8zqz: no sidecar and no genuine working-copy markers, but the
        // HEAD tree may still carry tool-authored placeholder blobs whose
        // sidecar was deleted (the bn-28d1 tamper case). The merge gate
        // refuses those, so `--list` must surface them rather than claim
        // "no conflicts" — the readers have to agree.
        if !effective.placeholder_paths.is_empty() {
            // bn-39i8: attempt to reconstruct the missing sidecar from the
            // placeholder blob headers before falling back to the refusal
            // guidance. Since bn-36zz, every placeholder embeds the blob OIDs
            // needed to rebuild a valid ConflictTree entry — verify those OIDs
            // exist in the object store and write the sidecar so the normal
            // structured-resolve path can take over.
            match try_reconstruct_sidecar_from_placeholders(
                &root,
                workspace,
                &ws_path,
                &effective.placeholder_paths,
            ) {
                ReconstructionResult::Ok(n) => {
                    // Sidecar written — tell the user and re-enter via the
                    // structured path so `--list` / `--keep` work immediately.
                    if format != OutputFormat::Json {
                        println!(
                            "Reconstructed conflict metadata for {n} file(s) from \
                             placeholder headers."
                        );
                    }
                    // Re-read the sidecar we just wrote and dispatch into the
                    // structured resolver.
                    if let Some(tree) =
                        super::resolve_structured::read_conflict_tree_sidecar(&root, workspace)
                    {
                        return super::resolve_structured::run_structured_with_state(
                            &root,
                            workspace,
                            &ws_path,
                            paths,
                            keep,
                            accept_current,
                            list,
                            format,
                            tree,
                            &effective.placeholder_paths,
                        )
                        .map(|_| ());
                    }
                    // If the re-read fails (shouldn't happen), fall through to
                    // the list/bail below as a safety net.
                }
                ReconstructionResult::ParseFailure(reason) => {
                    if accept_current {
                        return super::resolve_structured::run_accept_current_placeholders(
                            &root,
                            workspace,
                            &ws_path,
                            paths,
                            format,
                            &effective.placeholder_paths,
                        )
                        .map(|_| ());
                    }
                    // Header parsing failed — emit the graceful refusal with
                    // corrected guidance (no deprecated --rebase, no sync
                    // suggestion that can't regenerate the sidecar).
                    if list {
                        return list_placeholder_conflicts(
                            workspace,
                            &effective.placeholder_paths,
                            format,
                            Some(&reason),
                        );
                    }
                    let file_list = effective
                        .placeholder_paths
                        .iter()
                        .map(|p| format!("  - {}", p.display()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    bail!(
                        "Workspace '{workspace}' has {} file(s) whose HEAD blob is a \
                         tool-authored conflict placeholder, but the conflict metadata \
                         sidecar is missing and could not be reconstructed:\n{file_list}\n  \
                         Reconstruction failed: {reason}\n  \
                         `maw ws merge` will refuse this workspace.\n  \
                         To fix: run `maw ws resolve {workspace} --list` to attempt \
                         reconstruction, or restore each file's real content and commit.",
                        effective.placeholder_paths.len()
                    );
                }
            }
        }
        if list && advance_count == 0 {
            return list_conflicts_empty(workspace, format);
        }
        if !list && advance_count > 0 {
            bail!("{}", advance_conflicts_message(workspace, &ws_path)?);
        }
        if !list {
            bail!(
                "Workspace '{workspace}' has no recorded rebase conflicts to resolve.\n  \
                 (`maw ws merge {workspace} --check` agrees it is ready to merge.)\n  \
                 If you expected conflicts, run `maw ws sync {workspace}` first."
            );
        }
    }

    if list {
        return list_conflicts(&ws_path, workspace, paths, format, advance_record.as_ref());
    }

    if accept_current {
        bail!(
            "Workspace '{workspace}' has no structured conflict metadata to accept.\n  \
             Check: maw ws resolve {workspace} --list"
        );
    }

    if keep.is_empty() {
        bail!(
            "Must specify --keep or --list.\n\
             \n  Examples:\n\
             \n    maw ws resolve {workspace} --keep <workspace-name>       # resolve all\n\
             \n    maw ws resolve {workspace} --keep {}                   # keep main's side\n\
             \n    maw ws resolve {workspace} --keep both                   # keep all sides concatenated\n\
             \n    maw ws resolve {workspace} --keep src/main.rs=<name>     # resolve one file\n\
             \n    maw ws resolve {workspace} --list                        # list conflicts",
            main_side(workspace)
        );
    }

    let specs = parse_keep_specs(keep)?;

    // Classify: do we have an All spec, file-level specs, or block-level specs?
    let mut all_side: Option<&str> = None;
    let mut file_sides: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut block_sides: BTreeMap<String, String> = BTreeMap::new();

    for spec in &specs {
        match spec {
            KeepSpec::All(name) => {
                if all_side.is_some() {
                    bail!("Multiple blanket --keep flags. Use one, or use PATH=NAME for per-file.");
                }
                all_side = Some(name);
            }
            KeepSpec::File(path, name) => {
                file_sides.insert(path.clone(), name.clone());
            }
            KeepSpec::Block(id, name) => {
                block_sides.insert(id.clone(), name.clone());
            }
        }
    }

    // Find files to process
    let target_files: Vec<PathBuf> =
        if !file_sides.is_empty() && all_side.is_none() && block_sides.is_empty() {
            // Only file-level specs: process just those files
            file_sides.keys().cloned().collect()
        } else if !block_sides.is_empty() && all_side.is_none() && file_sides.is_empty() {
            // Block-level specs only: need a file context. Use paths arg or find all.
            if paths.is_empty() {
                find_conflicted_files(&ws_path)?
            } else {
                paths.iter().map(PathBuf::from).collect()
            }
        } else {
            // All or mixed: process all conflicted files
            find_conflicted_files(&ws_path)?
        };

    if target_files.is_empty() {
        if format == OutputFormat::Json {
            println!(
                r#"{{"status":"clean","workspace":"{workspace}","message":"No conflicted files found."}}"#
            );
        } else {
            println!("No conflicted files found in '{workspace}'.");
        }
        return Ok(());
    }

    let mut resolved_count = 0;
    let mut partially_resolved = Vec::new();
    let mut skipped = Vec::new();

    for rel_path in &target_files {
        let full_path = ws_path.join(rel_path);
        if !full_path.is_file() {
            skipped.push((rel_path.clone(), "file not found".to_string()));
            continue;
        }

        let content = std::fs::read_to_string(&full_path)
            .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", rel_path.display()))?;

        if !content.contains("<<<<<<<") {
            skipped.push((rel_path.clone(), "no conflict markers".to_string()));
            continue;
        }

        // Determine resolution for this file
        let file_side = file_sides
            .get(rel_path)
            .map(std::string::String::as_str)
            .or(all_side);

        let chunks = parse_file_conflicts(&content);
        let total_blocks = chunks
            .iter()
            .filter(|c| matches!(c, FileChunk::Conflict(_)))
            .count();

        match resolve_chunks(&chunks, file_side, &block_sides) {
            Ok(resolved) => {
                std::fs::write(&full_path, resolved.as_bytes())?;

                // Count blocks that were NOT resolved (re-emitted as markers).
                // This catches the bn-2wnt case: --keep with per-block flags
                // can leave some blocks as markers even though resolve_chunks
                // returns Ok.
                let remaining_markers = resolved
                    .lines()
                    .filter(|l| l.starts_with("<<<<<<<"))
                    .count();

                if remaining_markers == 0 {
                    resolved_count += 1;
                    if format != OutputFormat::Json {
                        println!("  resolved: {}", rel_path.display());
                    }
                } else {
                    let done = total_blocks.saturating_sub(remaining_markers);
                    partially_resolved.push((rel_path.clone(), done, remaining_markers));
                    if format != OutputFormat::Json {
                        println!(
                            "  partial:  {} ({} of {} blocks resolved, {} still marked)",
                            rel_path.display(),
                            done,
                            total_blocks,
                            remaining_markers
                        );
                    }
                }
            }
            Err(e) => {
                skipped.push((rel_path.clone(), e.to_string()));
            }
        }
    }

    // After resolving, check if all conflicts are gone and update metadata.
    let remaining_conflicts = find_conflicted_files(&ws_path)?;
    let conflicts_cleared = remaining_conflicts.is_empty() && resolved_count > 0;

    if conflicts_cleared {
        // Clean up rebase conflict metadata file.
        let _ = super::sync::delete_rebase_conflicts(&root, workspace);
    }

    if format == OutputFormat::Json {
        let skipped_json: Vec<String> = skipped
            .iter()
            .map(|(p, r)| format!(r#"{{"path":"{}","reason":"{}"}}"#, p.display(), r))
            .collect();
        let partial_json: Vec<String> = partially_resolved
            .iter()
            .map(|(p, done, remaining)| {
                format!(
                    r#"{{"path":"{}","blocks_resolved":{done},"blocks_remaining":{remaining}}}"#,
                    p.display()
                )
            })
            .collect();
        println!(
            r#"{{"status":"ok","workspace":"{workspace}","resolved":{resolved_count},"partially_resolved":[{}],"conflicts_remaining":{},"skipped":[{}]}}"#,
            partial_json.join(","),
            remaining_conflicts.len() + advance_count,
            skipped_json.join(",")
        );
    } else {
        if resolved_count > 0 {
            println!("\n{resolved_count} file(s) resolved.");
        }
        if !partially_resolved.is_empty() {
            println!(
                "\n{} file(s) partially resolved (some blocks still have markers):",
                partially_resolved.len()
            );
            for (path, done, remaining) in &partially_resolved {
                println!(
                    "  {} — resolved {done} block(s), {remaining} still marked",
                    path.display()
                );
            }
            println!(
                "\n  To finish: re-run `maw ws resolve {workspace} --keep ...` for the remaining blocks,"
            );
            println!("  or edit the files directly and commit.");
        }
        if !skipped.is_empty() {
            eprintln!();
            for (path, reason) in &skipped {
                eprintln!("  skipped: {} — {reason}", path.display());
            }
        }
        if resolved_count == 0 && skipped.is_empty() && partially_resolved.is_empty() {
            println!("Nothing to resolve.");
        }
        if let Some(record) = &advance_record {
            println!("Still to resolve, without conflict markers:");
            print!(
                "{}",
                super::advance_conflicts::instructions(workspace, record)
            );
        } else if conflicts_cleared {
            println!("All conflict markers resolved.");
            println!(
                "IMPORTANT: conflict resolution does not verify the build or tests.\n  \
                 Next: run the project's checks in workspace '{workspace}'.\n  \
                 Then: maw ws merge {workspace} --into default --check"
            );
        } else if !remaining_conflicts.is_empty() {
            println!(
                "{} file(s) still have conflict markers.",
                remaining_conflicts.len()
            );
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// List conflicts
// ---------------------------------------------------------------------------

/// Render a `--list` result for tool-authored placeholder blobs in HEAD whose
/// sidecar could not be reconstructed (bn-28d1 / bn-8zqz / bn-39i8).
///
/// `parse_failure` carries the reason reconstruction failed, if any.
/// Same output shape as [`list_conflicts`] so agents can parse it uniformly.
fn list_placeholder_conflicts(
    workspace: &str,
    placeholder_paths: &[PathBuf],
    format: OutputFormat,
    parse_failure: Option<&str>,
) -> Result<()> {
    if format == OutputFormat::Json {
        let reason_field = parse_failure.map_or_else(String::new, |r| {
            format!(
                r#","reconstruction_failed":"{}""#,
                r.replace('"', "\\\"").replace('\n', "\\n")
            )
        });
        let files: Vec<String> = placeholder_paths
            .iter()
            .map(|p| {
                format!(
                    r#"{{"path":"{}","block_count":0,"blocks":[]}}"#,
                    p.display()
                )
            })
            .collect();
        println!(
            r#"{{"workspace":"{workspace}","conflict_count":{},"files":[{}]{reason_field}}}"#,
            placeholder_paths.len(),
            files.join(",")
        );
        return Ok(());
    }
    println!(
        "{} conflicted file(s) in '{workspace}' (tool-authored placeholder blobs in HEAD; \
         conflict metadata sidecar is missing and could not be reconstructed):",
        placeholder_paths.len()
    );
    for p in placeholder_paths {
        println!("  {}", p.display());
    }
    println!();
    if let Some(reason) = parse_failure {
        println!("Reconstruction failed: {reason}");
        println!();
    }
    println!("`maw ws merge` will refuse this workspace.");
    println!("To fix: restore each file's real content and commit.");
    Ok(())
}

/// Why `--keep` cannot settle the workspace's advance conflicts, and what can.
fn advance_conflicts_message(workspace: &str, ws_path: &Path) -> Result<String> {
    let record = super::advance_conflicts::read(ws_path)?
        .ok_or_else(|| anyhow::anyhow!("the advance conflicts were just resolved; retry"))?;
    Ok(format!(
        "Workspace '{workspace}' has {} conflict(s) without conflict markers; name the paths to accept:\n{}",
        record.conflicts.len(),
        super::advance_conflicts::instructions(workspace, &record).trim_end()
    ))
}

/// Render an empty `--list` result (no recorded conflicts) in the same shape
/// as [`list_conflicts`] for both text and JSON. bn-16x2.
fn list_conflicts_empty(workspace: &str, format: OutputFormat) -> Result<()> {
    if format == OutputFormat::Json {
        println!(r#"{{"workspace":"{workspace}","conflict_count":0,"files":[]}}"#);
    } else {
        println!("No conflicted files in '{workspace}'.");
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "conflict listing renders legacy chunks and structured metadata together"
)]
fn list_conflicts(
    ws_path: &Path,
    workspace: &str,
    filter_paths: &[String],
    format: OutputFormat,
    advance_record: Option<&super::advance_conflicts::AdvanceConflictRecord>,
) -> Result<()> {
    let all_files = find_conflicted_files(ws_path)?;

    // If specific paths given, list blocks for those files only
    let files: Vec<PathBuf> = if filter_paths.is_empty() {
        all_files
    } else {
        let filter_set: std::collections::HashSet<PathBuf> =
            filter_paths.iter().map(PathBuf::from).collect();
        all_files
            .into_iter()
            .filter(|f| filter_set.contains(f))
            .collect()
    };

    if format == OutputFormat::Json {
        let mut file_entries = Vec::new();
        for f in &files {
            let full = ws_path.join(f);
            let blocks = std::fs::read_to_string(&full).map_or_else(
                |_| vec![],
                |content| {
                    let chunks = parse_file_conflicts(&content);
                    collect_block_info(&chunks)
                },
            );
            let blocks_json: Vec<String> = blocks
                .iter()
                .map(|b| {
                    format!(
                        r#"{{"id":"{}","left":"{}","right":"{}","preview":"{}"}}"#,
                        b.id,
                        b.left_name,
                        b.right_name,
                        b.preview.replace('"', "\\\"").replace('\n', "\\n"),
                    )
                })
                .collect();
            file_entries.push(format!(
                r#"{{"path":"{}","block_count":{},"blocks":[{}]}}"#,
                f.display(),
                blocks.len(),
                blocks_json.join(",")
            ));
        }
        for c in advance_record.iter().flat_map(|r| &r.conflicts) {
            file_entries.push(
                serde_json::json!({
                    "path": c.path,
                    "block_count": 0,
                    "blocks": [],
                    "conflict_type": c.conflict_type,
                })
                .to_string(),
            );
        }
        println!(
            r#"{{"workspace":"{workspace}","conflict_count":{},"files":[{}]}}"#,
            file_entries.len(),
            file_entries.join(",")
        );
        return Ok(());
    }

    if let Some(record) = advance_record {
        println!(
            "{} conflict(s) without conflict markers in '{workspace}':",
            record.conflicts.len()
        );
        print!(
            "{}",
            super::advance_conflicts::instructions(workspace, record)
        );
        if files.is_empty() {
            return Ok(());
        }
        println!();
    }
    if files.is_empty() {
        println!("No conflicted files in '{workspace}'.");
        return Ok(());
    }

    let show_blocks = !filter_paths.is_empty();

    if show_blocks {
        // Detailed per-block listing for specific files
        for f in &files {
            let full = ws_path.join(f);
            let content = std::fs::read_to_string(&full)?;
            let chunks = parse_file_conflicts(&content);
            let blocks = collect_block_info(&chunks);

            println!("{}  ({} conflict block(s))", f.display(), blocks.len());
            for b in &blocks {
                println!("  {} — {} vs {}", b.id, b.left_name, b.right_name);
                // Show a preview (first line of each side)
                let left_preview = b.left_preview.lines().next().unwrap_or("(empty)");
                let right_preview = b.right_preview.lines().next().unwrap_or("(empty)");
                println!("    {}: {}", b.left_name, truncate(left_preview, 60));
                println!("    {}: {}", b.right_name, truncate(right_preview, 60));
            }
        }
    } else {
        // Summary listing
        println!("{} conflicted file(s) in '{workspace}':", files.len());
        for f in &files {
            let full = ws_path.join(f);
            let block_count = std::fs::read_to_string(&full).map_or(0, |content| {
                let chunks = parse_file_conflicts(&content);
                chunks
                    .iter()
                    .filter(|c| matches!(c, FileChunk::Conflict(_)))
                    .count()
            });
            if block_count > 1 {
                println!("  {} ({block_count} blocks)", f.display());
            } else {
                println!("  {}", f.display());
            }
        }

        // Extract side names for helpful output
        if let Some(first) = files.first() {
            let full = ws_path.join(first);
            if let Ok(content) = std::fs::read_to_string(&full) {
                let names = extract_side_names(&content);
                if let Some((left, right)) = names {
                    let (left, version) = if left == EPOCH_SIDE {
                        (main_side(workspace), "main's version")
                    } else {
                        (left.as_str(), "merged version")
                    };
                    println!();
                    println!("To resolve:");
                    println!("  maw ws resolve {workspace} --keep {left}    # keep {version}");
                    println!("  maw ws resolve {workspace} --keep {right}    # keep local edits");
                    println!(
                        "  maw ws resolve {workspace} --keep both    # keep both (concatenated)"
                    );
                }
            }
        }
    }

    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max.saturating_sub(3)])
    }
}

struct BlockInfo {
    id: String,
    left_name: String,
    right_name: String,
    preview: String,
    left_preview: String,
    right_preview: String,
}

fn collect_block_info(chunks: &[FileChunk]) -> Vec<BlockInfo> {
    let mut blocks = Vec::new();
    let mut idx = 0;
    for chunk in chunks {
        if let FileChunk::Conflict(block) = chunk {
            let preview = format!("{} vs {}", block.left_name, block.right_name);
            blocks.push(BlockInfo {
                id: format!("cf-{idx}"),
                left_name: block.left_name.clone(),
                right_name: block.right_name.clone(),
                preview,
                left_preview: block.left_content.clone(),
                right_preview: block.right_content.clone(),
            });
            idx += 1;
        }
    }
    blocks
}

// ---------------------------------------------------------------------------
// Recorded-conflict signal (sidecar-driven — the source of truth)
// ---------------------------------------------------------------------------

/// Number of conflicts a *rebase actually recorded* for `ws_name`, read from
/// the structured/legacy conflict sidecars — the SAME signal the merge gate
/// (`assert_sources_clean_for_merge`) uses to decide "ready to merge".
///
/// bn-16x2: `ws list`, `ws status`, `lifecycle:conflicted`, and
/// `ws resolve --list` previously derived "conflicted" by scanning
/// tracked-file *content* for `<<<<<<<` marker lines via
/// [`find_conflicted_files`]. That false-positives on legitimate content
/// (merge-tool source, git tutorials, diff docs, conflict test fixtures) and
/// — critically — DISAGREED with `maw ws merge --check`, which never scans
/// content. A workspace is conflicted iff a rebase recorded a structured
/// conflict for it (sidecar present and non-empty), NOT merely because a
/// committed file contains marker-like text.
///
/// Priority mirrors the gate exactly:
///   1. structured sidecar (`conflict-tree.json`) → `tree.conflicts.len()`
///   2. legacy sidecar (`rebase-conflicts.json`) → `conflicts.len()`
///   3. neither present → 0 (no recorded conflict)
#[must_use]
pub fn recorded_conflict_count(root: &Path, ws_name: &str) -> u32 {
    if let Some(tree) = super::resolve_structured::read_conflict_tree_sidecar(root, ws_name) {
        return u32::try_from(tree.conflicts.len()).unwrap_or(u32::MAX);
    }
    if let Some(legacy) = super::sync::read_rebase_conflicts(root, ws_name) {
        return u32::try_from(legacy.conflicts.len()).unwrap_or(u32::MAX);
    }
    0
}

// ---------------------------------------------------------------------------
// Find conflicted files (scan for conflict markers)
// ---------------------------------------------------------------------------

pub fn find_conflicted_files(ws_path: &Path) -> Result<Vec<PathBuf>> {
    find_conflicted_files_filtered(ws_path, None)
}

/// Find conflict markers that an OPERATION introduced into the WORKING COPY
/// and that are still UNCOMMITTED (dirty vs HEAD) — the no-sidecar
/// dirty-default merge-overlap case (bn-lm3i).
///
/// This is the fallback signal used by [`run`] when no conflict sidecar
/// exists. It must restore the genuine dirty-default path that bn-16x2 broke
/// WITHOUT reintroducing the committed-marker-literal false positive:
///
/// * The diff-based scan in [`find_conflicted_files`] already returns only
///   files where a `<<<<<<<` line is NEW relative to the workspace base, so a
///   file whose marker literals predate the workspace (committed fixtures,
///   tutorials, docs) is not returned at all.
/// * As a belt-and-suspenders guard against the FULL-CONTENT-WALK fallback in
///   [`find_conflicted_files_filtered`] (taken only when the base ref can't be
///   resolved, which would otherwise flag committed fixtures), we additionally
///   intersect with the set of files that are DIRTY vs HEAD. Committed marker
///   literals are clean and thus excluded; dirty-default markers are
///   uncommitted and thus retained.
fn find_genuine_working_copy_conflicts(ws_path: &Path) -> Result<Vec<PathBuf>> {
    let candidates = find_conflicted_files(ws_path)?;
    if candidates.is_empty() {
        return Ok(candidates);
    }

    // Files that differ from HEAD (uncommitted edits / untracked additions).
    // If we can't compute the dirty set, fall back to the diff-based
    // candidates unchanged — the diff scan is already operation-scoped and the
    // common dirty-default path resolves a base ref, so this is rare.
    let Some(dirty) = dirty_paths_vs_head(ws_path) else {
        return Ok(candidates);
    };

    Ok(candidates
        .into_iter()
        .filter(|p| dirty.contains(p))
        .collect())
}

/// Set of paths in `ws_path` that differ from HEAD (modified/added/untracked),
/// i.e. uncommitted working-copy changes. Returns `None` if the repo can't be
/// opened or status can't be computed.
pub(super) fn dirty_paths_vs_head(ws_path: &Path) -> Option<std::collections::BTreeSet<PathBuf>> {
    let repo = maw_git::GixRepo::open(ws_path).ok()?;
    let mut dirty: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();

    // HEAD→worktree: catches files whose committed content differs from the
    // working copy (the dirty-default merge-overlap writes markers here).
    // Must use status_head_to_worktree, not plain status() (bn-pfh7).
    let entries = repo.status_head_to_worktree().ok()?;
    for e in entries {
        dirty.insert(PathBuf::from(e.path));
    }
    // Untracked files have no HEAD entry but are still uncommitted.
    if let Ok(untracked) = repo.list_untracked() {
        for p in untracked {
            if !p.is_empty() {
                dirty.insert(PathBuf::from(p));
            }
        }
    }
    Some(dirty)
}

/// Like [`find_conflicted_files`], but with an optional structured-sidecar
/// filter (bn-3oau).
///
/// When `sidecar_paths` is `Some(set)`, only files whose path is in that set
/// are considered conflicted even if they contain `<<<<<<<` lines that look
/// new. This suppresses false positives on documentation / tutorial /
/// fixture files that legitimately contain marker literals — if the
/// structured conflict sidecar doesn't list them as conflicted, they aren't.
///
/// When `sidecar_paths` is `None` (no sidecar present — pre-gjm8 repos or
/// non-rebase merges), the raw diff-scan result is returned. This preserves
/// legacy behavior.
pub fn find_conflicted_files_filtered(
    ws_path: &Path,
    sidecar_paths: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Result<Vec<PathBuf>> {
    // We're looking for conflict markers that a rebase (or similar op)
    // INTRODUCED to files in this workspace — not pre-existing marker
    // literals in source fixtures. The reliable signal is: the workspace
    // diff against its base contains added lines starting with `<<<<<<<`.
    //
    // A file like `crates/maw-cli/src/workspace/resolve.rs` that has raw
    // string fixtures containing `<<<<<<<` at column 0 is not a false
    // positive under this definition — the diff shows only the lines the
    // workspace actually added, and the fixtures predate the workspace.
    //
    // This evolved through bn-3h90:
    //   v0.58.3: reconcile cached counter against worktree scan
    //   v0.58.4: full-file scan (but 256KB limit → missed large files)
    //            fix was streaming scan (but false-positived on fixtures)
    //   v0.58.5: scan only modified files (but false-positived on files
    //            the workspace legitimately edited that still contained
    //            pre-existing fixtures — e.g. bn-19tb editing resolve.rs)
    //   v0.58.5 final: scan the DIFF for newly-added marker lines only
    //   bn-3oau: cross-check against the structured conflict sidecar when
    //   available, so that documentation / tutorial files that legitimately
    //   add `<<<<<<<` lines (merge-conflict tutorial, test fixtures, etc.)
    //   don't trip the merge-time marker gate.
    let mut results = if let Some(base) = resolve_workspace_base_ref(ws_path) {
        find_files_with_new_conflict_markers(ws_path, &base)
    } else {
        // Fallback: if we can't resolve the base, walk the worktree and do a
        // full-content scan. Noisier, but safe for the unknown-state case.
        let mut results = Vec::new();
        walk_for_conflicts(ws_path, ws_path, &mut results)?;
        results.sort();
        results.dedup();
        results
    };

    if let Some(allowed) = sidecar_paths {
        results.retain(|p| allowed.contains(p));
    }

    Ok(results)
}

/// Scan the diff between the workspace base and the current state (HEAD +
/// working tree) for added lines that look like conflict markers.
///
/// Returns the set of files where at least one `<<<<<<<` line is NEW in the
/// workspace. Files whose existing content contained marker literals (e.g.
/// test fixtures) are not flagged because those lines aren't in the diff.
fn find_files_with_new_conflict_markers(ws_path: &Path, base: &str) -> Vec<PathBuf> {
    use std::collections::BTreeSet;

    let mut files: BTreeSet<PathBuf> = BTreeSet::new();

    // Committed changes since base.
    run_diff_and_collect_marker_files(
        ws_path,
        &["diff", "-U0", "--no-color", &format!("{base}..HEAD")],
        &mut files,
    );
    // Uncommitted changes (staged + unstaged).
    run_diff_and_collect_marker_files(ws_path, &["diff", "-U0", "--no-color", "HEAD"], &mut files);
    // Untracked files: scan their full content, since there's no diff base.
    if let Ok(repo) = maw_git::GixRepo::open(ws_path)
        && let Ok(untracked) = repo.list_untracked()
    {
        for path in untracked {
            if path.is_empty() {
                continue;
            }
            let full = ws_path.join(&path);
            if full.is_file() && file_has_conflict_markers(&full) {
                files.insert(PathBuf::from(&path));
            }
        }
    }

    let mut vec: Vec<_> = files.into_iter().collect();
    vec.sort();
    vec
}

/// Run `git diff` with the given args and look for added lines that start
/// with `<<<<<<<`. Files with such lines get added to `out`.
///
/// Parses unified-diff output:
///   `diff --git a/<path> b/<path>` — starts a file block
///   `+++ b/<path>` — confirms the target path for the block
///   `+<<<<<<<` — an added marker line
///
/// Skips the `+++ b/<path>` header (3 pluses + space) so it isn't mistaken
/// for content. Marker pattern starts with `<`, so `+<<<<<<<` doesn't
/// collide with `+++ ` anyway, but we're explicit.
//
// TODO(gix): the gix `diff` surface produces tree-level change records but
// has no high-level unified-diff text generator (the equivalent of
// `git diff --unified=0`). Replacing this with a per-blob line-by-line
// "added lines starting with prefix" scan is feasible but a separate piece
// of work — see bn-5kad follow-ups. Keep the `git diff` invocation here for
// the conflict-marker gate until a unified-diff helper lands in maw-git.
fn run_diff_and_collect_marker_files(
    ws_path: &Path,
    args: &[&str],
    out: &mut std::collections::BTreeSet<PathBuf>,
) {
    use std::process::Command;

    let output = match Command::new("git")
        .arg("-c")
        .arg("core.quotePath=false")
        .args(args)
        .current_dir(ws_path)
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return,
    };

    let text = String::from_utf8_lossy(&output.stdout);
    let mut current_file: Option<PathBuf> = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            // `diff --git a/<path> b/<path>`
            if let Some(sep) = rest.find(" b/") {
                current_file = Some(PathBuf::from(&rest[..sep]));
            } else {
                current_file = None;
            }
            continue;
        }
        if line.starts_with("+++") || line.starts_with("---") {
            // File header lines — not content.
            continue;
        }
        if line.starts_with("+<<<<<<<")
            && let Some(ref path) = current_file
        {
            out.insert(path.clone());
        }
    }
}

/// Best-effort resolution of the workspace's base commit.
///
/// Order of preference:
/// 1. `refs/manifold/epoch/ws/<ws_name>` — the per-workspace creation epoch
/// 2. `refs/manifold/epoch/current` — the repo's current epoch
/// 3. The first commit on HEAD's history — fallback
fn resolve_workspace_base_ref(ws_path: &Path) -> Option<String> {
    let ws_name = ws_path.file_name()?.to_str()?;

    // The refs are those of the repository, whichever worktree asks (bn-21c4l:
    // two directories up is `.maw` in the consolidated layout, no repository).
    let repo = maw_git::GixRepo::open(ws_path).ok()?;

    for candidate in [
        format!("refs/manifold/epoch/ws/{ws_name}"),
        "refs/manifold/epoch/current".to_owned(),
    ] {
        if let Ok(Some(oid)) = repo.rev_parse_opt(&candidate) {
            return Some(oid.to_string());
        }
    }
    None
}

fn walk_for_conflicts(base: &Path, dir: &Path, results: &mut Vec<PathBuf>) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Skip hidden dirs, .git, common non-source dirs
        if name_str.starts_with('.') || name_str == "target" || name_str == "node_modules" {
            continue;
        }

        if path.is_dir() {
            walk_for_conflicts(base, &path, results)?;
        } else if path.is_file()
            && file_has_conflict_markers(&path)
            && let Ok(rel) = path.strip_prefix(base)
        {
            results.push(rel.to_path_buf());
        }
    }

    Ok(())
}

fn file_has_conflict_markers(path: &Path) -> bool {
    use std::io::{BufRead, BufReader};

    // Stream the file line-by-line so the whole file is scanned regardless
    // of size. Conflict markers are always at the start of a line, so a
    // line-prefix check is sufficient and efficient.
    //
    // Previously this read only the first 256KB, which silently missed
    // markers in large files like `tests/cve-registry/manifest.toml` with
    // thousands of entries (bn-3h90 follow-up).
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };

    // Upper-bound extremely large files so we don't hang on giant binaries
    // that can't realistically contain git conflict markers.
    if let Ok(meta) = file.metadata()
        && meta.len() > 256 * 1024 * 1024
    {
        tracing::debug!(
            "file_has_conflict_markers: skipping {} ({} bytes, over 256MB cap)",
            path.display(),
            meta.len()
        );
        return false;
    }

    let mut reader = BufReader::new(file);
    let mut line = Vec::with_capacity(256);
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false, // EOF or I/O error — best-effort false
            Ok(_) => {
                if line.starts_with(b"<<<<<<<") {
                    return true;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Parse file into chunks
// ---------------------------------------------------------------------------

/// Push a line into the appropriate content buffer based on parser state.
fn push_content_line(
    line: &str,
    in_right: bool,
    in_base: bool,
    right_content: &mut String,
    base_content: &mut String,
    left_content: &mut String,
) {
    let target = if in_right {
        right_content
    } else if in_base {
        base_content
    } else {
        left_content
    };
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(line);
}

fn parse_file_conflicts(content: &str) -> Vec<FileChunk> {
    let mut chunks = Vec::new();
    let mut context_text = String::new();
    let mut lines = content.lines();

    while let Some(line) = lines.next() {
        if line.starts_with("<<<<<<<") {
            // Flush context
            if !context_text.is_empty() {
                chunks.push(FileChunk::Context(std::mem::take(&mut context_text)));
            }

            let left_name = extract_name_from_marker(line);
            let mut left_content = String::new();
            let mut base_content = String::new();
            let mut right_content = String::new();
            let mut right_name = String::new();
            let mut in_base = false;
            let mut in_right = false;
            // Track nested conflict markers so that <<<<<<< / >>>>>>>
            // pairs inside the content (e.g. from previously unresolved
            // conflicts in stashed files) don't cause premature break.
            let mut nested_depth: usize = 0;

            for inner in lines.by_ref() {
                if inner.starts_with("<<<<<<<") {
                    // Nested conflict marker — track depth and treat as content.
                    nested_depth += 1;
                    push_content_line(
                        inner,
                        in_right,
                        in_base,
                        &mut right_content,
                        &mut base_content,
                        &mut left_content,
                    );
                } else if inner.starts_with(">>>>>>>") {
                    if nested_depth == 0 {
                        // This is our actual closing marker.
                        right_name = extract_name_from_marker(inner);
                        break;
                    }
                    // Closing a nested marker — treat as content.
                    nested_depth -= 1;
                    push_content_line(
                        inner,
                        in_right,
                        in_base,
                        &mut right_content,
                        &mut base_content,
                        &mut left_content,
                    );
                } else if nested_depth == 0 && inner.starts_with("|||||||") {
                    in_base = true;
                } else if nested_depth == 0 && inner.starts_with("=======") {
                    in_base = false;
                    in_right = true;
                } else if in_right {
                    if !right_content.is_empty() {
                        right_content.push('\n');
                    }
                    right_content.push_str(inner);
                } else if in_base {
                    if !base_content.is_empty() {
                        base_content.push('\n');
                    }
                    base_content.push_str(inner);
                } else {
                    if !left_content.is_empty() {
                        left_content.push('\n');
                    }
                    left_content.push_str(inner);
                }
            }

            chunks.push(FileChunk::Conflict(ConflictBlock {
                left_name,
                left_content,
                base_content,
                right_name,
                right_content,
            }));
        } else {
            if !context_text.is_empty() {
                context_text.push('\n');
            }
            context_text.push_str(line);
        }
    }

    // Flush trailing context
    if !context_text.is_empty() {
        chunks.push(FileChunk::Context(context_text));
    }

    chunks
}

// ---------------------------------------------------------------------------
// Resolve chunks
// ---------------------------------------------------------------------------

/// Resolve a parsed file's conflict blocks.
///
/// - `file_side`: if Some, resolve ALL blocks in this file to this side
/// - `block_sides`: per-block overrides keyed by "cf-N"
///
/// A block is resolved if it has an entry in `block_sides` or if `file_side`
/// is set. Unresolved blocks are left as conflict markers.
fn resolve_chunks(
    chunks: &[FileChunk],
    file_side: Option<&str>,
    block_sides: &BTreeMap<String, String>,
) -> Result<String> {
    let mut output = String::new();
    let mut block_idx = 0;
    let mut any_resolved = false;

    for (i, chunk) in chunks.iter().enumerate() {
        match chunk {
            FileChunk::Context(text) => {
                output.push_str(text);
                // Add newline between chunks (but not after the last one)
                if i + 1 < chunks.len() {
                    output.push('\n');
                }
            }
            FileChunk::Conflict(block) => {
                let block_id = format!("cf-{block_idx}");
                let side = block_sides
                    .get(&block_id)
                    .map(std::string::String::as_str)
                    .or(file_side);

                if let Some(side_name) = side {
                    // bn-34ixf: `main` is main's side, unless a workspace has that name.
                    let names = [&block.left_name, &block.right_name];
                    let is_main =
                        side_name == "main" && !names.iter().any(|name| name_matches("main", name));
                    let side_name = if is_main { "epoch" } else { side_name };
                    if side_name == "both" {
                        // Concatenate both sides (left then right)
                        output.push_str(&block.left_content);
                        output.push('\n');
                        output.push_str(&block.right_content);
                        output.push('\n');
                    } else {
                        let chosen = if name_matches(side_name, &block.left_name) {
                            &block.left_content
                        } else if name_matches(side_name, &block.right_name) {
                            &block.right_content
                        } else {
                            bail!(
                                "Side '{}' not found in conflict block {}.\n  \
                                 Available sides: '{}', '{}', 'both'\n  \
                                 To fix: use one of the side names shown above.",
                                side_name,
                                block_id,
                                block.left_name,
                                block.right_name
                            );
                        };
                        output.push_str(chosen);
                    }
                    output.push('\n');
                    any_resolved = true;
                } else {
                    // No resolution for this block — re-emit the markers
                    writeln!(&mut output, "<<<<<<< {}", block.left_name)
                        .expect("writing to string should not fail");
                    output.push_str(&block.left_content);
                    output.push('\n');
                    if !block.base_content.is_empty() {
                        output.push_str("||||||| base\n");
                        output.push_str(&block.base_content);
                        output.push('\n');
                    }
                    output.push_str("=======\n");
                    output.push_str(&block.right_content);
                    output.push('\n');
                    writeln!(&mut output, ">>>>>>> {}", block.right_name)
                        .expect("writing to string should not fail");
                }

                block_idx += 1;
            }
        }
    }

    if !any_resolved {
        bail!("No conflict blocks were resolved. Check --keep side names.");
    }

    // Ensure file ends with newline
    if !output.ends_with('\n') {
        output.push('\n');
    }

    Ok(output)
}

// ---------------------------------------------------------------------------
// Marker helpers
// ---------------------------------------------------------------------------

/// Extract the workspace name from a conflict marker line.
///
/// `<<<<<<< bn-2sc3 (merged workspace)` → `bn-2sc3`
/// `>>>>>>> default (local edits)` → `default`
/// `<<<<<<< bn-2sc3, bn-4xyz (merged workspaces)` → `bn-2sc3, bn-4xyz`
fn extract_name_from_marker(line: &str) -> String {
    let trimmed = line
        .trim_start_matches('<')
        .trim_start_matches('>')
        .trim_start_matches('|')
        .trim();
    // Main's side, not a workspace that is called main (bn-34ixf).
    let trimmed = side_of_label(trimmed);

    trimmed.find('(').map_or_else(
        || trimmed.to_string(),
        |paren_pos| trimmed[..paren_pos].trim().to_string(),
    )
}

/// Check if a `keep_name` matches a marker label.
///
/// For multi-workspace labels like "bn-2sc3, bn-4xyz", the `keep_name`
/// matches if it equals the full label OR any individual workspace in it.
fn name_matches(keep_name: &str, label: &str) -> bool {
    if keep_name == label {
        return true;
    }
    label.split(',').any(|part| part.trim() == keep_name)
}

/// Extract the two side names from the first conflict block in a file.
fn extract_side_names(content: &str) -> Option<(String, String)> {
    let mut left = None;
    let mut right = None;

    for line in content.lines() {
        if line.starts_with("<<<<<<<") && left.is_none() {
            left = Some(extract_name_from_marker(line));
        }
        if line.starts_with(">>>>>>>") && right.is_none() {
            right = Some(extract_name_from_marker(line));
        }
        if left.is_some() && right.is_some() {
            break;
        }
    }

    match (left, right) {
        (Some(l), Some(r)) => Some((l, r)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_name_simple() {
        assert_eq!(
            extract_name_from_marker("<<<<<<< bn-2sc3 (merged workspace)"),
            "bn-2sc3"
        );
        assert_eq!(
            extract_name_from_marker(">>>>>>> default (local edits)"),
            "default"
        );
    }

    #[test]
    fn extract_name_multi_workspace() {
        assert_eq!(
            extract_name_from_marker("<<<<<<< ws-a, ws-b (merged workspaces)"),
            "ws-a, ws-b"
        );
    }

    #[test]
    fn extract_name_no_parens() {
        assert_eq!(extract_name_from_marker("<<<<<<< alice"), "alice");
    }

    #[test]
    fn name_matches_exact() {
        assert!(name_matches("bn-2sc3", "bn-2sc3"));
        assert!(!name_matches("default", "bn-2sc3"));
    }

    #[test]
    fn name_matches_multi() {
        assert!(name_matches("ws-a", "ws-a, ws-b"));
        assert!(name_matches("ws-b", "ws-a, ws-b"));
        assert!(!name_matches("ws-c", "ws-a, ws-b"));
    }

    #[test]
    fn parse_keep_spec_all() {
        let specs = parse_keep_specs(&["bn-2sc3".into()]).expect("operation should succeed");
        assert_eq!(specs.len(), 1);
        assert!(matches!(&specs[0], KeepSpec::All(n) if n == "bn-2sc3"));
    }

    #[test]
    fn parse_keep_spec_file() {
        let specs =
            parse_keep_specs(&["src/main.rs=bn-2sc3".into()]).expect("operation should succeed");
        assert_eq!(specs.len(), 1);
        assert!(
            matches!(&specs[0], KeepSpec::File(p, n) if p == Path::new("src/main.rs") && n == "bn-2sc3")
        );
    }

    #[test]
    fn parse_keep_spec_block() {
        let specs = parse_keep_specs(&["cf-0=bn-2sc3".into()]).expect("operation should succeed");
        assert_eq!(specs.len(), 1);
        assert!(matches!(&specs[0], KeepSpec::Block(id, n) if id == "cf-0" && n == "bn-2sc3"));
    }

    #[test]
    fn parse_keep_spec_mixed() {
        let specs = parse_keep_specs(&["cf-0=ws-a".into(), "cf-1=default".into()])
            .expect("operation should succeed");
        assert_eq!(specs.len(), 2);
        assert!(matches!(&specs[0], KeepSpec::Block(id, _) if id == "cf-0"));
        assert!(matches!(&specs[1], KeepSpec::Block(id, _) if id == "cf-1"));
    }

    #[test]
    fn resolve_all_keeps_left() {
        let content = "\
before
<<<<<<< ws-a (merged workspace)
merge line
||||||| base
original line
=======
local line
>>>>>>> default (local edits)
after";
        let chunks = parse_file_conflicts(content);
        let result = resolve_chunks(&chunks, Some("ws-a"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(result.contains("merge line"));
        assert!(!result.contains("local line"));
        assert!(result.contains("before"));
        assert!(result.contains("after"));
    }

    #[test]
    fn resolve_all_keeps_right() {
        let content = "\
before
<<<<<<< ws-a (merged workspace)
merge line
||||||| base
original line
=======
local line
>>>>>>> default (local edits)
after";
        let chunks = parse_file_conflicts(content);
        let result = resolve_chunks(&chunks, Some("default"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(!result.contains("merge line"));
        assert!(result.contains("local line"));
    }

    #[test]
    fn resolve_per_block_mixed() {
        let content = "\
line 1
<<<<<<< ws-a (merged workspace)
merge A
=======
local A
>>>>>>> default (local edits)
line 2
<<<<<<< ws-a (merged workspace)
merge B
=======
local B
>>>>>>> default (local edits)
line 3";
        let chunks = parse_file_conflicts(content);
        let mut block_sides = BTreeMap::new();
        block_sides.insert("cf-0".into(), "ws-a".into());
        block_sides.insert("cf-1".into(), "default".into());
        let result = resolve_chunks(&chunks, None, &block_sides).expect("operation should succeed");
        assert!(result.contains("merge A"), "block 0 should keep ws-a");
        assert!(!result.contains("local A"));
        assert!(!result.contains("merge B"));
        assert!(result.contains("local B"), "block 1 should keep default");
        assert!(result.contains("line 1"));
        assert!(result.contains("line 2"));
        assert!(result.contains("line 3"));
    }

    #[test]
    fn resolve_partial_leaves_unresolved_markers() {
        let content = "\
<<<<<<< ws-a (merged workspace)
merge A
=======
local A
>>>>>>> default (local edits)
middle
<<<<<<< ws-a (merged workspace)
merge B
=======
local B
>>>>>>> default (local edits)";
        let chunks = parse_file_conflicts(content);
        let mut block_sides = BTreeMap::new();
        block_sides.insert("cf-0".into(), "ws-a".into());
        // cf-1 left unresolved
        let result = resolve_chunks(&chunks, None, &block_sides).expect("operation should succeed");
        assert!(result.contains("merge A"));
        assert!(!result.contains("local A"));
        // Second block should still have markers
        assert!(result.contains("<<<<<<<"));
        assert!(result.contains("local B"));
    }

    #[test]
    fn resolve_unknown_side_errors() {
        let content = "\
<<<<<<< ws-a (merged workspace)
merge
=======
local
>>>>>>> default (local edits)";
        let chunks = parse_file_conflicts(content);
        let result = resolve_chunks(&chunks, Some("nonexistent"), &BTreeMap::new());
        assert!(result.is_err());
        let err = result.expect_err("operation should fail").to_string();
        assert!(err.contains("nonexistent"));
        assert!(err.contains("ws-a"));
        assert!(err.contains("default"));
    }

    #[test]
    fn resolve_multi_workspace_label() {
        let content = "\
<<<<<<< ws-a, ws-b (merged workspaces)
merged content
||||||| base
base content
=======
local content
>>>>>>> default (local edits)";
        let chunks = parse_file_conflicts(content);
        let result = resolve_chunks(&chunks, Some("ws-a"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(result.contains("merged content"));
    }

    #[test]
    fn extract_side_names_from_content() {
        let content = "\
some code
<<<<<<< bn-2sc3 (merged workspace)
merged
=======
local
>>>>>>> default (local edits)
more code";
        let (left, right) = extract_side_names(content).expect("operation should succeed");
        assert_eq!(left, "bn-2sc3");
        assert_eq!(right, "default");
    }

    #[test]
    fn resolve_both_concatenates() {
        let content = "\
before
<<<<<<< ws-a (merged workspace)
merge line 1
merge line 2
||||||| base
original
=======
local line 1
local line 2
>>>>>>> default (local edits)
after";
        let chunks = parse_file_conflicts(content);
        let result = resolve_chunks(&chunks, Some("both"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(result.contains("merge line 1"));
        assert!(result.contains("merge line 2"));
        assert!(result.contains("local line 1"));
        assert!(result.contains("local line 2"));
        assert!(result.contains("before"));
        assert!(result.contains("after"));
        assert!(!result.contains("<<<<<<<"));
        assert!(!result.contains(">>>>>>>"));
        // Left comes before right
        let merge_pos = result
            .find("merge line 1")
            .expect("operation should succeed");
        let local_pos = result
            .find("local line 1")
            .expect("operation should succeed");
        assert!(
            merge_pos < local_pos,
            "left side should come before right side"
        );
    }

    /// Regression test for bn-2wnt (partial-resolution reporting bug).
    ///
    /// When `--keep cf-0=alice` is used on a file with 2 conflict blocks,
    /// `resolve_chunks` returns Ok with block 1 as alice content and block 2
    /// re-emitted as markers. The `run()` function would write the half-
    /// resolved file and count it as "resolved" (+1 to `resolved_count`),
    /// then re-scan and see "1 file still has conflict markers", producing
    /// confusing output.
    ///
    /// The fix (v0.58.6): `run()` inspects the resolved string for remaining
    /// `<<<<<<<` lines and reports partial resolutions separately from fully
    /// resolved ones.
    #[test]
    fn resolve_chunks_partial_resolution_preserves_unresolved_blocks() {
        let content = "\
<<<<<<< alice
aaa
=======
bbb
>>>>>>> bob
middle
<<<<<<< alice
ccc
=======
ddd
>>>>>>> bob";
        let chunks = parse_file_conflicts(content);
        let mut block_sides = BTreeMap::new();
        block_sides.insert("cf-0".into(), "alice".into());
        // cf-1 is NOT specified — should remain as markers
        let result = resolve_chunks(&chunks, None, &block_sides).expect("operation should succeed");
        assert!(result.contains("aaa"), "block 0 alice content missing");
        assert!(
            !result.contains("bbb"),
            "block 0 bob content should be gone"
        );
        // block 1 should still have markers
        assert!(result.contains("<<<<<<< alice"), "block 1 marker missing");
        assert!(result.contains("ccc"), "block 1 alice content missing");
        assert!(result.contains("ddd"), "block 1 bob content missing");
        assert!(
            result.contains(">>>>>>> bob"),
            "block 1 closing marker missing"
        );

        // Count remaining `<<<<<<<` markers in the resolved output — the run()
        // function uses this exact check to detect partial resolution.
        let remaining = result.lines().filter(|l| l.starts_with("<<<<<<<")).count();
        assert_eq!(
            remaining, 1,
            "partial resolution should leave exactly 1 marker"
        );
    }

    /// Regression test for bn-2wnt (the multi-block --keep both path).
    ///
    /// Sanity check that `resolve_chunks` with Some("both") on a 2-block file
    /// fully resolves ALL blocks in a single pass. If this test fails, the
    /// original bn-2wnt agent report is a real parser/resolver bug.
    #[test]
    fn resolve_both_handles_multiple_blocks_in_one_pass() {
        let content = "\
before
<<<<<<< alice
aaa
=======
bbb
>>>>>>> bob
middle
<<<<<<< alice
ccc
=======
ddd
>>>>>>> bob
after";
        let chunks = parse_file_conflicts(content);
        let conflict_count = chunks
            .iter()
            .filter(|c| matches!(c, FileChunk::Conflict(_)))
            .count();
        assert_eq!(
            conflict_count, 2,
            "parser should see 2 conflict blocks, got {conflict_count}"
        );

        let result = resolve_chunks(&chunks, Some("both"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(
            !result.contains("<<<<<<<"),
            "all markers should be gone in one pass, got:\n{result}"
        );
        assert!(
            result.contains("aaa") && result.contains("bbb"),
            "block 1 missing content:\n{result}"
        );
        assert!(
            result.contains("ccc") && result.contains("ddd"),
            "block 2 missing content:\n{result}"
        );
        assert!(result.contains("before") && result.contains("middle") && result.contains("after"));
    }

    #[test]
    fn resolve_both_per_block() {
        let content = "\
<<<<<<< ws-a (merged)
merge A
=======
local A
>>>>>>> default (local)
mid
<<<<<<< ws-a (merged)
merge B
=======
local B
>>>>>>> default (local)";
        let chunks = parse_file_conflicts(content);
        let mut block_sides = BTreeMap::new();
        block_sides.insert("cf-0".into(), "both".into());
        block_sides.insert("cf-1".into(), "ws-a".into());
        let result = resolve_chunks(&chunks, None, &block_sides).expect("operation should succeed");
        // Block 0: both
        assert!(result.contains("merge A"));
        assert!(result.contains("local A"));
        // Block 1: ws-a only
        assert!(result.contains("merge B"));
        assert!(!result.contains("local B"));
    }

    /// Regression test for bn-27ve: nested conflict markers in content
    /// caused the parser to break early at the inner >>>>>>> line, leaving
    /// the actual closing >>>>>>> marker as trailing context.
    #[test]
    fn resolve_nested_conflict_markers_no_trailing_marker() {
        // Simulate a file where the local (stash) content itself contains
        // old unresolved conflict markers — e.g. from a previous merge.
        let content = "\
<<<<<<< bn-1fj7 (merged workspace)
clean merge result
||||||| base
original base
=======
some local code
<<<<<<< old-ws
old merged
||||||| old-base
old original
=======
old local
>>>>>>> default (old conflict)
more local code
>>>>>>> default (local edits)";
        let chunks = parse_file_conflicts(content);

        // Should be exactly ONE conflict block, not split into pieces.
        let conflict_count = chunks
            .iter()
            .filter(|c| matches!(c, FileChunk::Conflict(_)))
            .count();
        assert_eq!(conflict_count, 1, "should parse as a single conflict block");

        // No context chunks should contain >>>>>>>
        for chunk in &chunks {
            if let FileChunk::Context(text) = chunk {
                assert!(
                    !text.contains(">>>>>>>"),
                    "context chunk should not contain >>>>>>> marker, got: {text}"
                );
            }
        }

        // Resolving should not leave any >>>>>>> markers in the output.
        let result = resolve_chunks(&chunks, Some("default"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(
            !result.contains(">>>>>>> default (local edits)"),
            "resolved output should not contain trailing >>>>>>> marker"
        );
        assert!(
            result.contains("some local code"),
            "resolved output should contain the local content"
        );
        assert!(
            result.contains("more local code"),
            "resolved output should contain content after nested block"
        );
        // The nested conflict markers should be preserved as content.
        assert!(
            result.contains("<<<<<<< old-ws"),
            "nested <<<<<<< should be preserved in content"
        );
        assert!(
            result.contains(">>>>>>> default (old conflict)"),
            "nested >>>>>>> should be preserved in content"
        );
    }

    /// Test that nested markers in the left (merge) side are handled correctly.
    #[test]
    fn resolve_nested_markers_in_left_side() {
        let content = "\
<<<<<<< ws-a (merged workspace)
code with nested
<<<<<<< nested
nested left
=======
nested right
>>>>>>> nested-end
end of merge
||||||| base
original
=======
local content
>>>>>>> default (local edits)";
        let chunks = parse_file_conflicts(content);
        let conflict_count = chunks
            .iter()
            .filter(|c| matches!(c, FileChunk::Conflict(_)))
            .count();
        assert_eq!(conflict_count, 1, "should parse as a single conflict block");

        let result = resolve_chunks(&chunks, Some("ws-a"), &BTreeMap::new())
            .expect("operation should succeed");
        assert!(result.contains("code with nested"));
        assert!(result.contains("end of merge"));
        assert!(!result.contains("local content"));
        assert!(!result.contains(">>>>>>> default (local edits)"));
    }

    /// Test that ======= lines inside nested markers are treated as content.
    #[test]
    fn nested_markers_equals_treated_as_content() {
        let content = "\
<<<<<<< ws-a (merged)
before nested
<<<<<<< inner
inner left
=======
inner right
>>>>>>> inner-end
after nested
=======
local side
>>>>>>> default (local)";
        let chunks = parse_file_conflicts(content);
        let conflict_count = chunks
            .iter()
            .filter(|c| matches!(c, FileChunk::Conflict(_)))
            .count();
        assert_eq!(conflict_count, 1);

        // Verify the left content includes everything up to the real =======
        if let FileChunk::Conflict(block) = &chunks[0] {
            assert!(block.left_content.contains("before nested"));
            assert!(block.left_content.contains("<<<<<<< inner"));
            assert!(block.left_content.contains("inner left"));
            assert!(block.left_content.contains("======="));
            assert!(block.left_content.contains("inner right"));
            assert!(block.left_content.contains(">>>>>>> inner-end"));
            assert!(block.left_content.contains("after nested"));
            assert_eq!(block.right_content, "local side");
        } else {
            panic!("expected conflict chunk");
        }
    }

    #[test]
    fn collect_block_info_counts() {
        let content = "\
line
<<<<<<< ws-a (merged)
a1
=======
b1
>>>>>>> default (local)
mid
<<<<<<< ws-a (merged)
a2
=======
b2
>>>>>>> default (local)
end";
        let chunks = parse_file_conflicts(content);
        let blocks = collect_block_info(&chunks);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].id, "cf-0");
        assert_eq!(blocks[1].id, "cf-1");
        assert_eq!(blocks[0].left_name, "ws-a");
        assert_eq!(blocks[0].right_name, "default");
    }

    // -----------------------------------------------------------------------
    // bn-3oau — find_conflicted_files_filtered cross-checks against the
    // structured conflict sidecar so legitimate content that happens to
    // contain `<<<<<<<` at column 0 (docs, tutorials, test fixtures)
    // doesn't trip the merge-time marker gate.
    // -----------------------------------------------------------------------

    #[test]
    fn find_conflicted_files_filtered_ignores_paths_not_in_sidecar() {
        use std::collections::BTreeSet;
        use std::process::Command;

        let td = tempfile::tempdir().expect("operation should succeed");
        let root = td.path();

        // Init a git repo and commit a baseline file.
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");
        Command::new("git")
            .args(["config", "user.email", "t@t"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");
        Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");
        std::fs::write(root.join("seed"), b"seed\n").expect("operation should succeed");
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-qm", "seed"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");

        // Add a documentation file whose *new* content legitimately contains
        // a `<<<<<<<` line — the kind of file bn-3oau reports on.
        std::fs::write(
            root.join("tutorial.md"),
            b"# Merge conflicts\n<<<<<<< mine\nmy\n=======\ntheirs\n>>>>>>> theirs\n",
        )
        .expect("operation should succeed");
        // Add a genuinely-conflicted file the structured engine DOES flag.
        std::fs::write(
            root.join("real.rs"),
            b"<<<<<<< epoch (current)\nE\n=======\nW\n>>>>>>> ws\n",
        )
        .expect("operation should succeed");
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");
        Command::new("git")
            .args(["commit", "-qm", "conflicts"])
            .current_dir(root)
            .status()
            .expect("operation should succeed");

        // Sanity: without a filter, BOTH files look like they added marker
        // lines (they're genuinely new commits).
        let all = find_conflicted_files(root).expect("operation should succeed");
        assert!(
            all.iter().any(|p| p == Path::new("tutorial.md"))
                && all.iter().any(|p| p == Path::new("real.rs")),
            "unfiltered scan should see both files as added-marker candidates: {all:?}"
        );

        // Filter to only the real conflict — tutorial.md must be dropped.
        let mut sidecar: BTreeSet<PathBuf> = BTreeSet::new();
        sidecar.insert(PathBuf::from("real.rs"));
        let filtered =
            find_conflicted_files_filtered(root, Some(&sidecar)).expect("operation should succeed");
        assert_eq!(filtered, vec![PathBuf::from("real.rs")]);

        // Filter with an empty set — everything is filtered out.
        let empty: BTreeSet<PathBuf> = BTreeSet::new();
        let filtered_empty =
            find_conflicted_files_filtered(root, Some(&empty)).expect("operation should succeed");
        assert!(
            filtered_empty.is_empty(),
            "empty sidecar filter should drop all paths, got: {filtered_empty:?}"
        );

        // No sidecar (None) — preserves legacy behavior, both reported.
        let no_filter =
            find_conflicted_files_filtered(root, None).expect("operation should succeed");
        assert!(
            no_filter.iter().any(|p| p == Path::new("tutorial.md")),
            "None filter must preserve legacy behavior: {no_filter:?}"
        );
    }

    // -----------------------------------------------------------------------
    // bn-2gex — help text no longer advertises `cf-N=NAME` per-block syntax
    // -----------------------------------------------------------------------

    /// Grep assertion over the relevant help-bearing source so future edits
    /// can't quietly reintroduce the misleading cf-N *examples*. A
    /// "not supported" disclaimer mentioning `cf-N` is fine and expected
    /// (bn-2gex resolution); what we care about is that there are no
    /// concrete `--keep cf-0=NAME` / `--keep cf-1=NAME` examples pretending
    /// the syntax works.
    #[test]
    fn help_text_no_longer_mentions_cf_n_syntax() {
        // Check mod.rs (the #[command] doc-comment + --keep doc-comment)
        // and the bail! error string in resolve.rs's `run` function.
        let mod_src = include_str!("mod.rs");
        // The clap derive Command docs are what `--help` renders. We scan
        // only the doc-comment block for the `Resolve` variant.
        let ws_pos = mod_src
            .find("/// Resolve working-copy conflicts in a workspace")
            .expect("Resolve doc-comment block not found");
        let after_ws = &mod_src[ws_pos..];
        let scan = &after_ws[..after_ws.len().min(4096)];
        // Examples that pretend cf-N=NAME works must be gone.
        assert!(
            !scan.contains("--keep cf-0="),
            "`maw ws resolve --help` still shows --keep cf-0=... example:\n{scan}"
        );
        assert!(
            !scan.contains("--keep cf-1="),
            "`maw ws resolve --help` still shows --keep cf-1=... example:\n{scan}"
        );
        // The "three forms" framing that promoted cf-N to a first-class
        // form must be gone.
        assert!(
            !scan.contains("three forms"),
            "`maw ws resolve --help` still advertises three forms (cf-N was one of them):\n{scan}"
        );

        // And the bare-call error-message help block in resolve.rs: no
        // cf-N=NAME example in the examples list.
        let resolve_src = include_str!("resolve.rs");
        let bail_pos = resolve_src
            .find("Must specify --keep or --list.")
            .expect("bare-call bail block not found");
        let tail = &resolve_src[bail_pos..];
        let bail_scan = &tail[..tail.len().min(2048)];
        assert!(
            !bail_scan.contains("cf-0="),
            "bare-call error help block still shows cf-0=NAME:\n{bail_scan}"
        );
        assert!(
            !bail_scan.contains("cf-N="),
            "bare-call error help block still shows cf-N=NAME:\n{bail_scan}"
        );
    }
}

// ---------------------------------------------------------------------------
// Property-based fuzz tests (bn-19tb)
// ---------------------------------------------------------------------------
//
// These exercise `parse_file_conflicts` — the diff3 conflict marker parser —
// with a wide variety of inputs including pathological ones (unterminated
// markers, nested markers, random bytes, etc.).
//
// Invariants asserted:
// - `parse_file_conflicts` never panics on any `&str` input.
// - Well-formed conflict blocks preserve left/right/base content exactly.
// - Context-only input (no markers) produces exactly one `Context` chunk
//   equal to the original content.
// - Block IDs (`cf-0`, `cf-1`, ...) are stable — same input produces the
//   same sequence of block indices in `resolve_chunks`.

#[cfg(test)]
mod proptest_tests {
    use super::*;
    use proptest::prelude::*;

    fn pt_config() -> ProptestConfig {
        ProptestConfig {
            cases: 256,
            max_shrink_iters: 128,
            ..ProptestConfig::default()
        }
    }

    proptest! {
        #![proptest_config(pt_config())]

        /// `parse_file_conflicts` must never panic, regardless of input.
        #[test]
        fn parse_never_panics(content in any::<String>()) {
            let _ = parse_file_conflicts(&content);
        }

        /// Marker-free input produces zero or one `Context` chunk and no
        /// `Conflict` chunks. Note: `parse_file_conflicts` collapses leading
        /// blank lines into its context buffer, which is why we don't
        /// require exact byte equality here.
        #[test]
        fn non_marker_content_has_no_conflicts(
            // Printable ASCII minus `<`, `|`, `=`, `>` to avoid markers.
            text in "[a-zA-Z0-9 ._/!\\?\n]{0,200}"
        ) {
            prop_assume!(!text.contains("<<<<<<<"));
            prop_assume!(!text.contains("|||||||"));
            prop_assume!(!text.contains("======="));
            prop_assume!(!text.contains(">>>>>>>"));

            let chunks = parse_file_conflicts(&text);
            for c in &chunks {
                prop_assert!(matches!(c, FileChunk::Context(_)));
            }
            // Non-empty content (with any non-newline char) produces at
            // least one chunk.
            if text.chars().any(|c| c != '\n') {
                prop_assert!(!chunks.is_empty());
            }
        }

        /// Well-formed diff3 blocks preserve left/right/base content exactly.
        #[test]
        fn well_formed_diff3_preserves_sides(
            left_name in "[a-z][a-z0-9-]{0,8}",
            right_name in "[a-z][a-z0-9-]{0,8}",
            left in "[a-zA-Z0-9 _.]{0,40}",
            base in "[a-zA-Z0-9 _.]{0,40}",
            right in "[a-zA-Z0-9 _.]{0,40}",
        ) {
            let content = format!(
                "<<<<<<< {left_name}\n{left}\n||||||| merged common ancestors\n{base}\n=======\n{right}\n>>>>>>> {right_name}\n"
            );
            let chunks = parse_file_conflicts(&content);
            let conflict = chunks.iter().find_map(|c| match c {
                FileChunk::Conflict(b) => Some(b),
                FileChunk::Context(_) => None,
            }).expect("should parse one conflict block");
            prop_assert_eq!(&conflict.left_name, &left_name);
            prop_assert_eq!(&conflict.right_name, &right_name);
            prop_assert_eq!(&conflict.left_content, &left);
            prop_assert_eq!(&conflict.base_content, &base);
            prop_assert_eq!(&conflict.right_content, &right);
        }

        /// Block indices are deterministic: the same input always produces
        /// the same number of `Conflict` chunks in the same positions.
        #[test]
        fn block_ids_stable(content in any::<String>()) {
            let a = parse_file_conflicts(&content);
            let b = parse_file_conflicts(&content);
            prop_assert_eq!(a.len(), b.len());
            for (ca, cb) in a.iter().zip(b.iter()) {
                match (ca, cb) {
                    (FileChunk::Context(x), FileChunk::Context(y)) => prop_assert_eq!(x, y),
                    (FileChunk::Conflict(x), FileChunk::Conflict(y)) => {
                        prop_assert_eq!(&x.left_name, &y.left_name);
                        prop_assert_eq!(&x.right_name, &y.right_name);
                        prop_assert_eq!(&x.left_content, &y.left_content);
                        prop_assert_eq!(&x.base_content, &y.base_content);
                        prop_assert_eq!(&x.right_content, &y.right_content);
                    }
                    _ => prop_assert!(false, "chunk kinds differ between runs"),
                }
            }
        }

        /// Unterminated `<<<<<<<` blocks (EOF before `>>>>>>>`) don't panic
        /// and don't silently drop the starting marker's data — at least one
        /// `Conflict` chunk is produced.
        #[test]
        fn unterminated_markers_dont_panic(
            name in "[a-z][a-z0-9-]{0,8}",
            body in "[a-zA-Z0-9 _.\n]{0,80}",
        ) {
            let content = format!("prefix line\n<<<<<<< {name}\n{body}");
            let chunks = parse_file_conflicts(&content);
            // Should contain at least one Conflict chunk (the unterminated one).
            let has_conflict = chunks.iter().any(|c| matches!(c, FileChunk::Conflict(_)));
            prop_assert!(has_conflict);
        }

        /// Nested `<<<<<<<` / `>>>>>>>` markers inside a conflict block are
        /// kept as content, not flattened — the outer block's boundaries
        /// remain correct.
        #[test]
        fn nested_markers_kept_as_content(
            outer_left in "[a-z][a-z0-9-]{0,6}",
            outer_right in "[a-z][a-z0-9-]{0,6}",
            inner_left in "[a-z][a-z0-9-]{0,6}",
            inner_right in "[a-z][a-z0-9-]{0,6}",
        ) {
            let content = format!(
                "<<<<<<< {outer_left}\nouter-left\n<<<<<<< {inner_left}\ninner-left\n=======\ninner-right\n>>>>>>> {inner_right}\n=======\nouter-right\n>>>>>>> {outer_right}\n"
            );
            let chunks = parse_file_conflicts(&content);
            // Expect exactly one top-level conflict chunk.
            let conflicts: Vec<_> = chunks.iter().filter_map(|c| match c {
                FileChunk::Conflict(b) => Some(b),
                FileChunk::Context(_) => None,
            }).collect();
            prop_assert_eq!(conflicts.len(), 1);
            let b = conflicts[0];
            prop_assert_eq!(&b.left_name, &outer_left);
            prop_assert_eq!(&b.right_name, &outer_right);
            // The inner markers should appear inside left_content or right_content.
            let combined = format!("{}\n{}", b.left_content, b.right_content);
            let open_marker = format!("<<<<<<< {inner_left}");
            let close_marker = format!(">>>>>>> {inner_right}");
            prop_assert!(combined.contains(&open_marker));
            prop_assert!(combined.contains(&close_marker));
        }
    }
}
