//! `maw ws recover` — list, inspect, search, and restore recovery snapshots.
//!
//! Recovery points are pinned under `refs/manifold/recovery/<workspace>/<timestamp>`.
//! Destroyed workspaces additionally write destroy records under
//! `.manifold/artifacts/ws/<workspace>/destroy/` which `maw ws recover <name>` uses.
//!
//! # Modes
//!
//! - `maw ws recover` — list recoverable workspaces (destroy records + pinned refs)
//! - `maw ws recover <name>` — show destroy history / pinned refs for a workspace
//! - `maw ws recover --search <pattern>` — content search across pinned recovery snapshots
//! - `maw ws recover <name> --search <pattern>` — search snapshots for one workspace
//! - `maw ws recover --ref <recovery-ref> --show <path>` — show a file from a specific snapshot
//! - `maw ws recover <name> --show <path>` — show a file from the latest snapshot
//! - `maw ws recover --ref <recovery-ref> --to <new-name>` — restore a specific snapshot
//! - `maw ws recover <name> --to <new-name>` — restore the latest snapshot
//!
//! The `<name>` forms resolve the workspace's latest snapshot from a destroy
//! record when there is one, and otherwise from the newest pinned recovery ref
//! — so a `SOURCE=pinned` row in the listing (a dirty-trunk merge preserve, a
//! `maw migrate --allow-dirty` capture) supports exactly the commands the
//! listing advertises for it (bn-2nhl).
//!
//! `--restore-file` writes into the DEFAULT workspace, which in the
//! consolidated layout is the repo root itself — see
//! [`default_workspace_worktree`].

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use maw_git::{EntryMode, GitOid, GitRepo as _};
use serde::Serialize;

use crate::audit::{self, AuditEvent};
use crate::format::OutputFormat;
use maw_core::merge_state::MergeStateFile;

use super::capture::RECOVERY_PREFIX;
use super::destroy_record::{self, DestroyRecord, RecordCaptureMode};
use super::{repo_root, validate_workspace_name, workspace_path};

// ---------------------------------------------------------------------------
// List all destroyed workspaces
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct DestroyedWorkspaceSummary {
    name: String,
    destroyed_at: String,
    capture_mode: String,
    snapshot_oid: Option<String>,
    dirty_file_count: usize,
    /// Where this row came from: a destroy record, or a pinned recovery ref
    /// (e.g. produced by `maw migrate --allow-dirty`).
    source: RecoverySource,
    /// The full recovery ref backing this row, when it originated from a
    /// pinned ref rather than a destroy record. Lets the user feed it straight
    /// to `maw ws recover --ref <ref> ...`.
    recovery_ref: Option<String>,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum RecoverySource {
    /// Backed by a destroy record under `.manifold/artifacts/ws/<ws>/destroy/`.
    Destroy,
    /// Backed only by a pinned recovery ref (migration / explicit pin) with no
    /// destroy record.
    PinnedRef,
}

impl RecoverySource {
    const fn label(self) -> &'static str {
        match self {
            Self::Destroy => "destroy",
            Self::PinnedRef => "pinned",
        }
    }
}

/// Build summaries for workspaces that have a pinned recovery ref but NO
/// destroy record. These are the migration (`maw migrate --allow-dirty`) and
/// other explicitly-pinned snapshots that `list_destroyed_workspaces` (which
/// only scans destroy records) cannot see. Without this the Prime-Invariant
/// discoverability guarantee is broken: the work is recoverable but invisible
/// to the advertised `maw ws recover` path.
///
/// `destroyed` is the set of workspace names already covered by destroy
/// records, so we don't double-list them.
fn pinned_only_summaries(
    git_cwd: &Path,
    destroyed: &HashSet<String>,
) -> Result<Vec<DestroyedWorkspaceSummary>> {
    let mut refs = list_recovery_refs(git_cwd)?;
    // Latest ref per workspace (timestamp-sorted, last wins).
    refs.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));

    let mut latest: HashMap<String, RecoveryRef> = HashMap::new();
    for r in refs {
        if destroyed.contains(&r.workspace) {
            continue;
        }
        latest.insert(r.workspace.clone(), r);
    }

    let mut summaries: Vec<DestroyedWorkspaceSummary> = latest
        .into_values()
        .map(|r| DestroyedWorkspaceSummary {
            name: r.workspace.clone(),
            destroyed_at: r.timestamp.clone(),
            capture_mode: "pinned".to_string(),
            snapshot_oid: Some(r.oid[..r.oid.len().min(12)].to_string()),
            dirty_file_count: pinned_snapshot_dirty_count(git_cwd, &r.oid),
            source: RecoverySource::PinnedRef,
            recovery_ref: Some(r.ref_name),
        })
        .collect();
    summaries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(summaries)
}

/// How many files a **pinned** snapshot commit actually preserves (bn-2nhl).
///
/// A pinned row has no destroy record to read `dirty_files` from, so the count
/// has to come from the commit itself. Every snapshot maw pins records the
/// preserved work as the delta from its FIRST parent — the commit the workspace
/// was sitting on when the snapshot was taken:
///
/// - `git stash create` snapshots (destroy capture, `ws clean`, the bn-1xmk
///   trunk preserve) are merge commits: parent 0 is HEAD, and the tree holds
///   the staged+worktree state.
/// - The bn-1xmk in-memory fallback commit has the anchor epoch as its single
///   parent and the user's dirty blobs applied on top.
///
/// A plain pinned commit (a head-only pin: a real branch commit that was ahead
/// of its epoch) carries **no** dirty files — its delta from its parent is
/// committed work, not preserved dirt — so it reports 0, matching the
/// `capture_mode = head_only` destroy-record semantics.
///
/// Best-effort: any read failure reports 0 rather than failing the listing.
fn pinned_snapshot_dirty_count(git_cwd: &Path, oid: &str) -> usize {
    let Ok(repo) = open_repo(git_cwd) else {
        return 0;
    };
    let Ok(commit_oid) = parse_oid(oid) else {
        return 0;
    };
    let Ok(commit) = repo.read_commit(commit_oid) else {
        return 0;
    };
    let Some(parent) = commit.parents.first().copied() else {
        return 0;
    };
    if !is_snapshot_commit(&commit) {
        return 0;
    }
    let Ok(parent_commit) = repo.read_commit(parent) else {
        return 0;
    };
    repo.diff_trees(Some(parent_commit.tree_oid), commit.tree_oid)
        .map_or(0, |entries| entries.len())
}

/// Is this pinned commit one of maw's dirty-state snapshots (as opposed to a
/// head-only pin of an ordinary commit)? See [`pinned_snapshot_dirty_count`].
fn is_snapshot_commit(commit: &maw_git::CommitInfo) -> bool {
    // `git stash create` always builds a merge commit (HEAD + index [+
    // untracked]); an ordinary workspace commit that got head-only-pinned has
    // exactly one parent.
    commit.parents.len() >= 2
        || commit
            .message
            .starts_with(super::merge::PRE_MERGE_SNAPSHOT_MESSAGE)
}

#[derive(Serialize)]
struct RecoverListEnvelope {
    destroyed_workspaces: Vec<DestroyedWorkspaceSummary>,
    advice: Vec<String>,
}

pub fn list_destroyed(format: OutputFormat) -> Result<()> {
    let root = repo_root()?;
    let names = destroy_record::list_destroyed_workspaces(&root)?;

    let mut summaries = Vec::new();
    for name in &names {
        if let Ok(Some(record)) = destroy_record::read_latest_record(&root, name) {
            summaries.push(DestroyedWorkspaceSummary {
                name: name.clone(),
                destroyed_at: record.destroyed_at.clone(),
                capture_mode: record.capture_mode.to_string(),
                snapshot_oid: record.snapshot_oid.as_ref().map(|o| o[..12].to_string()),
                dirty_file_count: record.dirty_files.len(),
                source: RecoverySource::Destroy,
                recovery_ref: record.snapshot_ref,
            });
        }
    }

    // Also surface pinned recovery refs (migration / explicit pins) that have
    // no destroy record — otherwise `maw migrate --allow-dirty` work is
    // recoverable but invisible here (bn-sdv4). Best-effort: a missing/foreign
    // repo just yields no extra rows.
    let destroyed_names: HashSet<String> = names.iter().cloned().collect();
    if let Ok(git_cwd) = super::git_cwd()
        && let Ok(pinned) = pinned_only_summaries(&git_cwd, &destroyed_names)
    {
        summaries.extend(pinned);
    }
    summaries.sort_by(|a, b| a.name.cmp(&b.name));

    if summaries.is_empty() {
        match format {
            OutputFormat::Json => {
                let envelope = RecoverListEnvelope {
                    destroyed_workspaces: vec![],
                    advice: vec!["No destroyed workspaces with snapshots found.".to_string()],
                };
                println!("{}", serde_json::to_string_pretty(&envelope)?);
            }
            _ => {
                println!("No destroyed workspaces with snapshots found.");
            }
        }
        return Ok(());
    }

    match format {
        OutputFormat::Json => {
            let envelope = RecoverListEnvelope {
                destroyed_workspaces: summaries,
                advice: vec![
                    "Inspect: maw ws recover <name>".to_string(),
                    "Show file: maw ws recover <name> --show <path>".to_string(),
                    "Restore file: maw ws recover <name> --restore-file <path>".to_string(),
                    "Restore workspace: maw ws recover <name> --to <new-name>".to_string(),
                    "Search: maw ws recover --search <pattern>".to_string(),
                ],
            };
            println!("{}", serde_json::to_string_pretty(&envelope)?);
        }
        OutputFormat::Text => {
            print_list_text(&summaries);
        }
        OutputFormat::Pretty => {
            print_list_pretty(&summaries, format);
        }
    }

    Ok(())
}

/// Marker shown in the SNAPSHOT column for `capture: none` rows. The trailing
/// `*` ties the row to the footnote printed below the table.
const NONE_CAPTURE_MARKER: &str = "-*";

fn has_none_capture(summaries: &[DestroyedWorkspaceSummary]) -> bool {
    summaries.iter().any(|s| s.capture_mode == "none")
}

fn snapshot_display_for(s: &DestroyedWorkspaceSummary) -> &str {
    if s.capture_mode == "none" {
        NONE_CAPTURE_MARKER
    } else {
        s.snapshot_oid.as_deref().unwrap_or("-")
    }
}

fn print_list_text(summaries: &[DestroyedWorkspaceSummary]) {
    println!("NAME\tWHEN\tCAPTURE\tSNAPSHOT\tDIRTY_FILES\tSOURCE");
    for s in summaries {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            s.name,
            s.destroyed_at,
            s.capture_mode,
            snapshot_display_for(s),
            s.dirty_file_count,
            s.source.label(),
        );
    }
    println!();
    print_list_footer(summaries, false);
}

fn print_list_pretty(summaries: &[DestroyedWorkspaceSummary], format: OutputFormat) {
    let use_color = format.should_use_color();

    if use_color {
        println!("\x1b[1mRecoverable workspace snapshots:\x1b[0m");
    } else {
        println!("Recoverable workspace snapshots:");
    }
    println!();

    // Calculate column widths
    let name_width = summaries
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(4)
        .max(4);

    for s in summaries {
        let snapshot_display = snapshot_display_for(s);
        let dirty_count = if s.dirty_file_count > 0 {
            format!(" ({} dirty files)", s.dirty_file_count)
        } else {
            String::new()
        };
        let pinned_marker = if s.source == RecoverySource::PinnedRef {
            " [pinned recovery ref]"
        } else {
            ""
        };
        let dirty_suffix = format!("{dirty_count}{pinned_marker}");

        if use_color {
            println!(
                "  \x1b[1;36m{:<width$}\x1b[0m  {}  {:<14} {}{}",
                s.name,
                s.destroyed_at,
                s.capture_mode,
                snapshot_display,
                dirty_suffix,
                width = name_width,
            );
        } else {
            println!(
                "  {:<width$}  {}  {:<14} {}{}",
                s.name,
                s.destroyed_at,
                s.capture_mode,
                snapshot_display,
                dirty_suffix,
                width = name_width,
            );
        }
    }

    println!();
    print_list_footer(summaries, use_color);
}

fn print_list_footer(summaries: &[DestroyedWorkspaceSummary], use_color: bool) {
    let lines = [
        "Next: maw ws recover <name>                        # destroy history for one",
        "      maw ws recover <name> --show <path>          # show a file from latest snapshot",
        "      maw ws recover <name> --restore-file <path>  # restore a file into the default workspace",
        "      maw ws recover --search <pattern>            # search across all snapshots",
    ];
    for line in lines {
        if use_color {
            println!("\x1b[90m{line}\x1b[0m");
        } else {
            println!("{line}");
        }
    }

    if has_none_capture(summaries) {
        println!();
        let note = "* \"none\" capture: work was already merged at destroy time; check git log on the merge target.";
        if use_color {
            println!("\x1b[90m{note}\x1b[0m");
        } else {
            println!("{note}");
        }
    }

    if summaries
        .iter()
        .any(|s| s.source == RecoverySource::PinnedRef)
    {
        println!();
        let note = "\"pinned\" rows are recovery refs (e.g. a workspace's commits before a sync, a preserved dirty trunk merge, or `maw migrate --allow-dirty`).";
        let same = "They support the same commands as destroy rows:";
        let lines = [
            "  maw ws recover <name>                        # show its pinned recovery ref(s)",
            "  maw ws recover <name> --show <path>          # show a file from the latest pinned snapshot",
            "  maw ws recover <name> --restore-file <path>  # restore a file into the default workspace",
            "  maw ws recover <name> --to <new-workspace>   # restore the latest pinned snapshot",
        ];
        if use_color {
            println!("\x1b[90m{note}\x1b[0m");
            println!("\x1b[90m{same}\x1b[0m");
            for line in lines {
                println!("\x1b[90m{line}\x1b[0m");
            }
        } else {
            println!("{note}");
            println!("{same}");
            for line in lines {
                println!("{line}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Search pinned recovery refs (agents)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RecoveryRef {
    ref_name: String,
    workspace: String,
    timestamp: String,
    oid: String,
}

#[derive(Clone, Debug)]
struct GrepHit {
    path: String,
    line: usize,
    line_text: String,
}

#[derive(Serialize)]
struct SnippetLine {
    line: usize,
    text: String,
    is_match: bool,
}

#[derive(Serialize)]
struct SearchHit {
    ref_name: String,
    workspace: String,
    timestamp: String,
    oid: String,
    oid_short: String,
    path: String,
    line: usize,
    snippet: Vec<SnippetLine>,
}

#[derive(Serialize)]
struct RecoverSearchEnvelope {
    pattern: String,
    workspace_filter: Option<String>,
    ref_filter: Option<String>,
    scanned_refs: usize,
    hit_count: usize,
    truncated: bool,
    hits: Vec<SearchHit>,
    advice: Vec<String>,
}

/// Search pinned recovery snapshots by content.
///
/// - If `workspace_filter` is `Some`, only snapshots for that workspace are searched.
/// - If `ref_filter` is `Some`, only that snapshot is searched.
///
/// `context` controls how many surrounding lines are included per match.
/// `max_hits` caps total matches returned (deterministic truncation).
#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_lines,
    reason = "search command performs ref scan, matching, truncation, and rendering"
)]
pub fn search(
    pattern: &str,
    workspace_filter: Option<&str>,
    ref_filter: Option<&str>,
    context: usize,
    max_hits: usize,
    regex: bool,
    ignore_case: bool,
    text: bool,
    format: OutputFormat,
) -> Result<()> {
    if pattern.is_empty() {
        bail!("Search pattern cannot be empty");
    }
    if max_hits == 0 {
        bail!("--max-hits must be >= 1");
    }
    // Recovery search is a last line of defense — loudly flag a pattern that
    // looks like POSIX BRE (`git grep` dialect) but will match differently
    // under Rust regex, rather than silently returning wrong/zero hits.
    if regex && let Some(esc) = bre_escape_hint(pattern) {
        eprintln!(
            "WARNING: pattern contains `{esc}` — --regex uses Rust regex syntax, not POSIX BRE.\n  \
             In Rust regex `{esc}` is a literal; for the BRE operator drop the backslash \
             (e.g. `a+` not `a\\+`). Results may differ from `git grep`."
        );
    }

    let git_cwd = super::git_cwd()?;
    let mut refs = list_recovery_refs(&git_cwd)?;

    if let Some(ws) = workspace_filter {
        refs.retain(|r| r.workspace == ws);
    }

    if let Some(rf) = ref_filter {
        validate_recovery_ref(rf)?;
        refs.retain(|r| r.ref_name == rf);
        if refs.is_empty() {
            bail!(
                "Recovery ref '{rf}' not found under {RECOVERY_PREFIX}.\n  \
                 List refs: git for-each-ref {RECOVERY_PREFIX}"
            );
        }
    }

    // Deterministic order regardless of filesystem ref ordering.
    refs.sort_by(|a, b| a.ref_name.cmp(&b.ref_name));

    if refs.is_empty() {
        if format == OutputFormat::Json {
            let envelope = RecoverSearchEnvelope {
                pattern: pattern.to_string(),
                workspace_filter: workspace_filter.map(std::string::ToString::to_string),
                ref_filter: ref_filter.map(std::string::ToString::to_string),
                scanned_refs: 0,
                hit_count: 0,
                truncated: false,
                hits: vec![],
                advice: vec![
                    "No pinned recovery snapshots found to search.".to_string(),
                    format!("List refs: git for-each-ref {RECOVERY_PREFIX}"),
                ],
            };
            println!("{}", serde_json::to_string_pretty(&envelope)?);
        } else {
            println!("No pinned recovery snapshots found to search.");
            println!("List refs: git for-each-ref {RECOVERY_PREFIX}");
        }
        return Ok(());
    }

    let mut hits: Vec<SearchHit> = Vec::new();
    let mut truncated = false;
    let mut file_cache: HashMap<String, Vec<String>> = HashMap::new();

    maw::fp!("FP_RECOVER_BEFORE_SEARCH")?;
    'scan: for r in &refs {
        let grep_hits = grep_snapshot(&git_cwd, &r.oid, pattern, regex, ignore_case, text)?;
        for gh in grep_hits {
            let snippet = build_snippet(
                &git_cwd,
                &r.oid,
                &gh.path,
                gh.line,
                context,
                &gh.line_text,
                &mut file_cache,
            )?;

            hits.push(SearchHit {
                ref_name: r.ref_name.clone(),
                workspace: r.workspace.clone(),
                timestamp: r.timestamp.clone(),
                oid: r.oid.clone(),
                oid_short: r.oid[..r.oid.len().min(12)].to_string(),
                path: gh.path,
                line: gh.line,
                snippet,
            });

            if hits.len() >= max_hits {
                truncated = true;
                break 'scan;
            }
        }
    }

    let envelope = RecoverSearchEnvelope {
        pattern: pattern.to_string(),
        workspace_filter: workspace_filter.map(std::string::ToString::to_string),
        ref_filter: ref_filter.map(std::string::ToString::to_string),
        scanned_refs: refs.len(),
        hit_count: hits.len(),
        truncated,
        hits,
        advice: vec![
            "Show file: maw ws recover --ref <ref> --show <path>".to_string(),
            "Restore:   maw ws recover --ref <ref> --to <new-workspace>".to_string(),
        ],
    };

    audit::log_audit(&AuditEvent::Search {
        pattern_hash: audit::hash_pattern(pattern),
        workspace_filter: workspace_filter.map(std::string::ToString::to_string),
        ref_filter: ref_filter.map(std::string::ToString::to_string),
        hit_count: envelope.hit_count,
    });

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&envelope)?);
        }
        OutputFormat::Text => print_search_text(&envelope),
        OutputFormat::Pretty => print_search_pretty(&envelope, format),
    }

    Ok(())
}

fn validate_recovery_ref(r: &str) -> Result<()> {
    if !r.starts_with(RECOVERY_PREFIX) {
        bail!(
            "Recovery ref must be under {RECOVERY_PREFIX}.\n  \
             Got: {r}"
        );
    }
    // Require a workspace + timestamp suffix (two components after prefix).
    let rest = &r[RECOVERY_PREFIX.len()..];
    if !rest.contains('/') {
        bail!(
            "Recovery ref must be of form {RECOVERY_PREFIX}<workspace>/<timestamp>.\n  \
             Got: {r}"
        );
    }
    Ok(())
}

fn parse_recovery_ref_name(ref_name: &str) -> Option<(String, String)> {
    if !ref_name.starts_with(RECOVERY_PREFIX) {
        return None;
    }
    let rest = &ref_name[RECOVERY_PREFIX.len()..];
    let (ws, ts) = rest.split_once('/')?;

    Some((ws.to_string(), ts.to_string()))
}

fn list_recovery_refs(git_cwd: &Path) -> Result<Vec<RecoveryRef>> {
    let repo = maw_git::GixRepo::open(git_cwd)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", git_cwd.display()))?;
    let refs = repo
        .list_refs(RECOVERY_PREFIX)
        .map_err(|e| anyhow::anyhow!("list_refs failed: {e}"))?;

    let mut out: Vec<RecoveryRef> = Vec::new();

    for (ref_name, oid) in refs {
        if let Some((ws, ts)) = parse_recovery_ref_name(ref_name.as_str()) {
            out.push(RecoveryRef {
                ref_name: ref_name.as_str().to_string(),
                workspace: ws,
                timestamp: ts,
                oid: oid.to_string(),
            });
        }
    }

    Ok(out)
}

/// Open a `GixRepo` at `git_cwd` with a uniform error message.
fn open_repo(git_cwd: &Path) -> Result<maw_git::GixRepo> {
    maw_git::GixRepo::open(git_cwd)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", git_cwd.display()))
}

/// Parse a 40-char hex OID string from a recovery snapshot.
fn parse_oid(oid: &str) -> Result<GitOid> {
    oid.parse::<GitOid>()
        .map_err(|e| anyhow::anyhow!("invalid OID '{oid}': {e}"))
}

/// Mirror `git grep -I`'s binary detection: a blob is "binary" if any of the
/// first 8000 bytes is a NUL.
fn looks_binary(content: &[u8]) -> bool {
    let probe_len = content.len().min(8000);
    content[..probe_len].contains(&0)
}

/// Push a [`GrepHit`] for every matching line in `text`.
///
/// `split('\n')` yields a spurious trailing empty segment when the blob ends
/// in `\n` (e.g. `"a\n"` → `["a", ""]`); `git grep` does not count that as a
/// line, so we drop it. CRLF is stripped from each line for the match and the
/// reported text, matching git grep.
fn match_lines(text: &str, matcher: &Matcher, path: &str, hits: &mut Vec<GrepHit>) {
    let ends_with_nl = text.ends_with('\n');
    let mut iter = text.split('\n').enumerate().peekable();
    while let Some((idx, line)) = iter.next() {
        // Skip the phantom final empty segment produced by a trailing newline.
        if ends_with_nl && iter.peek().is_none() {
            break;
        }
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        if matcher.matches(stripped) {
            hits.push(GrepHit {
                path: path.to_string(),
                line: idx + 1,
                line_text: stripped.to_string(),
            });
        }
    }
}

/// Detect POSIX BRE-style escapes that mean something *different* in Rust
/// regex (the dialect `--regex` actually uses). In BRE/`git grep`, `\+ \? \|
/// \( \) \{ \}` are operators; in Rust regex they are literals, so a pattern
/// carrying them matches differently — silently — which is dangerous for a
/// recovery search. Returns the first offending escape so the caller can warn.
fn bre_escape_hint(pattern: &str) -> Option<&'static str> {
    const BRE_ESCAPES: [&str; 7] = ["\\+", "\\?", "\\|", "\\(", "\\)", "\\{", "\\}"];
    BRE_ESCAPES.into_iter().find(|esc| pattern.contains(esc))
}

/// Walk all blobs in the snapshot at `oid` and return one [`GrepHit`] per
/// matching line. Mirrors the semantics of
/// `git grep -z -n [-I|-a] [-i] [-F] -e <pattern> <oid>`.
///
/// - When `text` is false, blobs that look binary are skipped (matches `-I`).
/// - When `text` is true, binary blobs are searched as text (matches `-a`).
/// - `regex` toggles regex vs. fixed-string search.
/// - `ignore_case` makes matching case-insensitive.
fn grep_snapshot(
    git_cwd: &Path,
    oid: &str,
    pattern: &str,
    regex: bool,
    ignore_case: bool,
    text: bool,
) -> Result<Vec<GrepHit>> {
    let repo = open_repo(git_cwd)?;
    let tree_oid = parse_oid(oid)?;

    let matcher = if regex {
        let mut builder = regex::RegexBuilder::new(pattern);
        builder.case_insensitive(ignore_case);
        let re = builder.build().map_err(|e| {
            anyhow::anyhow!(
                "invalid regex pattern: {e}\n  \
                 Note: --regex uses Rust regex syntax, not POSIX BRE like `git grep`. \
                 Write `a+`/`(x|y)`/`a{{2,3}}`, not `a\\+`/`\\(x\\|y\\)`/`a\\{{2,3\\}}`."
            )
        })?;
        Matcher::Regex(re)
    } else if ignore_case {
        Matcher::FixedFold(pattern.to_lowercase())
    } else {
        Matcher::Fixed(pattern.to_string())
    };

    let mut hits: Vec<GrepHit> = Vec::new();
    repo.walk_tree_blobs(tree_oid, |entry, content| {
        // Skip symlinks (their "content" is a target path, not file text).
        if entry.mode == EntryMode::Link {
            return Ok(());
        }
        if !text && looks_binary(content) {
            return Ok(());
        }

        // Split on '\n', preserving git grep's CRLF stripping for line text.
        let text_str = match std::str::from_utf8(content) {
            Ok(s) => s,
            // If content isn't UTF-8 but we're in -a mode, fall back to lossy
            // matching: do a lossy decode of the whole blob in one allocation.
            // The decoded length differs from the raw bytes when invalid
            // sequences are replaced with U+FFFD; line numbers stay correct
            // because invalid bytes never form `\n`.
            Err(_) if text => {
                let lossy = String::from_utf8_lossy(content);
                match_lines(&lossy, &matcher, &entry.path, &mut hits);
                return Ok(());
            }
            // Non-UTF8 and not in -a mode: skip (matches `-I` "treat as binary"
            // behavior for un-decodable bytes).
            Err(_) => return Ok(()),
        };

        match_lines(text_str, &matcher, &entry.path, &mut hits);
        Ok(())
    })
    .map_err(|e| anyhow::anyhow!("snapshot blob walk failed: {e}"))?;

    Ok(hits)
}

/// Pattern matcher used by [`grep_snapshot`].
enum Matcher {
    /// Literal substring, case-sensitive.
    Fixed(String),
    /// Literal substring, case-insensitive (pre-lowercased pattern).
    FixedFold(String),
    /// Compiled regular expression.
    Regex(regex::Regex),
}

impl Matcher {
    fn matches(&self, line: &str) -> bool {
        match self {
            Self::Fixed(pat) => line.contains(pat.as_str()),
            Self::FixedFold(pat) => line.to_lowercase().contains(pat.as_str()),
            Self::Regex(re) => re.is_match(line),
        }
    }
}

/// Read the snapshot file at `oid:path` and return its lines.
///
/// Uses gix tree traversal — equivalent to `git show <oid>:<path>` but with no
/// subprocess. Returns an empty list if the path is missing or names a tree.
fn read_file_lines(git_cwd: &Path, oid: &str, path: &str) -> Result<Vec<String>> {
    let repo = open_repo(git_cwd)?;
    let tree_oid = parse_oid(oid)?;
    let Some((_mode, _blob_oid, content)) = repo
        .read_blob_at_path(tree_oid, path)
        .map_err(|e| anyhow::anyhow!("read_blob_at_path failed: {e}"))?
    else {
        bail!(
            "Path '{path}' not found in snapshot {oid_short}",
            oid_short = &oid[..oid.len().min(12)]
        );
    };
    let text = String::from_utf8_lossy(&content);
    Ok(text.lines().map(std::string::ToString::to_string).collect())
}

fn build_snippet(
    git_cwd: &Path,
    oid: &str,
    path: &str,
    line: usize,
    context: usize,
    fallback_line_text: &str,
    cache: &mut HashMap<String, Vec<String>>,
) -> Result<Vec<SnippetLine>> {
    if context == 0 {
        return Ok(vec![SnippetLine {
            line,
            text: fallback_line_text.to_string(),
            is_match: true,
        }]);
    }

    let key = format!("{oid}:{path}");
    if !cache.contains_key(&key) {
        let lines = read_file_lines(git_cwd, oid, path)?;
        cache.insert(key.clone(), lines);
    }

    let lines = cache
        .get(&key)
        .context("internal error: file cache missing key")?;

    if lines.is_empty() {
        return Ok(vec![]);
    }

    // git grep line numbers are 1-based.
    let start = line.saturating_sub(context).max(1);
    let mut end = line.saturating_add(context);
    if end > lines.len() {
        end = lines.len();
    }

    let mut out = Vec::new();
    for ln in start..=end {
        if let Some(text) = lines.get(ln - 1) {
            out.push(SnippetLine {
                line: ln,
                text: text.clone(),
                is_match: ln == line,
            });
        }
    }
    Ok(out)
}

fn print_search_text(env: &RecoverSearchEnvelope) {
    println!("PATTERN\t{}", env.pattern);
    if let Some(ref ws) = env.workspace_filter {
        println!("WORKSPACE\t{ws}");
    }
    if let Some(ref rf) = env.ref_filter {
        println!("REF\t{rf}");
    }

    let trunc = if env.truncated { " (truncated)" } else { "" };
    println!(
        "SCANNED_REFS\t{}\nHITS\t{}{}",
        env.scanned_refs, env.hit_count, trunc
    );
    println!();

    for h in &env.hits {
        println!(
            "{}\t{}\t{}\t{}:{}\t{}",
            h.workspace, h.timestamp, h.oid_short, h.path, h.line, h.ref_name
        );
        for sl in &h.snippet {
            let marker = if sl.is_match { ">" } else { " " };
            println!("  {marker} {:>6}\t{}", sl.line, sl.text);
        }
        println!();
    }

    println!("Next: maw ws recover --ref <ref> --show <path>");
    println!("      maw ws recover --ref <ref> --to <new-workspace>");
}

fn print_search_pretty(env: &RecoverSearchEnvelope, format: OutputFormat) {
    let use_color = format.should_use_color();

    if use_color {
        println!("\x1b[1mSearch recovery snapshots\x1b[0m");
    } else {
        println!("Search recovery snapshots");
    }

    println!("  Pattern:  {}", env.pattern);
    if let Some(ref ws) = env.workspace_filter {
        println!("  Workspace: {ws}");
    }
    if let Some(ref rf) = env.ref_filter {
        println!("  Ref:      {rf}");
    }

    let trunc = if env.truncated { " (truncated)" } else { "" };
    println!(
        "  Scanned:  {} ref(s)\n  Hits:     {}{}",
        env.scanned_refs, env.hit_count, trunc
    );
    println!();

    for h in &env.hits {
        if use_color {
            println!(
                "\x1b[33m{}\x1b[0m {} {}... {}:{}",
                h.workspace, h.timestamp, h.oid_short, h.path, h.line
            );
            println!("  \x1b[90mref: {}\x1b[0m", h.ref_name);
        } else {
            println!(
                "{} {} {}... {}:{}",
                h.workspace, h.timestamp, h.oid_short, h.path, h.line
            );
            println!("  ref: {}", h.ref_name);
        }

        for sl in &h.snippet {
            let marker = if sl.is_match { ">" } else { " " };
            if use_color && sl.is_match {
                println!("  {marker} \x1b[1m{:>6}\x1b[0m {}", sl.line, sl.text);
            } else {
                println!("  {marker} {:>6} {}", sl.line, sl.text);
            }
        }
        println!();
    }

    if use_color {
        println!("\x1b[90mNext: maw ws recover --ref <ref> --show <path>\x1b[0m");
        println!("\x1b[90m      maw ws recover --ref <ref> --to <new-workspace>\x1b[0m");
    } else {
        println!("Next: maw ws recover --ref <ref> --show <path>");
        println!("      maw ws recover --ref <ref> --to <new-workspace>");
    }
}

// ---------------------------------------------------------------------------
// Show destroy history for a specific workspace
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct RecoverShowEnvelope {
    workspace: String,
    records: Vec<DestroyRecord>,
    advice: Vec<String>,
}

pub fn show_workspace(name: &str, format: OutputFormat) -> Result<()> {
    validate_workspace_name(name)?;
    let root = repo_root()?;

    let record_files = destroy_record::list_record_files(&root, name)?;
    if record_files.is_empty() {
        // No destroy record — but there may be pinned recovery refs for this
        // workspace (migration / explicit pins). Surface those instead of
        // claiming there's nothing to recover (bn-sdv4).
        if let Ok(git_cwd) = super::git_cwd() {
            let mut refs = list_recovery_refs(&git_cwd).unwrap_or_default();
            refs.retain(|r| r.workspace == name);
            if !refs.is_empty() {
                refs.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
                return show_pinned_refs(name, &refs, format);
            }
        }
        bail!(
            "No destroy records or recovery refs found for workspace '{name}'.\n  \
             List recoverable snapshots: maw ws recover"
        );
    }

    let mut records = Vec::new();
    for filename in &record_files {
        let record = destroy_record::read_record(&root, name, filename)?;
        records.push(record);
    }

    match format {
        OutputFormat::Json => {
            let envelope = RecoverShowEnvelope {
                workspace: name.to_string(),
                records,
                advice: vec![
                    "Show file: maw ws recover <name> --show <path>".to_string(),
                    "Restore: maw ws recover <name> --to <new-name>".to_string(),
                ],
            };
            println!("{}", serde_json::to_string_pretty(&envelope)?);
        }
        OutputFormat::Text => print_show_text(name, &records),
        OutputFormat::Pretty => print_show_pretty(name, &records, format),
    }

    Ok(())
}

#[derive(Serialize)]
struct PinnedRefSummary {
    ref_name: String,
    timestamp: String,
    oid: String,
}

#[derive(Serialize)]
struct RecoverPinnedEnvelope {
    workspace: String,
    pinned_refs: Vec<PinnedRefSummary>,
    advice: Vec<String>,
}

/// Render the pinned recovery refs for a workspace that has no destroy record
/// (e.g. snapshots pinned by `maw migrate --allow-dirty`). Mirrors the
/// destroy-history view so the discoverability story is uniform (bn-sdv4).
fn show_pinned_refs(name: &str, refs: &[RecoveryRef], format: OutputFormat) -> Result<()> {
    let pinned: Vec<PinnedRefSummary> = refs
        .iter()
        .map(|r| PinnedRefSummary {
            ref_name: r.ref_name.clone(),
            timestamp: r.timestamp.clone(),
            oid: r.oid.clone(),
        })
        .collect();

    if format == OutputFormat::Json {
        let envelope = RecoverPinnedEnvelope {
            workspace: name.to_string(),
            pinned_refs: pinned,
            advice: vec![
                format!("Show file: maw ws recover {name} --show <path>"),
                format!("Restore file: maw ws recover {name} --restore-file <path>"),
                "Show file from a specific snapshot: maw ws recover --ref <ref> --show <path>"
                    .to_string(),
                format!("Restore latest: maw ws recover {name} --to <new-name>"),
                "Restore specific: maw ws recover --ref <ref> --to <new-name>".to_string(),
            ],
        };
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        let use_color = format.should_use_color();
        if use_color {
            println!(
                "\x1b[1mPinned recovery refs for '{name}' ({} ref(s)):\x1b[0m",
                pinned.len()
            );
        } else {
            println!(
                "Pinned recovery refs for '{name}' ({} ref(s)):",
                pinned.len()
            );
        }
        println!();
        println!(
            "(no destroy record — these are pinned snapshots, e.g. from `maw migrate --allow-dirty`)"
        );
        println!();
        for p in &pinned {
            println!("  {}", p.timestamp);
            println!("    Snapshot: {}...", &p.oid[..p.oid.len().min(12)]);
            println!("    Ref:      {}", p.ref_name);
        }
        println!();
        println!(
            "Next: maw ws recover {name} --show <path>            # show a file from the latest pinned snapshot"
        );
        println!(
            "      maw ws recover {name} --restore-file <path>    # restore a file into the default workspace"
        );
        println!(
            "      maw ws recover {name} --to <new-name>          # restore the latest pinned snapshot"
        );
        println!("      maw ws recover --ref <ref> --to <new-name>     # restore a specific one");
        println!(
            "      maw ws recover --ref <ref> --show <path>       # show one file from a snapshot"
        );
    }

    Ok(())
}

fn print_show_text(name: &str, records: &[DestroyRecord]) {
    println!(
        "Destroy history for workspace '{name}' ({} record(s)):",
        records.len()
    );
    println!();
    for (i, r) in records.iter().enumerate() {
        println!("--- Record {} ---", i + 1);
        println!("destroyed_at:  {}", r.destroyed_at);
        println!("capture_mode:  {}", r.capture_mode);
        println!("final_head:    {}", r.final_head);
        if let Some(ref oid) = r.snapshot_oid {
            println!("snapshot_oid:  {oid}");
        }
        if let Some(ref sref) = r.snapshot_ref {
            println!("snapshot_ref:  {sref}");
        }
        if let Some(ref href) = r.final_head_ref {
            println!("final_head_ref: {href}");
        }
        println!("base_epoch:    {}", r.base_epoch);
        println!("reason:        {:?}", r.destroy_reason);
        println!("tool_version:  {}", r.tool_version);
        if !r.dirty_files.is_empty() {
            println!("dirty_files ({}):", r.dirty_files.len());
            for f in &r.dirty_files {
                println!("  {f}");
            }
        }
        println!();
    }
    println!("Next: maw ws recover {name} --show <path>");
    println!("      maw ws recover {name} --to <new-name>");
}

fn print_show_pretty(name: &str, records: &[DestroyRecord], format: OutputFormat) {
    let use_color = format.should_use_color();

    if use_color {
        println!(
            "\x1b[1mDestroy history for '{}' ({} record(s)):\x1b[0m",
            name,
            records.len()
        );
    } else {
        println!(
            "Destroy history for '{}' ({} record(s)):",
            name,
            records.len()
        );
    }
    println!();

    for (i, r) in records.iter().enumerate() {
        let header = format!("Record {}", i + 1);
        if use_color {
            println!("  \x1b[1;33m{header}\x1b[0m");
        } else {
            println!("  {header}");
        }
        println!("    Destroyed:  {}", r.destroyed_at);
        println!("    Capture:    {}", r.capture_mode);
        println!("    Final HEAD: {}...", &r.final_head[..12]);
        if let Some(ref oid) = r.snapshot_oid {
            println!("    Snapshot:   {}...", &oid[..oid.len().min(12)]);
        }
        if let Some(ref sref) = r.snapshot_ref {
            println!("    Pin ref:    {sref}");
        }
        println!("    Epoch:      {}...", &r.base_epoch[..12]);
        println!("    Reason:     {:?}", r.destroy_reason);
        if !r.dirty_files.is_empty() {
            println!("    Dirty files ({}):", r.dirty_files.len());
            for f in &r.dirty_files {
                println!("      {f}");
            }
        }
        println!();
    }

    if use_color {
        println!("\x1b[90mNext: maw ws recover {name} --show <path>\x1b[0m");
        println!("\x1b[90m      maw ws recover {name} --to <new-name>\x1b[0m");
    } else {
        println!("Next: maw ws recover {name} --show <path>");
        println!("      maw ws recover {name} --to <new-name>");
    }
}

// ---------------------------------------------------------------------------
// Show a specific file from the snapshot
// ---------------------------------------------------------------------------

pub fn show_file_by_ref(recovery_ref: &str, path: &str) -> Result<()> {
    validate_recovery_ref(recovery_ref)?;
    validate_show_path(path)?;

    audit::log_audit(&AuditEvent::Show {
        ref_name: recovery_ref.to_string(),
        path: path.to_string(),
    });

    let git_cwd = super::git_cwd()?;
    let oid = resolve_ref_to_oid(&git_cwd, recovery_ref)?;
    show_file_at_oid(&git_cwd, &oid, path)
}

fn resolve_ref_to_oid(git_cwd: &Path, reference: &str) -> Result<String> {
    let repo = maw_git::GixRepo::open(git_cwd)
        .map_err(|e| anyhow::anyhow!("failed to open repo at {}: {e}", git_cwd.display()))?;
    let spec = format!("{reference}^{{commit}}");
    let oid = repo
        .rev_parse(&spec)
        .map_err(|e| anyhow::anyhow!("Failed to resolve recovery ref '{reference}': {e}"))?;
    Ok(oid.to_string())
}

/// Write the snapshot file at `oid:path` to stdout (binary-safe).
fn show_file_at_oid(git_cwd: &Path, oid: &str, path: &str) -> Result<()> {
    let repo = open_repo(git_cwd)?;
    let tree_oid = parse_oid(oid)?;
    let oid_short = &oid[..oid.len().min(12)];
    let Some((_mode, _blob_oid, content)) =
        repo.read_blob_at_path(tree_oid, path).map_err(|e| {
            anyhow::anyhow!("Failed to show file '{path}' from snapshot {oid_short}: {e}")
        })?
    else {
        bail!("Failed to show file '{path}' from snapshot {oid_short}: path not found");
    };
    std::io::stdout().write_all(&content)?;
    Ok(())
}

pub fn show_file(name: &str, path: &str) -> Result<()> {
    validate_workspace_name(name)?;
    validate_show_path(path)?;
    let root = repo_root()?;

    // Destroy record first, pinned recovery ref second (bn-2nhl).
    let snapshot = resolve_latest_snapshot(&root, name)?;
    let oid = snapshot.oid;

    // Log the show using the snapshot ref if available, otherwise the workspace name.
    audit::log_audit(&AuditEvent::Show {
        ref_name: snapshot.audit_ref,
        path: path.to_string(),
    });

    // Resolve <oid>:<path> via gix tree traversal.
    // Run from the git common dir (repo root) so the ref resolves.
    let git_cwd = super::git_cwd()?;
    let repo = open_repo(&git_cwd)?;
    let tree_oid = parse_oid(&oid)?;
    let Some((_mode, _blob_oid, content)) = repo
        .read_blob_at_path(tree_oid, path)
        .map_err(|e| anyhow::anyhow!("snapshot lookup failed: {e}"))?
    else {
        bail!(
            "File '{path}' not found in snapshot {oid_short} for workspace '{name}'.\n  \
             List dirty files: maw ws recover {name}",
            oid_short = &oid[..oid.len().min(12)],
        );
    };

    // Write raw content to stdout (binary-safe).
    std::io::stdout()
        .write_all(&content)
        .context("write to stdout")?;

    Ok(())
}

/// Validate the `--show` path argument against directory traversal.
///
/// The lexical rules live in `maw_core::model::path_safety` (bn-2wav), where
/// they are proven with Kani and exhaustive enumeration.
fn validate_show_path(path: &str) -> Result<()> {
    maw_core::model::path_safety::validate_show_path(path).map_err(|e| anyhow::anyhow!("{e}"))
}

// ---------------------------------------------------------------------------
// Restore a single file from a snapshot into the default workspace
// ---------------------------------------------------------------------------

/// One entry resolved from the tree at a snapshot commit OID.
///
/// `mode` mirrors the `git ls-tree` mode string (`"100644"`, `"100755"`,
/// `"120000"`, ...) so it can be passed straight to [`write_with_mode`].
struct LsTreeEntry {
    mode: String,
    oid: String,
}

/// Look up `path` in the tree at `commit_oid`. Returns `None` if missing or
/// when the entry is a tree / submodule.
fn ls_tree_entry(git_cwd: &Path, commit_oid: &str, path: &str) -> Result<Option<LsTreeEntry>> {
    let repo = open_repo(git_cwd)?;
    let tree_oid = parse_oid(commit_oid)?;
    let Some((mode, oid)) = repo
        .find_entry_at_path(tree_oid, path)
        .map_err(|e| anyhow::anyhow!("find_entry_at_path failed: {e}"))?
    else {
        return Ok(None);
    };
    let mode_str = match mode {
        EntryMode::Blob => "100644",
        EntryMode::BlobExecutable => "100755",
        EntryMode::Link => "120000",
        // Restoring a directory or submodule via --restore-file isn't meaningful.
        EntryMode::Tree | EntryMode::Commit => return Ok(None),
    };
    Ok(Some(LsTreeEntry {
        mode: mode_str.to_owned(),
        oid: oid.to_string(),
    }))
}

/// Read the raw bytes of a blob (replaces `git cat-file blob <oid>`).
fn cat_file_blob(git_cwd: &Path, blob_oid: &str) -> Result<Vec<u8>> {
    let repo = open_repo(git_cwd)?;
    let oid = parse_oid(blob_oid)?;
    repo.read_blob(oid)
        .map_err(|e| anyhow::anyhow!("read_blob failed: {e}"))
}

/// Smudge-side materialization for `--restore-file` (bn-1ero).
///
/// `restore_file_at_oid` writes a single snapshot blob straight into the
/// default workspace's worktree, bypassing `checkout_tree` (and its LFS
/// smudge post-pass entirely) — so an LFS-tracked path was always restored
/// as 129-byte pointer text, never the real content, even when the object
/// sat right there in the local LFS store.
///
/// If `content` looks like an LFS pointer, resolve it against the local
/// object store (shared at the git *common* dir — see the fix in
/// `maw-git/src/checkout_impl.rs` for why `common_dir`, not `git_dir`,
/// matters for any non-default workspace). Falls back to leaving the
/// pointer bytes untouched — with a warning on stderr — when the object
/// cannot be resolved (missing from the store, unreadable, or the store
/// itself can't be opened), so recovery never silently claims success while
/// producing a stub file.
#[cfg(feature = "lfs")]
fn maybe_smudge(
    git_cwd: &Path,
    snapshot_oid: &str,
    path: &str,
    mode: &str,
    content: Vec<u8>,
) -> Vec<u8> {
    if mode == "120000" || maw_lfs::git_lfs_decode(&content).is_none() {
        return content;
    }

    let Ok(repo) = open_repo(git_cwd) else {
        return content;
    };
    // A pointer-shaped regular file is still a regular file. Only smudge when
    // the snapshot's own attributes mark this exact path as LFS-tracked.
    let attrs = repo.load_gitattributes_at_commit(snapshot_oid);
    match super::lfs_materialize::smudge_content(&repo, attrs.as_ref(), path, &content) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => content,
        Err(reason) => {
            eprintln!(
                "WARNING: {reason} for '{path}' — restoring pointer text instead of content.\n  \
                 Fetch the object into the local store, then re-run recover."
            );
            content
        }
    }
}

/// Non-LFS builds: no smudge path exists, so restore verbatim (identity),
/// matching `GitRepo::write_blob_with_path`'s default (non-LFS) behavior.
#[cfg(not(feature = "lfs"))]
fn maybe_smudge(
    _git_cwd: &Path,
    _snapshot_oid: &str,
    _path: &str,
    _mode: &str,
    content: Vec<u8>,
) -> Vec<u8> {
    content
}

/// Resolve a restore destination without following any parent symlink.
///
/// `validate_show_path` blocks lexical traversal. This check contains the
/// filesystem path too: an untracked `dir -> /outside` symlink must not turn
/// `--restore-file dir/file` into an out-of-workspace write.
fn checked_restore_destination(default_ws: &Path, path: &str) -> Result<std::path::PathBuf> {
    use std::path::Component;

    let mut destination = default_ws.to_path_buf();
    // Lexical half (proven in maw_core::model::path_safety, bn-2wav): every
    // component is Normal or CurDir and at least one is Normal.
    if !maw_core::model::path_safety::is_contained_relative_path(Path::new(path)) {
        bail!("Refusing unsafe restore path '{path}': path must stay inside the default workspace");
    }

    let components: Vec<_> = Path::new(path)
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            unreachable!("validated above")
        };
        destination.push(name);
        if index + 1 == components.len() {
            break;
        }
        match destination.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!(
                    "Refusing restore path '{path}': parent '{}' is a symlink. No files were changed.",
                    destination.display()
                );
            }
            Ok(metadata) if !metadata.is_dir() => {
                bail!(
                    "Refusing restore path '{path}': parent '{}' is not a directory. No files were changed.",
                    destination.display()
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect restore parent {}", destination.display()));
            }
        }
    }

    Ok(destination)
}

/// List blob/symlink paths reachable from `oid`. Used for the
/// "available paths" hint when `--restore-file` cannot find the target.
fn ls_tree_paths(git_cwd: &Path, oid: &str) -> Result<Vec<String>> {
    let repo = open_repo(git_cwd)?;
    let tree_oid = parse_oid(oid)?;
    let entries = repo
        .walk_tree_blob_paths(tree_oid)
        .map_err(|e| anyhow::anyhow!("walk_tree_blob_paths failed: {e}"))?;
    Ok(entries.into_iter().map(|e| e.path).collect())
}

/// Check whether the destination has uncommitted changes affecting `path`.
fn dest_has_uncommitted(default_ws: &Path, path: &str) -> Result<bool> {
    let repo = open_repo(default_ws)?;
    // HEAD→worktree (incl. staged): `git status --porcelain` reports staged
    // changes too, so the plain index→worktree `status()` would under-report
    // and let `--restore-file` clobber staged work without `--force`.
    let entries = repo
        .status_head_to_worktree()
        .map_err(|e| anyhow::anyhow!("status failed: {e}"))?;
    // Match git's `git status --porcelain -- <path>` semantics: a path is
    // "uncommitted" if it appears in status output exactly, or if a directory
    // path was requested and any tracked file under it has changes.
    let path_has_trailing = path.ends_with('/');
    let dir_prefix = if path_has_trailing {
        path.to_string()
    } else {
        format!("{path}/")
    };
    // bn-1eg2u: a restore may have to remove a file or symlink that sits
    // where one of the path's parent directories goes; that entry must be
    // clean too.
    let path = path.trim_end_matches('/');
    Ok(entries.iter().any(|e| {
        let status_path = e.path.trim_end_matches('/');
        e.path == path
            || e.path.starts_with(&dir_prefix)
            || path
                .strip_prefix(status_path)
                .is_some_and(|rest| rest.starts_with('/'))
    }))
}

#[cfg(unix)]
fn write_with_mode(dest: &Path, content: &[u8], mode: &str) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    if mode == "120000" {
        // Symlink: blob content is the target path.
        use std::os::unix::ffi::OsStrExt as _;

        let target = std::ffi::OsStr::from_bytes(content);
        if dest.exists() || dest.symlink_metadata().is_ok() {
            std::fs::remove_file(dest)
                .with_context(|| format!("remove existing {}", dest.display()))?;
        }
        std::os::unix::fs::symlink(target, dest)
            .with_context(|| format!("create symlink {}", dest.display()))?;
        return Ok(());
    }

    // Replace the directory entry before opening it. Truncating an existing
    // regular file would also follow a hardlink and overwrite its other name.
    // `create_new` makes the final absent-check and creation atomic, so a
    // concurrently inserted symlink or hardlink fails closed with EEXIST.
    if dest.symlink_metadata().is_ok() {
        std::fs::remove_file(dest)
            .with_context(|| format!("remove existing file {}", dest.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("create {} without following links", dest.display()))?;
    file.write_all(content)
        .with_context(|| format!("write to {}", dest.display()))?;

    let perm_bits: u32 = if mode == "100755" { 0o755 } else { 0o644 };
    let perms = std::fs::Permissions::from_mode(perm_bits);
    file.set_permissions(perms)
        .with_context(|| format!("set permissions on {}", dest.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_with_mode(dest: &Path, content: &[u8], _mode: &str) -> Result<()> {
    use std::io::Write as _;

    if dest.symlink_metadata().is_ok() {
        std::fs::remove_file(dest)
            .with_context(|| format!("remove existing file {}", dest.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("create {} without following links", dest.display()))?;
    file.write_all(content)
        .with_context(|| format!("write to {}", dest.display()))?;
    Ok(())
}

/// The blob/symlink entries `path` names in snapshot `oid`, as
/// `(path, entry)`: the entry itself, or every one under it when `path` is a
/// directory in the snapshot (bn-1eg2u). Empty if `path` is absent.
fn snapshot_entries_at(
    git_cwd: &Path,
    oid: &str,
    path: &str,
) -> Result<(bool, Vec<(String, LsTreeEntry)>)> {
    if let Some(entry) = ls_tree_entry(git_cwd, oid, path)? {
        return Ok((false, vec![(path.to_owned(), entry)]));
    }
    let repo = open_repo(git_cwd)?;
    let Some((EntryMode::Tree, tree_oid)) = repo
        .find_entry_at_path(parse_oid(oid)?, path)
        .map_err(|e| anyhow::anyhow!("find_entry_at_path failed: {e}"))?
    else {
        return Ok((false, Vec::new()));
    };
    let blobs = repo
        .walk_tree_blob_paths(tree_oid)
        .map_err(|e| anyhow::anyhow!("walk_tree_blob_paths failed: {e}"))?;
    let entries = blobs
        .into_iter()
        .filter_map(|b| {
            let mode = match b.mode {
                EntryMode::Blob => "100644",
                EntryMode::BlobExecutable => "100755",
                EntryMode::Link => "120000",
                EntryMode::Tree | EntryMode::Commit => return None,
            };
            Some((
                format!("{path}/{}", b.path),
                LsTreeEntry {
                    mode: mode.to_owned(),
                    oid: b.oid.to_string(),
                },
            ))
        })
        .collect();
    Ok((true, entries))
}

/// What stands in the way of writing `entries` into `default_ws`
/// (bn-1eg2u): a file or symlink where a parent directory of an entry goes,
/// or a real directory where an entry's file goes — e.g. the merged file `p`
/// when the user's directory `p/` is restored, or the merged directory `d/`
/// when the user's file `d` is. Deduplicated, top-most first.
fn restore_blockers(default_ws: &Path, entries: &[(String, LsTreeEntry)]) -> Result<Vec<String>> {
    let mut blockers: Vec<String> = Vec::new();
    for (path, _) in entries {
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for end in 1..=components.len() {
            let rel = components[..end].join("/");
            let meta = match default_ws.join(&rel).symlink_metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => {
                    return Err(e).with_context(|| format!("inspect restore path '{rel}'"));
                }
            };
            let is_last = end == components.len();
            let blocking = if is_last {
                meta.is_dir()
            } else {
                !meta.is_dir()
            };
            if blocking {
                blockers.push(rel);
                break;
            }
        }
    }
    blockers.sort();
    blockers.dedup();
    Ok(blockers)
}

/// Refuse to remove a blocker that holds anything but committed content
/// (bn-1eg2u): every file or symlink it is, or has under it, must be tracked
/// in HEAD. Its uncommitted changes were already refused by
/// [`dest_has_uncommitted`]; this catches untracked-but-ignored entries,
/// which status does not report. `--force` skips that check, but never the
/// symlink rule: a symlink in the way is replaced only when it is exactly
/// the committed symlink (an untracked one may point outside the workspace,
/// and the restore refuses to have anything to do with it).
fn check_blockers_removable(default_ws: &Path, blockers: &[String], force: bool) -> Result<()> {
    let repo = open_repo(default_ws)?;
    let head = repo.rev_parse("HEAD").ok();
    let tracked = |rel: &str| {
        head.is_some_and(|h| {
            matches!(
                repo.find_entry_at_path(h, rel),
                Ok(Some((mode, _))) if mode != EntryMode::Tree
            )
        })
    };
    for blocker in blockers {
        let mut stack = vec![blocker.clone()];
        while let Some(rel) = stack.pop() {
            let full = default_ws.join(&rel);
            let meta = full
                .symlink_metadata()
                .with_context(|| format!("inspect {}", full.display()))?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&full)
                    .with_context(|| format!("read symlink {}", full.display()))?;
                let committed = head
                    .and_then(|h| repo.read_blob_at_path(h, &rel).ok().flatten())
                    .is_some_and(|(mode, _, content)| {
                        mode == EntryMode::Link && symlink_target_bytes(&target) == content
                    });
                if !committed {
                    bail!(
                        "Refusing restore path '{rel}': '{}' is a symlink that is not committed \
                         content. No files were changed.",
                        full.display()
                    );
                }
            } else if meta.is_dir() {
                for child in std::fs::read_dir(&full)
                    .with_context(|| format!("read directory {}", full.display()))?
                {
                    let child = child.with_context(|| format!("read {}", full.display()))?;
                    let Some(name) = child.file_name().to_str().map(str::to_owned) else {
                        bail!(
                            "Refusing to remove '{blocker}': it holds a non-UTF-8 name. No files were changed."
                        );
                    };
                    stack.push(format!("{rel}/{name}"));
                }
            } else if !force && !tracked(&rel) {
                bail!(
                    "Refusing to remove '{blocker}' to make room for the restore: '{rel}' is not \
                     committed content (untracked or ignored). No files were changed.\n  \
                     Move it aside, or re-run with --force to remove it."
                );
            }
        }
    }
    Ok(())
}

/// A symlink's target as the raw bytes git stores for it.
#[cfg(unix)]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().replace('\\', "/").into_bytes()
}

/// Remove the restore blockers found by [`restore_blockers`], never
/// following a symlink.
fn remove_blockers(default_ws: &Path, blockers: &[String]) -> Result<()> {
    for blocker in blockers {
        let full = default_ws.join(blocker);
        let meta = full
            .symlink_metadata()
            .with_context(|| format!("inspect {}", full.display()))?;
        if meta.is_dir() {
            std::fs::remove_dir_all(&full)
                .with_context(|| format!("remove directory {}", full.display()))?;
        } else {
            std::fs::remove_file(&full).with_context(|| format!("remove {}", full.display()))?;
        }
    }
    Ok(())
}

/// Restore a file, symlink or whole directory (bn-1eg2u) from snapshot `oid`
/// into the default workspace's worktree. A file or directory of the other
/// kind in the way is replaced when it holds only committed content (any
/// content with `--force`).
fn restore_file_at_oid(
    git_cwd: &Path,
    default_ws: &Path,
    oid: &str,
    path: &str,
    force: bool,
    audit_ref: &str,
) -> Result<()> {
    let path = path.trim_end_matches('/');
    let (is_dir, entries) = snapshot_entries_at(git_cwd, oid, path)?;
    if entries.is_empty() {
        let oid_short = &oid[..oid.len().min(12)];
        // Best-effort hint: list paths in the snapshot, or suggest --search.
        match ls_tree_paths(git_cwd, oid) {
            Ok(mut listed) if !listed.is_empty() => {
                listed.sort();
                let preview: Vec<String> = listed.iter().take(20).cloned().collect();
                let suffix = if listed.len() > preview.len() {
                    format!("\n  ... and {} more", listed.len() - preview.len())
                } else {
                    String::new()
                };
                bail!(
                    "Path '{path}' not found in snapshot {oid_short}.\n  \
                     Available paths in snapshot:\n  {}{suffix}\n  \
                     Or search across snapshots: maw ws recover --search <pattern>",
                    preview.join("\n  "),
                )
            }
            _ => bail!(
                "Path '{path}' not found in snapshot {oid_short}.\n  \
                 Search across snapshots: maw ws recover --search <pattern>"
            ),
        }
    }

    if !force && dest_has_uncommitted(default_ws, path)? {
        bail!(
            "Refusing to overwrite '{path}' — destination has uncommitted changes.\n  \
             Re-run with --force to overwrite, or commit/stash first."
        );
    }

    // Read (and smudge) everything before touching the worktree.
    let mut contents = Vec::with_capacity(entries.len());
    for (entry_path, entry) in &entries {
        let content = cat_file_blob(git_cwd, &entry.oid)?;
        contents.push(maybe_smudge(git_cwd, oid, entry_path, &entry.mode, content));
    }

    let blockers = restore_blockers(default_ws, &entries)?;
    check_blockers_removable(default_ws, &blockers, force)?;
    if !force {
        // Status omits ignored files. Check existing leaf destinations too,
        // before removing blockers or writing any part of a directory.
        let mut leaves = Vec::new();
        for (entry_path, _) in &entries {
            if blockers
                .iter()
                .any(|b| Path::new(entry_path).starts_with(b))
            {
                continue;
            }
            match default_ws.join(entry_path).symlink_metadata() {
                Ok(_) => leaves.push(entry_path.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("inspect restore destination"),
            }
        }
        check_blockers_removable(default_ws, &leaves, false)?;
    }
    remove_blockers(default_ws, &blockers)?;

    for ((entry_path, entry), content) in entries.iter().zip(contents) {
        let dest = checked_restore_destination(default_ws, entry_path)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir for {}", dest.display()))?;
        }
        write_with_mode(&dest, &content, &entry.mode)?;
    }

    audit::log_audit(&AuditEvent::Show {
        ref_name: audit_ref.to_string(),
        path: path.to_string(),
    });

    let oid_short = &oid[..oid.len().min(12)];
    if is_dir {
        println!(
            "restored: {path}/ ({} file(s)) from {oid_short}",
            entries.len()
        );
    } else {
        println!("restored: {path} from {oid_short}");
    }
    for blocker in &blockers {
        println!("  replaced: {blocker} (it was in the way)");
    }
    if is_dir || !blockers.is_empty() {
        println!("Next: maw exec default -- git status -- {path}  # review before commit");
    } else {
        println!("Next: maw exec default -- git diff {path}  # review before commit");
    }
    Ok(())
}

/// `maw ws recover --ref <recovery-ref> --restore-file <path>`.
pub fn restore_file_by_ref(recovery_ref: &str, path: &str, force: bool) -> Result<()> {
    validate_recovery_ref(recovery_ref)?;
    validate_show_path(path)?;

    let git_cwd = super::git_cwd()?;
    let default_ws = default_workspace_worktree()?;
    let oid = resolve_ref_to_oid(&git_cwd, recovery_ref)?;
    restore_file_at_oid(&git_cwd, &default_ws, &oid, path, force, recovery_ref)
}

/// `maw ws recover <name> --restore-file <path>` (latest destroy snapshot, or
/// the latest pinned recovery ref when there is no destroy record).
pub fn restore_file(name: &str, path: &str, force: bool) -> Result<()> {
    validate_workspace_name(name)?;
    validate_show_path(path)?;
    let root = repo_root()?;

    let snapshot = resolve_latest_snapshot(&root, name)?;

    let git_cwd = super::git_cwd()?;
    let default_ws = default_workspace_worktree()?;

    restore_file_at_oid(
        &git_cwd,
        &default_ws,
        &snapshot.oid,
        path,
        force,
        &snapshot.audit_ref,
    )
}

/// Worktree `--restore-file` writes into: the DEFAULT workspace.
///
/// Layout-aware — in the consolidated layout the default workspace IS the repo
/// root. Resolving it as `<workspaces-dir>/default` (as this did before
/// bn-2nhl) made every `maw ws recover ... --restore-file` fail with "Default
/// workspace not found at <root>/.maw/workspaces/default", including the exact
/// command the bn-1xmk dirty-trunk warning prints.
fn default_workspace_worktree() -> Result<std::path::PathBuf> {
    let default_ws = super::default_workspace_path()?;
    if !default_ws.exists() {
        bail!(
            "Default workspace not found at {}.\n  \
             --restore-file writes into the default workspace's worktree.",
            default_ws.display()
        );
    }
    Ok(default_ws)
}

/// The snapshot `maw ws recover <name> ...` should read from, resolved from
/// either a destroy record or a pinned recovery ref.
struct ResolvedSnapshot {
    /// Commit OID holding the recoverable tree.
    oid: String,
    /// Ref name (or `(workspace:<name>)` placeholder) recorded in the audit log.
    audit_ref: String,
    /// How many files the snapshot preserves, for the human-facing summary.
    dirty_count: usize,
}

/// Resolve the latest snapshot for workspace `name`, preferring a destroy
/// record (richer metadata) and falling back to the newest pinned recovery ref.
///
/// The fallback is what makes the `SOURCE=pinned` rows in `maw ws recover`
/// actionable: those workspaces (a dirty-trunk merge preserve, `maw migrate
/// --allow-dirty`, an explicit pin) have snapshots but no destroy record, so a
/// record-only lookup rejected them with "No destroy records found for
/// workspace '<name>'" even though the listing had just advertised
/// `--show`/`--restore-file`/`--to` for that very row (bn-2nhl).
fn resolve_latest_snapshot(root: &Path, name: &str) -> Result<ResolvedSnapshot> {
    if let Some(record) = destroy_record::read_latest_record(root, name)? {
        let dirty_count = record.dirty_files.len();
        let audit_ref = record
            .snapshot_ref
            .clone()
            .unwrap_or_else(|| format!("(workspace:{name})"));
        return Ok(ResolvedSnapshot {
            oid: resolve_recoverable_oid(&record)?,
            audit_ref,
            dirty_count,
        });
    }

    let git_cwd = super::git_cwd()?;
    let mut refs = list_recovery_refs(&git_cwd)?;
    refs.retain(|r| r.workspace == name);
    refs.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    let Some(latest) = refs.pop() else {
        bail!(
            "No destroy records or recovery refs found for workspace '{name}'.\n  \
             List recoverable snapshots: maw ws recover"
        );
    };

    let dirty_count = pinned_snapshot_dirty_count(&git_cwd, &latest.oid);
    Ok(ResolvedSnapshot {
        oid: latest.oid,
        audit_ref: latest.ref_name,
        dirty_count,
    })
}

/// Resolve the OID to use for file retrieval from a destroy record.
///
/// For `DirtySnapshot` mode, uses the snapshot OID (the stash commit).
/// For `HeadOnly` mode, uses the final HEAD.
/// For `None` mode, fails — nothing was captured.
fn resolve_recoverable_oid(record: &DestroyRecord) -> Result<String> {
    match record.capture_mode {
        RecordCaptureMode::DirtySnapshot => record
            .snapshot_oid
            .clone()
            .context("destroy record has dirty_snapshot mode but no snapshot_oid"),
        RecordCaptureMode::HeadOnly => Ok(record.final_head.clone()),
        RecordCaptureMode::None => bail!(
            "No snapshot was captured for this workspace (capture_mode=none).\n  \
             The workspace was clean at its epoch when destroyed."
        ),
    }
}

// ---------------------------------------------------------------------------
// Restore snapshot to a new workspace
// ---------------------------------------------------------------------------

/// After materializing a workspace from a snapshot, scan for LFS-tracked
/// paths that are still pointer text on disk — meaning `checkout_tree`'s
/// smudge post-pass could not resolve them because the object is not in the
/// local LFS store — and print one warning per path (bn-1ero).
///
/// `checkout_tree` itself only logs this via `tracing::warn!`, which is
/// invisible in normal CLI usage: maw installs no tracing subscriber unless
/// `OTEL_EXPORTER_OTLP_ENDPOINT` is set (see `telemetry.rs`), so without this
/// a `recover --to` that silently leaves pointer stubs on disk gives the
/// user no indication anything is missing. This is a read-only audit pass —
/// it does not rewrite anything the smudge pass already decided.
#[cfg(feature = "lfs")]
fn warn_unresolved_lfs_pointers(git_cwd: &Path, ws_path: &Path, oid: &str) {
    let Ok(paths) = ls_tree_paths(git_cwd, oid) else {
        return;
    };
    let Ok(repo) = open_repo(ws_path) else {
        return;
    };
    let Ok(store) = maw_lfs::Store::open(repo.common_dir()) else {
        return;
    };
    for path in paths {
        let full = ws_path.join(&path);
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        // bn-hcbc8: same decode and availability rules as `git lfs smudge`.
        if let Ok(maw_lfs::SmudgeSource::Unavailable { reason, .. }) = store.open_for_smudge(&bytes)
        {
            eprintln!(
                "WARNING: '{path}' is LFS-tracked but {reason} — restored as pointer \
                 text, not content.\n  \
                 Fetch the object (e.g. `git lfs pull`) into the store, then re-run recover."
            );
        }
    }
}

#[cfg(not(feature = "lfs"))]
fn warn_unresolved_lfs_pointers(_git_cwd: &Path, _ws_path: &Path, _oid: &str) {}

pub fn restore_ref_to(recovery_ref: &str, new_name: &str) -> Result<()> {
    validate_recovery_ref(recovery_ref)?;
    validate_workspace_name(new_name)?;
    // bn-asqh7: refuse reserved names (e.g. `undo`) before the audit entry
    // or anything else is written; `create` re-checks.
    maw_core::model::types::WorkspaceId::new_for_create(new_name)
        .map_err(|e| anyhow::anyhow!("Invalid workspace name: {e}"))?;
    require_config_for_restore_to()?;

    audit::log_audit(&AuditEvent::Restore {
        ref_name: recovery_ref.to_string(),
        new_workspace: new_name.to_string(),
    });

    let git_cwd = super::git_cwd()?;
    let oid = resolve_ref_to_oid(&git_cwd, recovery_ref)?;

    // Create new workspace (empty) and then populate it from the snapshot tree.
    super::create::create(new_name, None, None, false, None, None)?;
    let new_path = workspace_path(new_name)?;

    if let Err(e) = populate_from_snapshot(&new_path, &oid) {
        eprintln!("Populate failed, rolling back workspace '{new_name}': {e:#}");
        if let Err(cleanup_err) = super::create::destroy(new_name, false, true, None) {
            eprintln!(
                "WARNING: rollback destroy also failed: {cleanup_err:#}\n  \
                 Manual cleanup may be needed: maw ws destroy {new_name} --force"
            );
        }
        return Err(e).context("Failed to populate workspace from snapshot");
    }
    warn_unresolved_lfs_pointers(&git_cwd, &new_path, &oid);

    println!(
        "Restored snapshot {oid_short} to workspace '{new_name}'.",
        oid_short = &oid[..oid.len().min(12)]
    );
    println!("Next: maw exec {new_name} -- git status");

    Ok(())
}

pub fn restore_to(name: &str, new_name: &str) -> Result<()> {
    maw::fp!("FP_RECOVER_BEFORE_RESTORE")?;
    validate_workspace_name(name)?;
    validate_workspace_name(new_name)?;
    // bn-asqh7: refuse reserved names (e.g. `undo`) before the audit entry
    // or anything else is written; `create` re-checks.
    maw_core::model::types::WorkspaceId::new_for_create(new_name)
        .map_err(|e| anyhow::anyhow!("Invalid workspace name: {e}"))?;
    require_config_for_restore_to()?;

    audit::log_audit(&AuditEvent::Restore {
        ref_name: format!("(workspace:{name})"),
        new_workspace: new_name.to_string(),
    });

    let root = repo_root()?;

    // Check that the destination doesn't already exist
    let dest_path = workspace_path(new_name)?;
    if dest_path.exists() {
        bail!(
            "Workspace '{new_name}' already exists at {}.\n  \
             Choose a different name.",
            dest_path.display()
        );
    }

    // Check that the source name isn't an active workspace
    // (it's fine if a destroyed workspace has the same name as a live one —
    // the user asked to restore it to a *different* name)

    // Prefer a destroy record (richer metadata). If there is none, fall back
    // to the latest pinned recovery ref for this workspace — that's how
    // `maw migrate --allow-dirty` snapshots are reachable via the friendly
    // path (bn-sdv4) rather than the undocumented `--ref` form.
    let ResolvedSnapshot {
        oid, dirty_count, ..
    } = resolve_latest_snapshot(&root, name)?;
    let git_cwd = super::git_cwd()?;

    // Step 1: Create the new workspace via the standard create path
    println!("Creating workspace '{new_name}' from snapshot of '{name}'...");
    super::create::create(new_name, None, None, false, None, None)?;

    // Step 2: Populate from the snapshot using git read-tree + checkout-index
    let new_ws_path = workspace_path(new_name)?;
    if let Err(e) = populate_from_snapshot(&new_ws_path, &oid) {
        eprintln!("Populate failed, rolling back workspace '{new_name}': {e:#}");
        if let Err(cleanup_err) = super::create::destroy(new_name, false, true, None) {
            eprintln!(
                "WARNING: rollback destroy also failed: {cleanup_err:#}\n  \
                 Manual cleanup may be needed: maw ws destroy {new_name} --force"
            );
        }
        return Err(e).context("Failed to populate workspace from snapshot");
    }
    warn_unresolved_lfs_pointers(&git_cwd, &new_ws_path, &oid);

    println!();
    println!("Restored snapshot of '{name}' into workspace '{new_name}'.");
    println!();
    println!("  Snapshot:  {}...", &oid[..oid.len().min(12)]);
    println!("  Path:      {}/", new_ws_path.display());
    if dirty_count > 0 {
        println!("  Recovered: {dirty_count} dirty file(s)");
    }
    println!();
    println!("Next: maw exec {new_name} -- git status");
    println!("      maw exec {new_name} -- git diff");

    Ok(())
}

/// `--to` creates a workspace, and create's base-epoch resync reads (and may
/// rewrite the epoch toward) the configured branch, so an invalid `.maw.toml`
/// refuses — before the audit log records a restore, and naming the command
/// the user ran rather than `maw ws create` (bn-15ebo). Nothing is lost: the
/// snapshot stays pinned and the read-only recovery paths keep working.
fn require_config_for_restore_to() -> Result<()> {
    let root = repo_root()?;
    super::MawConfig::require(&root, "maw ws recover --to").map_err(|e| {
        anyhow::anyhow!(
            "{e:#}\n  Nothing was changed and the snapshot stays pinned; \
             `maw ws recover <name> --show <path>` and `--search` still work."
        )
    })?;
    Ok(())
}

/// Populate a workspace from a snapshot OID.
///
/// Restores the workspace to the exact snapshot commit with tracked index +
/// working tree state, so recovered files are not left as untracked dirtiness.
///
/// Equivalent to `git checkout --detach <oid>`: writes the snapshot tree into
/// the worktree (and index), then points HEAD at the snapshot commit so the
/// workspace is detached at the exact recovered revision.
///
/// bn-3ppf lock audit: runs without the epoch lock, but only ever on the
/// workspace `maw ws recover --to` has just created (the name must not already
/// exist), so no other maw process holds or CASes this HEAD.
fn populate_from_snapshot(ws_path: &std::path::Path, oid: &str) -> Result<()> {
    let repo = open_repo(ws_path)?;
    let target = parse_oid(oid)?;
    repo.checkout_tree(target, ws_path)
        .map_err(|e| anyhow::anyhow!("checkout_tree {oid} failed: {e}"))?;
    repo.set_head(target)
        .map_err(|e| anyhow::anyhow!("set_head {oid} failed: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Dangling snapshot detection and cleanup
// ---------------------------------------------------------------------------

/// A snapshot ref that is no longer needed (the workspace was destroyed
/// or the recovery point has been superseded by newer ones).
#[derive(Clone, Debug, Serialize)]
pub struct DanglingSnapshot {
    /// The full ref name (e.g. `refs/manifold/recovery/alice/2025-01-01T00-00-00Z`).
    pub ref_name: String,
    /// The workspace this ref belongs to.
    pub workspace: String,
    /// The timestamp suffix from the ref name.
    pub timestamp: String,
    /// The OID the ref points to.
    pub oid: String,
    /// Why this ref is considered dangling.
    pub reason: DanglingReason,
}

/// Reason a snapshot ref is considered dangling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DanglingReason {
    /// The workspace no longer exists (successfully destroyed).
    WorkspaceDestroyed,
    /// There is a newer recovery snapshot of the workspace, and that or a branch
    /// contains this one (bn-2rwzt).
    SupersededByNewer,
}

/// Detect dangling snapshot refs.
///
/// A snapshot ref is "dangling" if:
/// - It exists under `refs/manifold/recovery/<workspace>/`
/// - The workspace it belongs to no longer exists (destroyed successfully), OR
/// - The workspace has multiple recovery refs and this one is superseded by
///   newer snapshots (not the most recent for that workspace).
///
/// Newer is not enough for the latter: it has to contain this one. The commit a
/// workspace started from, or the last one of an earlier workspace of that name,
/// is in no later snapshot.
///
/// Safety: never marks a ref as dangling if:
/// - It has commits that no newer ref and no branch has (unless the workspace
///   is gone: then as [`DanglingReason::WorkspaceDestroyed`], for `--all`)
/// - The workspace still exists and has uncommitted work
/// - The snapshot is the only recovery point for that workspace
/// - There's an active merge in progress referencing it
pub fn find_dangling_snapshots(root: &Path) -> Result<Vec<DanglingSnapshot>> {
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let default_ws = flavor.default_target_path(root, "default");
    let git_cwd = if default_ws.exists() {
        default_ws
    } else {
        root.to_path_buf()
    };
    let refs = list_recovery_refs(&git_cwd)?;

    if refs.is_empty() {
        return Ok(vec![]);
    }

    // Gather set of active workspace names (directories under ws/).
    let active_workspaces = list_active_workspace_names(root);

    // Check for an active merge in progress.
    let merge_workspaces = active_merge_workspaces(root);

    // Group refs by workspace name.
    let mut by_workspace: HashMap<String, Vec<RecoveryRef>> = HashMap::new();
    for r in &refs {
        by_workspace
            .entry(r.workspace.clone())
            .or_default()
            .push(r.clone());
    }

    let mut dangling = Vec::new();
    let repo = open_repo(&git_cwd)?;

    for (ws_name, mut ws_refs) in by_workspace {
        // Sort by timestamp (ascending) so last element is the most recent.
        ws_refs.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));

        let ws_exists = active_workspaces.contains(&ws_name);
        let ws_in_merge = merge_workspaces.contains(&ws_name);

        if ws_in_merge {
            // Safety: never GC refs for a workspace involved in an active merge.
            continue;
        }

        if ws_exists {
            // Workspace still exists. Only mark older refs as superseded
            // if there are multiple recovery points.
            if ws_refs.len() <= 1 {
                continue;
            }
            // Keep the most recent, mark older ones as superseded.
            for r in superseded(&repo, &ws_refs) {
                dangling.push(DanglingSnapshot {
                    ref_name: r.ref_name.clone(),
                    workspace: r.workspace.clone(),
                    timestamp: r.timestamp.clone(),
                    oid: r.oid.clone(),
                    reason: DanglingReason::SupersededByNewer,
                });
            }
        } else {
            // Workspace was destroyed. All refs for it are dangling UNLESS
            // it's the only recovery point (we always keep at least the
            // most recent one to allow future recovery).
            if ws_refs.len() == 1 {
                // Only one ref — keep it as the sole recovery point.
                continue;
            }
            // Mark all except the most recent as dangling (destroyed + superseded).
            // The most recent one is also dangling (workspace gone), but we
            // keep it for safety unless the user explicitly GCs.
            let old: HashSet<&str> = superseded(&repo, &ws_refs)
                .iter()
                .map(|r| r.ref_name.as_str())
                .collect();
            for r in &ws_refs {
                dangling.push(DanglingSnapshot {
                    ref_name: r.ref_name.clone(),
                    workspace: r.workspace.clone(),
                    timestamp: r.timestamp.clone(),
                    oid: r.oid.clone(),
                    reason: if old.contains(r.ref_name.as_str()) {
                        DanglingReason::SupersededByNewer
                    } else {
                        DanglingReason::WorkspaceDestroyed
                    },
                });
            }
        }
    }

    // Stable sort for deterministic output.
    dangling.sort_by(|a, b| a.ref_name.cmp(&b.ref_name));

    Ok(dangling)
}

/// Of the recovery refs of a workspace, oldest first, those that are superseded:
/// not the newest, and one that stays, a branch or a tag contains the pinned
/// commit itself.
///
/// So an old snapshot of uncommitted files is not. It looks like a commit of the
/// user could look, and nothing records which it is: `maw gc
/// --recovery-snapshots` removes both by their age.
fn superseded<'a>(repo: &maw_git::GixRepo, refs: &'a [RecoveryRef]) -> Vec<&'a RecoveryRef> {
    let Some((newest, older)) = refs.split_last() else {
        return Vec::new();
    };
    let mut staying: Vec<maw_git::GitOid> = parse_oid(&newest.oid).into_iter().collect();
    let mut superseded = Vec::new();
    for r in older.iter().rev() {
        let Ok(commit) = parse_oid(&r.oid) else {
            continue;
        };
        let is_kept = staying
            .iter()
            .any(|other| repo.is_ancestor(commit, *other).unwrap_or(false))
            || repo.is_on_a_lasting_ref(commit);
        if is_kept {
            superseded.push(r);
        } else {
            staying.push(commit);
        }
    }
    superseded
}

/// Clean up dangling snapshot refs.
///
/// Deletes refs that `find_dangling_snapshots` identified as safe to remove.
/// If `all` is true, removes all dangling refs (including the most recent
/// ref for destroyed workspaces). If `all` is false, only removes
/// superseded refs (preserving the most recent ref per workspace).
///
/// Returns the list of refs that were deleted.
///
/// bn-3ppf lock audit: no epoch lock. It deletes only
/// `refs/manifold/recovery/*` refs (never epoch, branch or workspace refs), so
/// it cannot race a merge/sync CAS; recovery-ref creation uses fresh unique
/// names, so a concurrent capture is never selected for deletion unless an
/// older listing already contained it.
pub fn cleanup_dangling_snapshots(root: &Path, all: bool) -> Result<Vec<DanglingSnapshot>> {
    let dangling = find_dangling_snapshots(root)?;

    if dangling.is_empty() {
        return Ok(vec![]);
    }

    let to_remove: Vec<&DanglingSnapshot> = if all {
        dangling.iter().collect()
    } else {
        // Conservative: only remove superseded refs, not the last ref
        // for destroyed workspaces.
        dangling
            .iter()
            .filter(|d| d.reason == DanglingReason::SupersededByNewer)
            .collect()
    };

    let mut removed = Vec::new();
    for d in to_remove {
        maw_core::refs::delete_ref(root, &d.ref_name)
            .map_err(|e| anyhow::anyhow!("failed to delete ref {}: {e}", d.ref_name))?;
        removed.push(d.clone());
    }

    Ok(removed)
}

/// Classification of destroyed workspaces by recovery-snapshot pinning state,
/// used by `maw doctor` (bn-3uou).
pub struct DestroyPinning {
    /// Destroyed workspaces whose claimed recovery snapshot ref is still
    /// present — recoverable; the "abandoned-with-snapshot" queue.
    pub pinned: Vec<String>,
    /// Destroyed workspaces that claim a recovery snapshot whose ref is gone
    /// (swept by GC / manually deleted) — desynced; the snapshot object is at
    /// risk from a future `git gc --prune`.
    pub unpinned: Vec<String>,
}

/// Partition destroyed workspaces into "still pinned" vs "desynced (record
/// claims a snapshot whose ref is gone)".
///
/// A workspace is only classified if it no longer exists on disk. Workspaces
/// whose every destroy record is `none`-mode (no snapshot was ever pinned)
/// appear in neither bucket — they carry no snapshot to lose.
///
/// # Errors
///
/// Returns an error if the repository cannot be opened or records cannot be
/// read.
pub fn classify_destroyed_workspaces(root: &Path) -> Result<DestroyPinning> {
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let default_ws = flavor.default_target_path(root, "default");
    let git_cwd = if default_ws.exists() {
        default_ws
    } else {
        root.to_path_buf()
    };

    let existing: HashSet<String> = list_recovery_refs(&git_cwd)?
        .into_iter()
        .map(|r| r.ref_name)
        .collect();

    let mut pinned = Vec::new();
    let mut unpinned = Vec::new();

    for ws in destroy_record::list_destroyed_workspaces(root)? {
        // A re-created workspace with the same name is active work, not an
        // abandoned destroyed workspace — skip it.
        if flavor.workspace_path(root, &ws).exists() {
            continue;
        }
        let mut claims_snapshot = false;
        let mut has_live_pin = false;
        for f in destroy_record::list_record_files(root, &ws)? {
            let Ok(rec) = destroy_record::read_record(root, &ws, &f) else {
                continue;
            };
            if let Some(rf) = rec.recovery_ref() {
                claims_snapshot = true;
                if existing.contains(rf) {
                    has_live_pin = true;
                    break;
                }
            }
        }
        if has_live_pin {
            pinned.push(ws);
        } else if claims_snapshot {
            unpinned.push(ws);
        }
    }

    pinned.sort();
    unpinned.sort();
    Ok(DestroyPinning { pinned, unpinned })
}

/// Run `maw ws recover --gc` — list or clean up dangling snapshot refs.
pub fn gc(all: bool, dry_run: bool, format: OutputFormat) -> Result<()> {
    let root = repo_root()?;

    if dry_run {
        let dangling = find_dangling_snapshots(&root)?;
        let to_show: Vec<&DanglingSnapshot> = if all {
            dangling.iter().collect()
        } else {
            dangling
                .iter()
                .filter(|d| d.reason == DanglingReason::SupersededByNewer)
                .collect()
        };

        match format {
            OutputFormat::Json => {
                let envelope = GcEnvelope {
                    dry_run: true,
                    removed: to_show.iter().copied().cloned().collect(),
                    total_dangling: dangling.len(),
                    advice: vec!["Run without --dry-run to delete.".to_string()],
                };
                println!("{}", serde_json::to_string_pretty(&envelope)?);
            }
            _ => {
                if to_show.is_empty() {
                    println!("No dangling snapshot refs to clean up.");
                } else {
                    println!(
                        "Found {} dangling snapshot ref(s) (dry run):",
                        to_show.len()
                    );
                    println!();
                    for d in &to_show {
                        println!(
                            "  {} ({}, {})",
                            d.ref_name,
                            d.workspace,
                            match &d.reason {
                                DanglingReason::WorkspaceDestroyed => "workspace destroyed",
                                DanglingReason::SupersededByNewer => "superseded by newer",
                            }
                        );
                    }
                    println!();
                    println!("Run without --dry-run to delete.");
                }
            }
        }

        return Ok(());
    }

    let removed = cleanup_dangling_snapshots(&root, all)?;

    match format {
        OutputFormat::Json => {
            let envelope = GcEnvelope {
                dry_run: false,
                removed: removed.clone(),
                total_dangling: removed.len(),
                advice: vec![],
            };
            println!("{}", serde_json::to_string_pretty(&envelope)?);
        }
        _ => {
            if removed.is_empty() {
                println!("No dangling snapshot refs to clean up.");
            } else {
                println!("Removed {} dangling snapshot ref(s):", removed.len());
                println!();
                for d in &removed {
                    println!(
                        "  {} ({}, {})",
                        d.ref_name,
                        d.workspace,
                        match &d.reason {
                            DanglingReason::WorkspaceDestroyed => "workspace destroyed",
                            DanglingReason::SupersededByNewer => "superseded by newer",
                        }
                    );
                }
            }
        }
    }

    Ok(())
}

#[derive(Serialize)]
struct GcEnvelope {
    dry_run: bool,
    removed: Vec<DanglingSnapshot>,
    total_dangling: usize,
    advice: Vec<String>,
}

/// List active workspace names by scanning the workspaces directory
/// (layout-aware: `ws/` in v2, `.maw/workspaces/` in consolidated).
fn list_active_workspace_names(root: &Path) -> HashSet<String> {
    let flavor = maw_core::model::layout::LayoutFlavor::detect_with_env(root);
    let ws_dir = flavor.workspaces_dir(root);
    let mut names = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(&ws_dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let name = entry.file_name().to_string_lossy().to_string();
                names.insert(name);
            }
        }
    }
    names
}

/// Get workspace names involved in an active merge (if any).
fn active_merge_workspaces(root: &Path) -> HashSet<String> {
    let state_path = maw_core::model::layout::LayoutFlavor::detect_with_env(root)
        .manifold_dir(root)
        .join("merge-state.json");
    let mut names = HashSet::new();
    if let Ok(state) = MergeStateFile::read(&state_path) {
        for ws_id in &state.sources {
            names.insert(ws_id.as_str().to_string());
        }
    }
    names
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;

    /// bn-2wav: exhaustive over every path of <= 4 segments from
    /// `{a, ab, ., .., ""}` (optionally rooted) — a complete proof for that
    /// bound. `checked_restore_destination` (against an empty base, so the
    /// symlink walk only sees `NotFound`) accepts exactly the paths that name
    /// something strictly inside the base, and every accepted destination is
    /// `base` + one or more Normal components.
    #[test]
    fn exhaustive_restore_destination_le_4_segments() {
        use super::super::path_domain::{bounded_paths, spec_strictly_inside};
        use std::path::Component;
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("ws");
        let mut accepted = 0;
        for s in bounded_paths(4) {
            let got = checked_restore_destination(&base, &s);
            assert_eq!(got.is_ok(), spec_strictly_inside(&s), "{s:?}: {got:?}");
            if let Ok(dest) = got {
                accepted += 1;
                let rest = dest.strip_prefix(&base).expect("destination under base");
                assert!(rest.components().next().is_some(), "{s:?} -> base itself");
                assert!(
                    rest.components().all(|c| matches!(c, Component::Normal(_))),
                    "{s:?} -> {rest:?}"
                );
            }
        }
        assert!(accepted > 100, "accept set suspiciously small: {accepted}");
    }

    /// bn-2wav: exhaustive `validate_show_path` over the same bound, plus a
    /// NUL-bearing variant of every <= 3-segment path.
    #[test]
    fn exhaustive_validate_show_path_le_4_segments() {
        use super::super::path_domain::bounded_paths;
        let mut inputs = bounded_paths(4);
        inputs.extend(bounded_paths(3).into_iter().map(|s| format!("{s}\0x")));
        inputs.push(String::new());
        for s in inputs {
            let spec = !s.is_empty()
                && !s.starts_with('/')
                && !s.contains('\0')
                && !s.split('/').any(|seg| seg == "..");
            assert_eq!(validate_show_path(&s).is_ok(), spec, "{s:?}");
        }
    }

    #[test]
    fn validate_show_path_rejects_traversal() {
        assert!(validate_show_path("../etc/passwd").is_err());
        assert!(validate_show_path("foo/../bar").is_err());
        assert!(validate_show_path("foo/../../bar").is_err());
    }

    #[test]
    fn validate_show_path_rejects_absolute() {
        assert!(validate_show_path("/etc/passwd").is_err());
    }

    #[test]
    fn validate_show_path_rejects_empty() {
        assert!(validate_show_path("").is_err());
    }

    #[test]
    fn validate_show_path_rejects_null() {
        assert!(validate_show_path("foo\0bar").is_err());
    }

    #[test]
    fn validate_show_path_allows_normal_paths() {
        assert!(validate_show_path("src/main.rs").is_ok());
        assert!(validate_show_path("README.md").is_ok());
        assert!(validate_show_path("src/foo/bar.rs").is_ok());
        assert!(validate_show_path(".hidden").is_ok());
        assert!(validate_show_path("foo/./bar").is_ok()); // "." is fine, only ".." is traversal
    }

    #[test]
    fn resolve_oid_dirty_snapshot() {
        let record = DestroyRecord {
            workspace_id: "test".to_string(),
            destroyed_at: "2025-01-01T00:00:00Z".to_string(),
            final_head: "a".repeat(40),
            final_head_ref: None,
            snapshot_oid: Some("b".repeat(40)),
            snapshot_ref: Some("refs/manifold/recovery/test/2025-01-01T00-00-00Z".to_string()),
            capture_mode: RecordCaptureMode::DirtySnapshot,
            dirty_files: vec!["foo.rs".to_string()],
            base_epoch: "c".repeat(40),
            destroy_reason: super::destroy_record::DestroyReason::Destroy,
            tool_version: "0.47.0".to_string(),
        };
        let oid = resolve_recoverable_oid(&record).expect("operation should succeed");
        assert_eq!(oid, "b".repeat(40));
    }

    #[test]
    fn resolve_oid_head_only() {
        let record = DestroyRecord {
            workspace_id: "test".to_string(),
            destroyed_at: "2025-01-01T00:00:00Z".to_string(),
            final_head: "a".repeat(40),
            final_head_ref: Some("refs/manifold/recovery/test/2025-01-01T00-00-00Z".to_string()),
            snapshot_oid: None,
            snapshot_ref: None,
            capture_mode: RecordCaptureMode::HeadOnly,
            dirty_files: vec![],
            base_epoch: "c".repeat(40),
            destroy_reason: super::destroy_record::DestroyReason::Destroy,
            tool_version: "0.47.0".to_string(),
        };
        let oid = resolve_recoverable_oid(&record).expect("operation should succeed");
        assert_eq!(oid, "a".repeat(40));
    }

    #[test]
    fn resolve_oid_none_fails() {
        let record = DestroyRecord {
            workspace_id: "test".to_string(),
            destroyed_at: "2025-01-01T00:00:00Z".to_string(),
            final_head: "a".repeat(40),
            final_head_ref: None,
            snapshot_oid: None,
            snapshot_ref: None,
            capture_mode: RecordCaptureMode::None,
            dirty_files: vec![],
            base_epoch: "c".repeat(40),
            destroy_reason: super::destroy_record::DestroyReason::Destroy,
            tool_version: "0.47.0".to_string(),
        };
        assert!(resolve_recoverable_oid(&record).is_err());
    }

    #[test]
    fn validate_recovery_ref_requires_prefix_and_suffix() {
        assert!(validate_recovery_ref("refs/heads/main").is_err());
        assert!(validate_recovery_ref("refs/manifold/recovery").is_err());
        assert!(validate_recovery_ref("refs/manifold/recovery/").is_err());
        assert!(validate_recovery_ref("refs/manifold/recovery/ws-only").is_err());
        assert!(validate_recovery_ref("refs/manifold/recovery/alice/2025-01-01T00-00-00Z").is_ok());
    }

    #[test]
    fn parse_recovery_ref_name_extracts_workspace_and_timestamp() {
        let (ws, ts) = parse_recovery_ref_name("refs/manifold/recovery/alice/2025-01-01T00-00-00Z")
            .expect("operation should succeed");
        assert_eq!(ws, "alice");
        assert_eq!(ts, "2025-01-01T00-00-00Z");
    }

    #[test]
    fn list_and_grep_recovery_refs_in_temp_repo() {
        // bn-5rdz: init + identity + commit via shared helper.
        let (_dir, root) = maw_git::test_support::init_test_repo();

        fs::write(
            root.join("a.txt"),
            "one
needle
three
",
        )
        .expect("operation should succeed");
        let oid = maw_git::test_support::commit_all(&root, "init");

        // pin recovery ref
        let ref_name = "refs/manifold/recovery/alice/2025-01-01T00-00-00Z";
        let upd = Command::new("git")
            .args(["update-ref", ref_name, &oid])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        assert!(upd.status.success());

        let refs = list_recovery_refs(&root).expect("operation should succeed");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].ref_name, ref_name);
        assert_eq!(refs[0].workspace, "alice");
        assert_eq!(refs[0].oid, oid);

        let hits = grep_snapshot(&root, &oid, "needle", false, false, false)
            .expect("operation should succeed");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.txt");
        assert_eq!(hits[0].line, 2);

        let mut cache = HashMap::new();
        let snippet = build_snippet(&root, &oid, "a.txt", 2, 1, &hits[0].line_text, &mut cache)
            .expect("operation should succeed");
        assert_eq!(snippet.len(), 3);
        assert_eq!(snippet[1].line, 2);
        assert!(snippet[1].is_match);
    }

    /// bn-sdv4: a pinned recovery ref with no destroy record (e.g. from
    /// `maw migrate --allow-dirty`) must surface in the recover list so the
    /// Prime-Invariant discoverability guarantee holds.
    #[test]
    fn pinned_only_summaries_surfaces_migration_ref() {
        let (_dir, root) = maw_git::test_support::init_test_repo();
        fs::write(root.join("a.txt"), "work\n").expect("operation should succeed");
        let oid = maw_git::test_support::commit_all(&root, "init");

        let ref_name = "refs/manifold/recovery/default/2026-06-02T00-00-00Z";
        let upd = Command::new("git")
            .args(["update-ref", ref_name, &oid])
            .current_dir(&root)
            .output()
            .expect("operation should succeed");
        assert!(upd.status.success());

        // No destroy records exist → destroyed set is empty.
        let destroyed = HashSet::new();
        let summaries = pinned_only_summaries(&root, &destroyed).expect("operation should succeed");
        assert_eq!(summaries.len(), 1, "migration ref must be listed");
        assert_eq!(summaries[0].name, "default");
        assert_eq!(summaries[0].source, RecoverySource::PinnedRef);
        assert_eq!(summaries[0].recovery_ref.as_deref(), Some(ref_name));

        // If the workspace already has a destroy record, don't double-list it.
        let mut destroyed = HashSet::new();
        destroyed.insert("default".to_string());
        let summaries = pinned_only_summaries(&root, &destroyed).expect("operation should succeed");
        assert!(
            summaries.is_empty(),
            "destroy-record workspaces must not be double-listed"
        );
    }

    /// bn-sdv4: when multiple pinned refs exist for one workspace, only the
    /// latest (by timestamp) is summarized, with the right ref attached.
    #[test]
    fn pinned_only_summaries_picks_latest_per_workspace() {
        let (_dir, root) = maw_git::test_support::init_test_repo();
        fs::write(root.join("a.txt"), "work\n").expect("operation should succeed");
        let oid = maw_git::test_support::commit_all(&root, "init");

        for ts in ["2026-06-01T00-00-00Z", "2026-06-02T00-00-00Z"] {
            let ref_name = format!("refs/manifold/recovery/default/{ts}");
            let upd = Command::new("git")
                .args(["update-ref", &ref_name, &oid])
                .current_dir(&root)
                .output()
                .expect("operation should succeed");
            assert!(upd.status.success());
        }

        let summaries =
            pinned_only_summaries(&root, &HashSet::new()).expect("operation should succeed");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].destroyed_at, "2026-06-02T00-00-00Z");
        assert_eq!(
            summaries[0].recovery_ref.as_deref(),
            Some("refs/manifold/recovery/default/2026-06-02T00-00-00Z")
        );
    }

    #[test]
    fn grep_snapshot_handles_paths_with_colons() {
        // bn-5rdz: init + identity via shared helper, then seed + commit.
        let (_dir, root) = maw_git::test_support::init_test_repo();
        fs::write(root.join("with:colon.txt"), "first\ncolon-needle\n")
            .expect("operation should succeed");
        let oid = maw_git::test_support::commit_all(&root, "colon path");

        let hits = grep_snapshot(&root, &oid, "colon-needle", false, false, false)
            .expect("operation should succeed");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "with:colon.txt");
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].line_text, "colon-needle");
    }

    /// bn-2b9h: `split('\n')` yields a phantom trailing empty segment when a
    /// blob ends in `\n`; `git grep` does not count it. `Fixed("")` matches
    /// every line, so the hit count is a clean probe for the off-by-one.
    #[test]
    fn match_lines_skips_phantom_trailing_newline() {
        let empty = Matcher::Fixed(String::new());

        // "a\n": one real line ("a"); the trailing "" must NOT be counted.
        let mut hits = Vec::new();
        match_lines("a\n", &empty, "f", &mut hits);
        assert_eq!(hits.len(), 1, "trailing-newline blob has 1 line, not 2");
        assert_eq!(hits[0].line, 1);

        // "a\nb": no trailing newline → both lines counted, no phantom.
        let mut hits = Vec::new();
        match_lines("a\nb", &empty, "f", &mut hits);
        assert_eq!(hits.len(), 2);

        // "a\n\n": a real empty line 2, then the phantom 3rd is dropped.
        let mut hits = Vec::new();
        match_lines("a\n\n", &empty, "f", &mut hits);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].line, 2);
    }

    /// bn-2b9h: BRE-style escapes that silently mean something else under Rust
    /// regex must be detected so the user gets a warning, not wrong/zero hits.
    #[test]
    fn bre_escape_hint_flags_posix_bre_patterns() {
        assert_eq!(bre_escape_hint("a\\+"), Some("\\+"));
        // Reports the first escape in scan order that is present (here `\|`
        // precedes `\(`/`\)`); any hit is enough to trigger the warning.
        assert_eq!(bre_escape_hint("\\(x\\|y\\)"), Some("\\|"));
        assert_eq!(bre_escape_hint("a\\{2,3\\}"), Some("\\{"));
        // Idiomatic Rust regex (and fixed strings / plain escapes) are clean.
        assert_eq!(bre_escape_hint("a+"), None);
        assert_eq!(bre_escape_hint("(x|y)"), None);
        assert_eq!(bre_escape_hint("foo\\.bar"), None);
        assert_eq!(bre_escape_hint("\\d+"), None);
    }

    // -----------------------------------------------------------------------
    // Dangling snapshot detection
    // -----------------------------------------------------------------------

    /// Helper: create a git repo with a commit and ws/ directory structure.
    /// Returns (tempdir, root, HEAD oid).
    fn setup_dangling_test_repo() -> (tempfile::TempDir, std::path::PathBuf, String) {
        // bn-5rdz: init + identity + commit via shared helpers; then add the
        // file this test cares about and the `ws/` marker dir.
        let (dir, root) = maw_git::test_support::init_test_repo();
        fs::write(root.join("a.txt"), "content\n").expect("operation should succeed");
        let oid = maw_git::test_support::commit_all(&root, "init");
        fs::create_dir_all(root.join("ws")).expect("operation should succeed");
        (dir, root, oid)
    }

    fn pin_ref(root: &std::path::Path, ref_name: &str, oid: &str) {
        let out = Command::new("git")
            .args(["update-ref", ref_name, oid])
            .current_dir(root)
            .output()
            .expect("operation should succeed");
        assert!(out.status.success(), "update-ref failed for {ref_name}");
    }

    #[test]
    fn dangling_no_refs_returns_empty() {
        let (_dir, root, _oid) = setup_dangling_test_repo();
        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert!(result.is_empty());
    }

    #[test]
    fn single_ref_for_destroyed_workspace_is_not_dangling() {
        // A single recovery ref for a workspace that no longer exists
        // should NOT be marked dangling (it's the only recovery point).
        let (_dir, root, oid) = setup_dangling_test_repo();

        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-01T00-00-00Z",
            &oid,
        );

        // alice workspace does not exist under ws/
        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert!(
            result.is_empty(),
            "single ref for destroyed ws should not be dangling"
        );
    }

    #[test]
    fn multiple_refs_for_destroyed_workspace_are_dangling() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-01T00-00-00Z",
            &oid,
        );
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-02T00-00-00Z",
            &oid,
        );

        // alice workspace does not exist under ws/
        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert_eq!(
            result.len(),
            2,
            "both refs for destroyed ws should be dangling"
        );

        // Check reasons
        let superseded = result
            .iter()
            .filter(|d| d.reason == DanglingReason::SupersededByNewer)
            .count();
        let destroyed = result
            .iter()
            .filter(|d| d.reason == DanglingReason::WorkspaceDestroyed)
            .count();
        assert_eq!(superseded, 1, "older ref should be superseded");
        assert_eq!(destroyed, 1, "most recent ref should be 'destroyed'");
    }

    #[test]
    fn single_ref_for_active_workspace_is_not_dangling() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        // Create workspace directory
        fs::create_dir_all(root.join("ws").join("bob")).expect("operation should succeed");

        pin_ref(
            &root,
            "refs/manifold/recovery/bob/2025-01-01T00-00-00Z",
            &oid,
        );

        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert!(
            result.is_empty(),
            "single ref for active ws should not be dangling"
        );
    }

    #[test]
    fn multiple_refs_for_active_workspace_marks_old_as_superseded() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        // Create workspace directory
        fs::create_dir_all(root.join("ws").join("bob")).expect("operation should succeed");

        pin_ref(
            &root,
            "refs/manifold/recovery/bob/2025-01-01T00-00-00Z",
            &oid,
        );
        pin_ref(
            &root,
            "refs/manifold/recovery/bob/2025-01-02T00-00-00Z",
            &oid,
        );

        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert_eq!(result.len(), 1, "only the older ref should be dangling");
        assert_eq!(result[0].reason, DanglingReason::SupersededByNewer);
        assert!(result[0].timestamp.contains("01-01"));
    }

    /// Newer is not enough: a pin with a commit that nothing else has stays.
    #[test]
    fn a_pin_with_commits_of_its_own_is_not_superseded() {
        let (_dir, root, base) = setup_dangling_test_repo();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(&root)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let tree = format!("{base}^{{tree}}");
        let commit = |message: &str, parents: &[&str]| {
            let parents = parents.iter().flat_map(|p| ["-p", *p]);
            let args = ["commit-tree", &tree, "-m", message];
            git(&args.into_iter().chain(parents).collect::<Vec<_>>())
        };
        let stray = commit("stray", &[&base]);
        let merge = commit("a merge of the user", &[&base, &stray]);
        let below = commit("on top", &[&stray]);
        let snapshot_of = |head: &str| {
            let index = commit("index on HEAD", &[head]);
            commit("WIP on HEAD", &[head, &index])
        };
        let like_maw = crate::workspace::merge::PRE_MERGE_SNAPSHOT_MESSAGE;
        let like_maw = commit(&format!("{like_maw} of the user"), &[&base]);
        // (older, newer, whether the older one is superseded)
        let cases = [
            ("its commit is on main", base.clone(), stray.clone(), true),
            ("only it has the commit", stray.clone(), base.clone(), false),
            ("the newer one contains it", stray.clone(), below, true),
            ("the same", stray.clone(), stray.clone(), true),
            ("a snapshot on it", stray.clone(), snapshot_of(&stray), true),
            (
                "a snapshot on main",
                snapshot_of(&base),
                base.clone(),
                false,
            ),
            ("a merge", merge, base.clone(), false),
            ("a message like that of maw", like_maw, base.clone(), false),
        ];
        for (n, (what, older, newer, superseded)) in cases.into_iter().enumerate() {
            for live in [false, true] {
                let ws = format!("w{n}{live}");
                if live {
                    fs::create_dir_all(root.join("ws").join(&ws)).expect("mkdir");
                }
                let old_ref = format!("refs/manifold/recovery/{ws}/2025-01-01T00-00-00Z");
                let new_ref = format!("refs/manifold/recovery/{ws}/2025-01-02T00-00-00Z");
                pin_ref(&root, &old_ref, &older);
                pin_ref(&root, &new_ref, &newer);
                let removed = cleanup_dangling_snapshots(&root, false).expect("clean up");
                let removed: Vec<_> = removed.iter().map(|d| d.ref_name.as_str()).collect();
                let expected: &[&str] = if superseded { &[&old_ref] } else { &[] };
                assert_eq!(removed, expected, "{what}, live: {live}");
            }
        }
    }

    #[test]
    fn cleanup_removes_superseded_refs() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        // Two refs for destroyed workspace
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-01T00-00-00Z",
            &oid,
        );
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-02T00-00-00Z",
            &oid,
        );

        // Conservative cleanup (all=false): only superseded
        let removed = cleanup_dangling_snapshots(&root, false).expect("operation should succeed");
        assert_eq!(removed.len(), 1, "only superseded ref should be removed");
        assert_eq!(removed[0].reason, DanglingReason::SupersededByNewer);

        // Verify the ref is actually gone
        let refs = list_recovery_refs(&root).expect("operation should succeed");
        assert_eq!(refs.len(), 1, "only one ref should remain after cleanup");
        assert!(refs[0].timestamp.contains("01-02"));
    }

    #[test]
    fn cleanup_all_removes_all_dangling_refs() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        // Two refs for destroyed workspace
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-01T00-00-00Z",
            &oid,
        );
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-02T00-00-00Z",
            &oid,
        );

        // Aggressive cleanup (all=true)
        let removed = cleanup_dangling_snapshots(&root, true).expect("operation should succeed");
        assert_eq!(removed.len(), 2, "all refs should be removed");

        // Verify all refs are gone
        let refs = list_recovery_refs(&root).expect("operation should succeed");
        assert!(refs.is_empty(), "no refs should remain after cleanup --all");
    }

    #[test]
    fn active_merge_protects_workspace_refs() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        // Pin recovery refs for "carol"
        pin_ref(
            &root,
            "refs/manifold/recovery/carol/2025-01-01T00-00-00Z",
            &oid,
        );
        pin_ref(
            &root,
            "refs/manifold/recovery/carol/2025-01-02T00-00-00Z",
            &oid,
        );

        // Simulate active merge by writing merge-state.json
        let manifold_dir = root.join(".manifold");
        fs::create_dir_all(&manifold_dir).expect("operation should succeed");
        let merge_state = serde_json::json!({
            "phase": "build",
            "sources": ["carol"],
            "epoch_before": "a".repeat(40),
            "started_at": 1_704_067_200_u64,
            "updated_at": 1_704_067_200_u64
        });
        fs::write(
            manifold_dir.join("merge-state.json"),
            serde_json::to_string_pretty(&merge_state).expect("operation should succeed"),
        )
        .expect("operation should succeed");

        // Should find no dangling refs because carol is in an active merge
        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert!(
            result.is_empty(),
            "refs for workspace in active merge should not be dangling"
        );
    }

    #[test]
    fn list_active_workspace_names_finds_directories() {
        let dir = tempfile::TempDir::new().expect("operation should succeed");
        let root = dir.path();
        fs::create_dir_all(root.join("ws").join("alice")).expect("operation should succeed");
        fs::create_dir_all(root.join("ws").join("bob")).expect("operation should succeed");
        // File, not directory — should be excluded
        fs::write(root.join("ws").join("not-a-ws"), "").expect("operation should succeed");

        let names = list_active_workspace_names(root);
        assert!(names.contains("alice"));
        assert!(names.contains("bob"));
        assert!(!names.contains("not-a-ws"));
    }

    #[test]
    fn mixed_workspaces_only_dangling_for_destroyed() {
        let (_dir, root, oid) = setup_dangling_test_repo();

        // Create one active workspace
        fs::create_dir_all(root.join("ws").join("bob")).expect("operation should succeed");

        // bob has one ref (active, should NOT be dangling)
        pin_ref(
            &root,
            "refs/manifold/recovery/bob/2025-01-01T00-00-00Z",
            &oid,
        );

        // alice has two refs (destroyed, both dangling)
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-01T00-00-00Z",
            &oid,
        );
        pin_ref(
            &root,
            "refs/manifold/recovery/alice/2025-01-02T00-00-00Z",
            &oid,
        );

        let result = find_dangling_snapshots(&root).expect("operation should succeed");
        assert_eq!(result.len(), 2, "only alice's refs should be dangling");
        for d in &result {
            assert_eq!(d.workspace, "alice");
        }
    }

    // -----------------------------------------------------------------------
    // bn-1ero: maybe_smudge (the `--restore-file` materializer)
    // -----------------------------------------------------------------------

    /// Repo with `*.bin` tracked as LFS via a committed `.gitattributes`, so
    /// `write_blob_with_path` can build a genuine pointer blob for `data.bin`.
    fn repo_with_lfs_attrs() -> (tempfile::TempDir, std::path::PathBuf) {
        let (dir, root) = maw_git::test_support::init_test_repo();
        fs::write(
            root.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .expect("write .gitattributes");
        let _ = maw_git::test_support::commit_all(&root, "attrs");
        let _ = maw_git::GixRepo::open(&root).expect("open repo"); // sanity: repo opens
        (dir, root)
    }

    /// `restore_file_at_oid` reads a snapshot blob directly (bypassing
    /// `checkout_tree`'s smudge post-pass entirely) — `maybe_smudge` is what
    /// makes `--restore-file` resolve an LFS pointer to real content when the
    /// object is present in the local store.
    #[test]
    fn maybe_smudge_resolves_pointer_when_object_present() {
        use maw_git::GitRepo as _;

        let (_dir, root) = repo_with_lfs_attrs();
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        let real_content = b"real content for maybe_smudge test\n".to_vec();
        let pointer_oid = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write_blob_with_path");
        let pointer_bytes = repo.read_blob(pointer_oid).expect("read pointer blob");
        assert!(maw_lfs::looks_like_pointer(&pointer_bytes));
        let snapshot = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);

        let result = maybe_smudge(&root, &snapshot, "data.bin", "100644", pointer_bytes);
        assert_eq!(
            result, real_content,
            "maybe_smudge should resolve the pointer to real content"
        );
    }

    /// Fallback behavior (must not be weakened): when the object is missing
    /// from the local store, `maybe_smudge` leaves the pointer bytes exactly
    /// as given — no fabricated content, no panic.
    #[test]
    fn maybe_smudge_leaves_pointer_when_object_missing() {
        use maw_git::GitRepo as _;

        let (_dir, root) = repo_with_lfs_attrs();
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        let real_content = b"real content that will be deleted from the store\n".to_vec();
        let pointer_oid = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write_blob_with_path");
        let pointer_bytes = repo.read_blob(pointer_oid).expect("read pointer blob");

        std::fs::remove_dir_all(root.join(".git").join("lfs").join("objects"))
            .expect("remove lfs objects dir");
        let snapshot = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);

        let result = maybe_smudge(
            &root,
            &snapshot,
            "data.bin",
            "100644",
            pointer_bytes.clone(),
        );
        assert_eq!(
            result, pointer_bytes,
            "with the object missing, maybe_smudge must return the pointer bytes unchanged"
        );
    }

    /// Non-pointer content (the common case — most restored files aren't
    /// LFS-tracked) passes through untouched.
    #[test]
    fn maybe_smudge_passthrough_for_non_pointer_content() {
        let (_dir, root) = repo_with_lfs_attrs();
        let content = b"just a regular text file, not a pointer\n".to_vec();
        let snapshot = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);
        let result = maybe_smudge(&root, &snapshot, "notes.txt", "100644", content.clone());
        assert_eq!(result, content);
    }

    /// Pointer-shaped bytes are not sufficient evidence that a path is LFS
    /// tracked. A regular file can intentionally contain a valid pointer, and
    /// recovery must restore its exact committed bytes.
    #[test]
    fn maybe_smudge_preserves_pointer_shaped_non_lfs_file() {
        use maw_git::GitRepo as _;

        let (_dir, root) = repo_with_lfs_attrs();
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        let real_content = b"object that must not replace literal.txt\n".to_vec();
        let pointer_oid = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write_blob_with_path");
        let pointer_bytes = repo.read_blob(pointer_oid).expect("read pointer blob");
        let snapshot = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);

        let result = maybe_smudge(
            &root,
            &snapshot,
            "literal.txt",
            "100644",
            pointer_bytes.clone(),
        );
        assert_eq!(
            result, pointer_bytes,
            "a non-LFS path must retain pointer-shaped content verbatim"
        );
    }

    /// Git never applies clean or smudge filters to symlink entries, even when
    /// the path matches an LFS attribute pattern.
    #[test]
    fn maybe_smudge_preserves_pointer_shaped_symlink_target() {
        use maw_git::GitRepo as _;

        let (_dir, root) = repo_with_lfs_attrs();
        let repo = maw_git::GixRepo::open(&root).expect("open repo");
        let real_content = b"object that must not replace a symlink target\n".to_vec();
        let pointer_oid = repo
            .write_blob_with_path(&real_content, "data.bin")
            .expect("write_blob_with_path");
        let pointer_bytes = repo.read_blob(pointer_oid).expect("read pointer blob");
        let snapshot = maw_git::test_support::git_capture(&root, &["rev-parse", "HEAD"]);

        let result = maybe_smudge(
            &root,
            &snapshot,
            "data.bin",
            "120000",
            pointer_bytes.clone(),
        );
        assert_eq!(result, pointer_bytes);
    }

    /// `--restore-file` must not follow an untracked parent symlink out of the
    /// default workspace. The lexical `..` check alone does not contain the
    /// destination.
    #[cfg(unix)]
    #[test]
    fn restore_file_at_oid_rejects_parent_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("create test root");
        let root = temp.path().join("workspace");
        fs::create_dir(&root).expect("create workspace");
        maw_git::test_support::init_test_repo_at(&root);
        fs::create_dir(root.join("escape")).expect("create committed directory");
        fs::write(root.join("escape/target.txt"), b"snapshot bytes\n")
            .expect("write committed file");
        let oid = maw_git::test_support::commit_all(&root, "snapshot");

        fs::remove_file(root.join("escape/target.txt")).expect("remove worktree file");
        fs::remove_dir(root.join("escape")).expect("remove worktree directory");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("create outside directory");
        symlink(&outside, root.join("escape")).expect("create escaping symlink");

        let error = restore_file_at_oid(
            &root,
            &root,
            &oid,
            "escape/target.txt",
            true,
            "refs/manifold/recovery/test/snapshot",
        )
        .expect_err("restore through an escaping parent symlink must fail");

        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert!(
            !outside.join("target.txt").exists(),
            "restore must not write outside the default workspace"
        );
    }

    /// Git symlink blobs are byte strings on Unix. Recovery must preserve a
    /// valid non-UTF-8 target instead of rejecting it.
    #[cfg(unix)]
    #[test]
    fn write_with_mode_preserves_non_utf8_symlink_target() {
        use std::os::unix::ffi::OsStrExt as _;

        let temp = tempfile::tempdir().expect("tempdir");
        let destination = temp.path().join("link");
        let target = b"target-\xff";

        write_with_mode(&destination, target, "120000").expect("restore symlink");

        let restored = fs::read_link(&destination).expect("read restored symlink");
        assert_eq!(restored.as_os_str().as_bytes(), target);
    }

    /// A direct destination symlink is safe to replace, but it must never be
    /// followed while restoring a regular file.
    #[cfg(unix)]
    #[test]
    fn write_with_mode_replaces_destination_symlink_without_following() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let outside = temp.path().join("outside.txt");
        let destination = temp.path().join("destination.txt");
        fs::write(&outside, b"outside stays unchanged\n").expect("write outside file");
        symlink(&outside, &destination).expect("create destination symlink");

        write_with_mode(&destination, b"restored bytes\n", "100644").expect("restore regular file");

        assert!(
            !destination
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&destination).unwrap(), b"restored bytes\n");
        assert_eq!(fs::read(&outside).unwrap(), b"outside stays unchanged\n");
    }

    /// Recovery must replace a hardlink directory entry instead of truncating
    /// the shared inode and changing the file outside the workspace.
    #[cfg(unix)]
    #[test]
    fn write_with_mode_replaces_destination_hardlink_without_following() {
        let temp = tempfile::tempdir().expect("tempdir");
        let outside = temp.path().join("outside.txt");
        let destination = temp.path().join("destination.txt");
        fs::write(&outside, b"outside stays unchanged\n").expect("write outside file");
        fs::hard_link(&outside, &destination).expect("create destination hardlink");

        write_with_mode(&destination, b"restored bytes\n", "100644").expect("restore regular file");

        assert_eq!(fs::read(&destination).unwrap(), b"restored bytes\n");
        assert_eq!(fs::read(&outside).unwrap(), b"outside stays unchanged\n");
    }
}
