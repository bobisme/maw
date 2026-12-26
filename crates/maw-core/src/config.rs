//! Manifold repository configuration (`config.toml`).
//!
//! Defines the typed configuration for `.manifold/config.toml`, including
//! workspace backend selection, merge validation, and merge drivers.

use std::fmt;
use std::path::Path;

use serde::Deserialize;

// ---------------------------------------------------------------------------
// Top-level config
// ---------------------------------------------------------------------------

/// Top-level Manifold repository configuration.
///
/// Parsed from `.manifold/config.toml`. Missing fields use sensible defaults.
/// Missing file → all defaults (no error).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub struct ManifoldConfig {
    /// Repository-level settings.
    #[serde(default)]
    pub repo: RepoConfig,

    /// Workspace backend settings.
    #[serde(default)]
    pub workspace: WorkspaceConfig,

    /// Merge settings.
    #[serde(default)]
    pub merge: MergeConfig,
}

// ---------------------------------------------------------------------------
// RepoConfig
// ---------------------------------------------------------------------------

/// Repository-level settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    /// The main branch name (default: `"main"`).
    #[serde(default = "default_branch")]
    pub branch: String,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            branch: default_branch(),
        }
    }
}

fn default_branch() -> String {
    "main".to_owned()
}

// ---------------------------------------------------------------------------
// WorkspaceConfig
// ---------------------------------------------------------------------------

/// Workspace backend selection.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Which backend to use for workspace isolation.
    #[serde(default)]
    pub backend: BackendKind,

    /// Enable Level 1 git compatibility refs (`refs/manifold/ws/<name>`).
    ///
    /// When enabled, workspace state can be inspected with standard git tools,
    /// e.g. `git diff refs/manifold/ws/alice..main`.
    #[serde(default = "default_git_compat_refs")]
    pub git_compat_refs: bool,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            backend: BackendKind::default(),
            git_compat_refs: default_git_compat_refs(),
        }
    }
}

const fn default_git_compat_refs() -> bool {
    true
}

/// The workspace isolation backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    /// Auto-detect the best available backend.
    #[default]
    Auto,
    /// Git worktree backend (Phase 1).
    GitWorktree,
    /// Reflink/CoW backend (Btrfs/XFS/APFS).
    Reflink,
    /// `OverlayFS` backend (Linux only).
    Overlay,
    /// Plain copy backend (universal fallback).
    Copy,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::GitWorktree => write!(f, "git-worktree"),
            Self::Reflink => write!(f, "reflink"),
            Self::Overlay => write!(f, "overlay"),
            Self::Copy => write!(f, "copy"),
        }
    }
}

// ---------------------------------------------------------------------------
// MergeConfig
// ---------------------------------------------------------------------------

/// Merge behaviour settings.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeConfig {
    /// Post-merge validation settings.
    #[serde(default)]
    pub validation: ValidationConfig,

    /// Custom merge drivers.
    #[serde(default)]
    pub drivers: Vec<MergeDriver>,

    /// AST-aware merge settings (opt-in per language via tree-sitter).
    #[serde(default)]
    pub ast: AstConfig,

    /// When `true` (default), `maw ws merge` transparently absorbs
    /// fast-forward branch commits into the epoch when no in-flight
    /// workspace's touched paths intersect the FF range.
    ///
    /// When `false`, the legacy behaviour applies: any divergence between
    /// epoch and branch errors out with a request to run `maw epoch sync`.
    #[serde(default = "default_auto_absorb_ff")]
    pub auto_absorb_ff: bool,

    /// When `true` (default), after `maw ws merge` advances the epoch the
    /// merge automatically rebases non-target sibling workspaces onto the
    /// new epoch. As of bn-103k, clean siblings also get a worktree sync
    /// (so `git status` stays clean post-merge); dirty siblings get
    /// refs-only treatment.
    ///
    /// Set to `false` (or pass `--no-auto-rebase`) to leave siblings stale;
    /// users must then run `maw ws sync <ws>` per sibling to catch up.
    #[serde(default = "default_auto_rebase_siblings")]
    pub auto_rebase_siblings: bool,

    /// Defense-in-depth (bn-2upt): after a clean three-way overlap merge
    /// during rebase produces a single merged blob, sanity-check it before
    /// accepting it as clean. If the merged output is implausibly large
    /// relative to the inputs (size delta), or fails to AST-parse when
    /// both inputs parsed cleanly (where applicable), refuse the clean
    /// resolution and fall through to the conflict-tree path so the user
    /// can resolve manually.
    ///
    /// Default `true`. Disable with
    /// `[merge] strict_post_rebase_check = false` if false positives block
    /// legitimate merges; the check still emits a stderr warning so the
    /// pattern is visible in logs.
    #[serde(default = "default_strict_post_rebase_check")]
    pub strict_post_rebase_check: bool,

    /// Maximum allowed `merged_size / max(ours, theirs, base)` ratio before
    /// the size-delta sanity check (bn-2upt) flags a clean merge as
    /// suspicious. Default `1.5` — gives ample headroom for legitimate
    /// "both sides added content" merges while catching the bn-4c6g
    /// triplication pattern (~2.83×).
    #[serde(default = "default_post_rebase_size_ratio_max")]
    pub post_rebase_size_ratio_max: f64,

    /// Glob patterns (matched against repo-relative paths) for files that
    /// must only ever grow by appending — e.g. append-only event logs.
    ///
    /// When a matched path is touched by a merge, the merge REFUSES unless
    /// the merged result's bytes start with the epoch tip's bytes at that
    /// path as an exact prefix (i.e. only new content was appended). A
    /// deletion of a matched path is always a violation. A brand-new file
    /// (no epoch version) is always fine. `--force` bypasses the refusal
    /// with a warning (bn-39zu).
    ///
    /// Empty by default (opt-in — no paths are protected unless configured).
    #[serde(default)]
    pub append_only: Vec<String>,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            validation: ValidationConfig::default(),
            drivers: Vec::new(),
            ast: AstConfig::default(),
            auto_absorb_ff: default_auto_absorb_ff(),
            auto_rebase_siblings: default_auto_rebase_siblings(),
            strict_post_rebase_check: default_strict_post_rebase_check(),
            post_rebase_size_ratio_max: default_post_rebase_size_ratio_max(),
            append_only: Vec::new(),
        }
    }
}

const fn default_auto_absorb_ff() -> bool {
    true
}

const fn default_auto_rebase_siblings() -> bool {
    true
}

const fn default_strict_post_rebase_check() -> bool {
    true
}

const fn default_post_rebase_size_ratio_max() -> f64 {
    1.5
}

// ---------------------------------------------------------------------------
// AstConfig — AST-aware merge settings
// ---------------------------------------------------------------------------

/// Configuration for AST-aware merge via tree-sitter (§6.2).
///
/// Controls which languages use AST-level merge as a fallback when diff3 fails.
/// Enabled by default for all built-in language packs.
///
/// ```toml
/// [merge.ast]
/// languages = ["rust", "python", "typescript", "javascript", "go"]
/// packs = ["core", "web", "backend"]
/// semantic_false_positive_budget_pct = 5
/// semantic_min_confidence = 70
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AstConfig {
    /// Languages for which AST merge is enabled.
    ///
    /// Supported values: `"rust"`, `"python"`, `"typescript"`, `"javascript"`, `"go"`.
    /// Empty by default; language packs control baseline enablement.
    #[serde(default)]
    pub languages: Vec<AstConfigLanguage>,

    /// Optional language packs that expand to multiple languages.
    ///
    /// Packs are additive with `languages` and deduplicated by the merge layer.
    #[serde(default = "default_ast_packs")]
    pub packs: Vec<AstLanguagePack>,

    /// Maximum allowed semantic false-positive rate percentage (0-100).
    ///
    /// Semantic rules with confidence below `min_confidence` are downgraded to
    /// generic AST-node conflict reasons to keep diagnostics conservative.
    #[serde(default = "default_semantic_false_positive_budget_pct")]
    pub semantic_false_positive_budget_pct: u8,

    /// Minimum confidence required for semantic rule-specific diagnostics.
    #[serde(default = "default_semantic_min_confidence")]
    pub semantic_min_confidence: u8,
}

impl Default for AstConfig {
    fn default() -> Self {
        Self {
            languages: Vec::new(),
            packs: default_ast_packs(),
            semantic_false_positive_budget_pct: default_semantic_false_positive_budget_pct(),
            semantic_min_confidence: default_semantic_min_confidence(),
        }
    }
}

fn default_ast_packs() -> Vec<AstLanguagePack> {
    vec![
        AstLanguagePack::Core,
        AstLanguagePack::Web,
        AstLanguagePack::Backend,
    ]
}

const fn default_semantic_false_positive_budget_pct() -> u8 {
    5
}

const fn default_semantic_min_confidence() -> u8 {
    70
}

/// A language supported by the AST merge layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AstConfigLanguage {
    /// Rust (.rs files).
    Rust,
    /// Python (.py files).
    Python,
    /// TypeScript (.ts, .tsx files).
    #[serde(alias = "ts")]
    TypeScript,
    /// JavaScript (.js, .jsx, .mjs, .cjs files).
    JavaScript,
    /// Go (.go files).
    Go,
}

/// A predefined pack of AST grammars that can be enabled together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AstLanguagePack {
    /// Existing stable languages (Rust/Python/TypeScript).
    Core,
    /// Front-end language family (TypeScript/JavaScript).
    Web,
    /// Backend language family (Rust/Go/Python).
    Backend,
}

impl MergeConfig {
    /// Return the effective merge drivers.
    ///
    /// If `[[merge.drivers]]` is omitted, built-in deterministic drivers for
    /// common lockfiles are used.
    #[must_use]
    pub fn effective_drivers(&self) -> Vec<MergeDriver> {
        if self.drivers.is_empty() {
            default_merge_drivers()
        } else {
            self.drivers.clone()
        }
    }
}

fn default_merge_drivers() -> Vec<MergeDriver> {
    vec![
        MergeDriver {
            match_glob: "Cargo.lock".to_owned(),
            kind: MergeDriverKind::Regenerate,
            command: Some("cargo generate-lockfile".to_owned()),
            required: false,
        },
        MergeDriver {
            match_glob: "package-lock.json".to_owned(),
            kind: MergeDriverKind::Regenerate,
            command: Some("npm install --package-lock-only".to_owned()),
            required: false,
        },
    ]
}

// ---------------------------------------------------------------------------
// ValidationConfig
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// LanguagePreset
// ---------------------------------------------------------------------------

/// Built-in per-language validation preset.
///
/// Each preset provides a curated sequence of validation commands for a
/// specific language/ecosystem. Presets activate when no explicit
/// `command` or `commands` are configured.
///
/// Use `"auto"` to let Manifold detect the project type from filesystem
/// markers (e.g. `Cargo.toml` → Rust, `pyproject.toml` → Python,
/// `tsconfig.json` → TypeScript).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguagePreset {
    /// Auto-detect project type from filesystem markers.
    ///
    /// Detection order:
    /// 1. `Cargo.toml` → Rust
    /// 2. `pyproject.toml` / `setup.py` / `setup.cfg` → Python
    /// 3. `tsconfig.json` → TypeScript
    Auto,
    /// Rust preset: `["cargo check", "cargo test --no-run"]`.
    Rust,
    /// Python preset: `["python -m py_compile", "pytest -q --co"]`.
    Python,
    /// TypeScript preset: `["tsc --noEmit"]`.
    TypeScript,
}

impl LanguagePreset {
    /// Returns the validation commands for this preset.
    ///
    /// Returns an empty slice for `Auto` — auto-detection must be performed
    /// externally against the actual project directory.
    #[must_use]
    pub const fn commands(&self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["cargo check", "cargo test --no-run"],
            Self::Python => &["python -m py_compile", "pytest -q --co"],
            Self::TypeScript => &["tsc --noEmit"],
            Self::Auto => &[],
        }
    }
}

impl fmt::Display for LanguagePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Rust => write!(f, "rust"),
            Self::Python => write!(f, "python"),
            Self::TypeScript => write!(f, "typescript"),
        }
    }
}

// ---------------------------------------------------------------------------
// ValidationConfig
// ---------------------------------------------------------------------------

/// Post-merge validation command settings.
///
/// Supports both a single `command` string and a `commands` array. When both
/// are specified, `command` runs first, then all entries from `commands`.
/// When neither is set, validation is skipped — unless a `preset` is
/// configured, in which case the preset's commands are used.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationConfig {
    /// Shell command to run for post-merge validation (e.g. `"cargo test"`).
    /// `None` means no validation (unless `commands` or `preset` is set).
    pub command: Option<String>,

    /// Multiple shell commands to run in sequence. Each runs via `sh -c`.
    /// Execution stops on first failure.
    #[serde(default)]
    pub commands: Vec<String>,

    /// Per-language preset. When set and no explicit `command`/`commands`
    /// are configured, the preset's commands are used instead.
    ///
    /// Use `"auto"` to detect the project type from filesystem markers.
    #[serde(default)]
    pub preset: Option<LanguagePreset>,

    /// Timeout in seconds for each validation command.
    #[serde(default = "default_validation_timeout")]
    pub timeout_seconds: u32,

    /// What to do when validation fails.
    #[serde(default)]
    pub on_failure: OnFailure,
}

impl Default for ValidationConfig {
    fn default() -> Self {
        Self {
            command: None,
            commands: Vec::new(),
            preset: None,
            timeout_seconds: default_validation_timeout(),
            on_failure: OnFailure::default(),
        }
    }
}

impl ValidationConfig {
    /// Returns the explicit commands from `command` and `commands` fields.
    ///
    /// Empty commands are filtered out. If `command` is set, it becomes the
    /// first entry. All entries from `commands` follow.
    ///
    /// **Note:** This does **not** include preset commands. Use
    /// [`effective_commands`] or the validate phase's preset resolution for
    /// the full command list (explicit + preset fallback).
    #[must_use]
    pub fn effective_commands(&self) -> Vec<&str> {
        let mut result = Vec::new();
        if let Some(cmd) = &self.command
            && !cmd.is_empty()
        {
            result.push(cmd.as_str());
        }
        for cmd in &self.commands {
            if !cmd.is_empty() {
                result.push(cmd.as_str());
            }
        }
        result
    }

    /// Returns `true` if at least one explicit validation command is
    /// configured (ignoring presets).
    #[must_use]
    pub fn has_commands(&self) -> bool {
        !self.effective_commands().is_empty()
    }

    /// Returns `true` if validation is configured — either through explicit
    /// commands or a preset.
    #[must_use]
    #[allow(dead_code)]
    pub fn has_any_validation(&self) -> bool {
        self.has_commands() || self.preset.is_some()
    }
}

const fn default_validation_timeout() -> u32 {
    60
}

/// Action to take when post-merge validation fails.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnFailure {
    /// Log a warning but allow the merge.
    Warn,
    /// Block the merge — do not advance the epoch.
    Block,
    /// Create a quarantine workspace with the failed merge result.
    Quarantine,
    /// Block the merge AND create a quarantine workspace.
    #[default]
    BlockQuarantine,
}

impl fmt::Display for OnFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Warn => write!(f, "warn"),
            Self::Block => write!(f, "block"),
            Self::Quarantine => write!(f, "quarantine"),
            Self::BlockQuarantine => write!(f, "block+quarantine"),
        }
    }
}

// ---------------------------------------------------------------------------
// MergeDriver
// ---------------------------------------------------------------------------

/// A custom merge driver for specific file patterns.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeDriver {
    /// Glob pattern for matching file paths (e.g. `"*.lock"`, `"schema/*.sql"`).
    #[serde(rename = "match")]
    pub match_glob: String,

    /// The driver kind.
    pub kind: MergeDriverKind,

    /// External command for `regenerate` drivers. Ignored for `ours/theirs`.
    pub command: Option<String>,

    /// Whether a failure in this driver should block the merge.
    ///
    /// When `true` (the default for user-configured drivers), a regenerate
    /// command failure is a hard error. When `false` (built-in defaults),
    /// failures emit a warning and fall back to the normal merge resolution.
    #[serde(default = "default_driver_required")]
    pub required: bool,
}

const fn default_driver_required() -> bool {
    true
}

/// Built-in merge driver kinds.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeDriverKind {
    /// Re-generate the file deterministically from merged sources.
    ///
    /// Requires `command` in `[[merge.drivers]]`.
    Regenerate,
    /// Deterministically keep the epoch/main version (base side).
    Ours,
    /// Deterministically keep the workspace side.
    ///
    /// Only valid when exactly one workspace touched the path.
    Theirs,
}

impl fmt::Display for MergeDriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Regenerate => write!(f, "regenerate"),
            Self::Ours => write!(f, "ours"),
            Self::Theirs => write!(f, "theirs"),
        }
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Error loading a Manifold configuration file.
#[derive(Debug)]
pub struct ConfigError {
    /// The path that was being loaded (if available).
    pub path: Option<std::path::PathBuf>,
    /// Human-readable message with line-level detail when possible.
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(p) = &self.path {
            write!(f, "{}: {}", p.display(), self.message)
        } else {
            write!(f, "config error: {}", self.message)
        }
    }
}

impl std::error::Error for ConfigError {}

impl ManifoldConfig {
    /// Load configuration from a TOML file.
    ///
    /// - If the file does not exist, returns all defaults (not an error).
    /// - If the file exists but contains invalid TOML or unknown fields,
    ///   returns a [`ConfigError`] with line-level detail.
    ///
    /// # Errors
    /// Returns `ConfigError` on I/O errors (other than not-found) or parse errors.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let contents = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => {
                return Err(ConfigError {
                    path: Some(path.to_owned()),
                    message: format!("could not read file: {e}"),
                });
            }
        };
        Self::parse(&contents).map_err(|mut e| {
            e.path = Some(path.to_owned());
            e
        })
    }

    /// Parse configuration from a TOML string.
    ///
    /// # Errors
    /// Returns `ConfigError` on invalid TOML or unknown fields.
    pub fn parse(toml_str: &str) -> Result<Self, ConfigError> {
        toml::from_str(toml_str).map_err(|e| {
            let mut message = e.message().to_owned();
            if let Some(span) = e.span() {
                // Calculate line number from byte offset.
                let line = toml_str[..span.start]
                    .chars()
                    .filter(|&c| c == '\n')
                    .count()
                    + 1;
                message = format!("line {line}: {message}");
            }
            ConfigError {
                path: None,
                message,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Layered loading: manifold config.toml + `.maw.toml` (bn-ila3)
// ---------------------------------------------------------------------------

/// `[merge]` keys of `.maw.toml` that maw reads. Everything else under
/// `[merge]` in `.maw.toml` is ignored and warned about.
const MAW_TOML_MERGE_KEYS: &[&str] = &["validation", "auto_resolve_from_main"];

/// A [`ManifoldConfig`] plus warnings about `.maw.toml` settings that have no
/// effect.
#[derive(Clone, Debug, PartialEq)]
pub struct LayeredConfig {
    /// The effective configuration.
    pub config: ManifoldConfig,
    /// Human-readable warnings (shadowed / ignored `.maw.toml` settings).
    pub warnings: Vec<String>,
}

impl ManifoldConfig {
    /// Load the manifold `config.toml` and resolve `[merge.validation]`
    /// against `.maw.toml` (bn-ila3).
    ///
    /// Precedence for `[merge.validation]`:
    /// 1. an explicit `[merge.validation]` table in the manifold
    ///    `config.toml` (`.manifold/config.toml`, or
    ///    `.maw/manifold/config.toml` in the consolidated layout) — the
    ///    long-standing location, kept authoritative for compatibility;
    /// 2. otherwise the defaults (no validation).
    ///
    /// `[merge.validation]` in `.maw.toml` alone is an error (bn-39cwb): that
    /// file can be committed, and maw runs no commands from such a file.
    /// Ignoring it silently would drop a check somebody relies on.
    ///
    /// A `.maw.toml` `[merge.validation]` next to (1), and any other
    /// `.maw.toml` `[merge]` key maw does not read (e.g. `drivers`,
    /// `append_only`) produce a warning instead of being silently ignored.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if either file cannot be read or parsed, or
    /// if `[merge.validation]` is only in `.maw.toml`.
    pub fn load_layered(
        manifold_config_path: &Path,
        maw_toml_path: Option<&Path>,
    ) -> Result<LayeredConfig, ConfigError> {
        Self::load_layered_with_legacy(manifold_config_path, None, maw_toml_path)
    }

    /// [`Self::load_layered`] for a repo root: canonical manifold config
    /// (plus the consolidated layout's deprecated `.maw/config.toml`
    /// fallback, see [`Self::load_with_legacy`]) layered with `maw_toml_path`.
    ///
    /// # Errors
    /// As [`Self::load_layered`].
    pub fn load_layered_for_root(
        root: &Path,
        maw_toml_path: Option<&Path>,
    ) -> Result<LayeredConfig, ConfigError> {
        let flavor = crate::model::layout::LayoutFlavor::detect_with_env(root);
        let legacy = flavor.legacy_manifold_config_path(root);
        let canonical = flavor.manifold_config_path(root);
        refuse_committed_commands(root, [Some(canonical.as_path()), legacy.as_deref()])?;
        Self::load_layered_with_legacy(&canonical, legacy.as_deref(), maw_toml_path)
    }

    fn load_layered_with_legacy(
        manifold_config_path: &Path,
        legacy_path: Option<&Path>,
        maw_toml_path: Option<&Path>,
    ) -> Result<LayeredConfig, ConfigError> {
        let base = Self::load_with_legacy(manifold_config_path, legacy_path)?;
        let config = base.config;
        let mut warnings = base.warnings;

        // In the consolidated layout `.maw/config.toml` doubles as the
        // `.maw.toml` fallback. Its `[merge]` keys were already handled by
        // the legacy fallback above; layering it again would double-warn.
        let Some(maw_toml_path) = maw_toml_path.filter(|p| Some(*p) != legacy_path) else {
            return Ok(LayeredConfig { config, warnings });
        };
        let Some(maw_merge) = read_toml_table(maw_toml_path)?
            .and_then(|mut t| t.remove("merge"))
            .and_then(|m| match m {
                toml::Value::Table(t) => Some(t),
                _ => None,
            })
        else {
            return Ok(LayeredConfig { config, warnings });
        };

        let shown = maw_toml_path.display();
        let manifold_shown = manifold_config_path.display();
        for key in maw_merge.keys() {
            if !MAW_TOML_MERGE_KEYS.contains(&key.as_str()) {
                warnings.push(format!(
                    "{shown}: [merge] key `{key}` is ignored in .maw.toml; \
                     set it in {manifold_shown} instead"
                ));
            }
        }

        if maw_merge.contains_key("validation") {
            let manifold_has_validation = read_toml_table(manifold_config_path)?
                .as_ref()
                .and_then(|t| t.get("merge"))
                .and_then(|m| m.get("validation"))
                .is_some()
                || base
                    .adopted_legacy_keys
                    .iter()
                    .any(|k| k == "merge.validation");
            if !manifold_has_validation {
                return Err(ConfigError {
                    path: Some(maw_toml_path.to_owned()),
                    message: format!(
                        "[merge.validation] is not read from this file. maw does not run commands \
                         from a file that can be committed: whoever can change it would decide \
                         what runs on your next merge.\n  \
                         To fix: move [merge.validation] to {manifold_shown}"
                    ),
                });
            }
            warnings.push(format!(
                "{shown}: [merge.validation] is not used; the one in {manifold_shown} is"
            ));
        }
        Ok(LayeredConfig { config, warnings })
    }
}

/// Sections of the deprecated `.maw/config.toml` adopted as a fallback.
///
/// These are top-level sections of the deprecated consolidated-layout
/// location; `MawConfig`'s unknown-key check skips them there. `[repo]` is written
/// to both files by `maw init` and is not adopted; any other table belongs
/// to the `.maw.toml`-fallback role of that file.
pub const LEGACY_ADOPTED_SECTIONS: &[&str] = &["merge", "workspace"];

/// `[merge]` keys of the legacy `.maw/config.toml` that belong to its
/// `.maw.toml`-fallback role (read by `MawConfig`), not to the manifold
/// config: never adopted, never warned about (bn-ggo5).
const LEGACY_MAW_TOML_ONLY_MERGE_KEYS: &[&str] = &["auto_resolve_from_main"];

/// Result of [`ManifoldConfig::load_with_legacy`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedConfig {
    /// The effective configuration.
    pub config: ManifoldConfig,
    /// Deprecation / shadowing warnings for the legacy location.
    pub warnings: Vec<String>,
    /// `section.key` names taken from the legacy location.
    pub adopted_legacy_keys: Vec<String>,
}

impl ManifoldConfig {
    /// Load the manifold config for a repo root from its single canonical
    /// location ([`crate::model::layout::LayoutFlavor::manifold_config_path`]),
    /// falling back per key to the deprecated consolidated-layout location
    /// (`.maw/config.toml`) with a warning (bn-2dyz).
    ///
    /// # Errors
    /// Returns [`ConfigError`] if the canonical file cannot be read or
    /// parsed. Problems with the legacy file only produce warnings.
    pub fn load_for_root(root: &Path) -> Result<ResolvedConfig, ConfigError> {
        let flavor = crate::model::layout::LayoutFlavor::detect_with_env(root);
        let legacy = flavor.legacy_manifold_config_path(root);
        let canonical = flavor.manifold_config_path(root);
        refuse_committed_commands(root, [Some(canonical.as_path()), legacy.as_deref()])?;
        Self::load_with_legacy(&canonical, legacy.as_deref())
    }

    /// [`Self::load_for_root`] for callers that were handed an explicit
    /// `manifold_dir`: the legacy fallback applies only when `manifold_dir`
    /// is the layout's own manifold dir for `root`.
    ///
    /// # Errors
    /// As [`Self::load_for_root`].
    pub fn load_for_manifold_dir(
        root: &Path,
        manifold_dir: &Path,
    ) -> Result<ResolvedConfig, ConfigError> {
        let flavor = crate::model::layout::LayoutFlavor::detect_with_env(root);
        let legacy = if flavor.manifold_dir(root) == manifold_dir {
            flavor.legacy_manifold_config_path(root)
        } else {
            None
        };
        let canonical = manifold_dir.join(crate::model::layout::CONFIG_FILE);
        refuse_committed_commands(root, [Some(canonical.as_path()), legacy.as_deref()])?;
        Self::load_with_legacy(&canonical, legacy.as_deref())
    }

    /// Load `canonical`, then adopt `[merge]` / `[workspace]` keys that are
    /// set only in `legacy` (each adoption warns that the location is
    /// deprecated). A key set in both files uses the canonical value and
    /// warns if the legacy value differs. An unreadable/invalid legacy file
    /// is ignored with a warning.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if `canonical` cannot be read or parsed.
    pub fn load_with_legacy(
        canonical: &Path,
        legacy: Option<&Path>,
    ) -> Result<ResolvedConfig, ConfigError> {
        let config = Self::load(canonical)?;
        let mut resolved = ResolvedConfig {
            config,
            warnings: Vec::new(),
            adopted_legacy_keys: Vec::new(),
        };
        let Some(legacy) = legacy else {
            return Ok(resolved);
        };
        let legacy_table = match read_toml_table(legacy) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(resolved),
            Err(e) => {
                resolved
                    .warnings
                    .push(format!("ignoring deprecated manifold settings: {e}"));
                return Ok(resolved);
            }
        };
        let mut merged = read_toml_table(canonical)?.unwrap_or_default();
        let (legacy_shown, canonical_shown) = (legacy.display(), canonical.display());
        let mut deprecations = Vec::new();
        for section in LEGACY_ADOPTED_SECTIONS {
            let Some(toml::Value::Table(legacy_section)) = legacy_table.get(*section) else {
                continue;
            };
            let target = merged
                .entry((*section).to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            let Some(target) = target.as_table_mut() else {
                continue; // canonical parse would have failed already
            };
            for (key, value) in legacy_section {
                if *section == "merge" && LEGACY_MAW_TOML_ONLY_MERGE_KEYS.contains(&key.as_str()) {
                    continue;
                }
                match target.get(key) {
                    Some(existing) if existing != value => resolved.warnings.push(format!(
                        "{legacy_shown}: [{section}] {key} is ignored (shadowed by \
                         {canonical_shown}); remove it from the deprecated location"
                    )),
                    Some(_) => {}
                    None => {
                        target.insert(key.clone(), value.clone());
                        resolved
                            .adopted_legacy_keys
                            .push(format!("{section}.{key}"));
                        deprecations.push(format!(
                            "{legacy_shown}: [{section}] {key} is read from a deprecated \
                             location; move it to {canonical_shown}"
                        ));
                    }
                }
            }
        }
        if resolved.adopted_legacy_keys.is_empty() {
            return Ok(resolved);
        }
        match toml::Value::Table(merged).try_into::<Self>() {
            Ok(config) => {
                resolved.config = config;
                resolved.warnings.extend(deprecations);
            }
            Err(e) => {
                resolved.adopted_legacy_keys.clear();
                resolved.warnings.push(format!(
                    "{legacy_shown}: ignoring deprecated manifold settings ({}); \
                     set them in {canonical_shown}",
                    e.message()
                ));
            }
        }
        Ok(resolved)
    }
}

/// Refuse config files that define commands and are committed (bn-39cwb).
///
/// maw runs commands only from a config that is local to this checkout. Git
/// ignores the manifold config, but it can be added by force, and then comes
/// with every clone and merge. A symlink or a nested repository on the way to
/// the file can bring in committed content too, so neither is followed.
///
/// # Errors
/// Returns [`ConfigError`] naming the file, or if git cannot be asked.
pub fn refuse_committed_commands<'a>(
    root: &Path,
    files: impl IntoIterator<Item = Option<&'a Path>>,
) -> Result<(), ConfigError> {
    for file in files.into_iter().flatten() {
        // An unreadable file is reported by whoever loads it.
        let Ok(Some(table)) = read_toml_table(file) else {
            continue;
        };
        if !defines_commands(&table) {
            continue;
        }
        if let Some(detour) = detour(root, file) {
            return Err(ConfigError {
                path: Some(file.to_owned()),
                message: format!(
                    "this file defines commands, but {detour}. maw runs commands only from a \
                     local file, and cannot tell who can change this one.\n  \
                     To fix: put a plain file there. Read the commands before you copy them."
                ),
            });
        }
        let committed = committed_part(root, file).map_err(|e| ConfigError {
            path: Some(file.to_owned()),
            message: format!("could not check whether git tracks this file: {e}"),
        })?;
        if let Some(part) = committed {
            let part = part.display();
            return Err(ConfigError {
                path: Some(file.to_owned()),
                message: format!(
                    "this file defines commands and is committed ({part}). maw does not run \
                     commands from a file that can be committed: whoever can change it would \
                     decide what runs on your next merge.\n  \
                     To fix: read its commands; if you want them, keep the file but take it out \
                     of git: git rm -r --cached {part} && git commit -m \"chore: untrack the local maw config\""
                ),
            });
        }
    }
    Ok(())
}

/// Does a manifold config make maw run something?
fn defines_commands(config: &toml::Table) -> bool {
    let Some(merge) = config.get("merge") else {
        return false;
    };
    let validation = merge.get("validation").is_some_and(|v| {
        ["command", "commands", "preset"]
            .iter()
            .any(|key| v.get(key).is_some())
    });
    let drivers = merge
        .get("drivers")
        .and_then(toml::Value::as_array)
        .is_some_and(|drivers| drivers.iter().any(|d| d.get("command").is_some()));
    validation || drivers
}

/// Why the bytes read from `file` may not be those of a plain file below
/// `root`: a symlink, or another repository, on the way there.
fn detour(root: &Path, file: &Path) -> Option<String> {
    let Ok(relative) = file.strip_prefix(root) else {
        return Some(format!("it is not below {}", root.display()));
    };
    let mut at = root.to_owned();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Some(format!("its path has a '{}'", part.as_os_str().display()));
        }
        at.push(part);
        let shown = at.strip_prefix(root).unwrap_or(&at).display().to_string();
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Some(format!("{shown} is a symlink"));
            }
            Ok(_) => {}
            Err(e) => return Some(format!("{shown} cannot be checked: {e}")),
        }
        if at != file && std::fs::symlink_metadata(at.join(".git")).is_ok() {
            return Some(format!("{shown} is a git repository of its own"));
        }
    }
    None
}

/// The part of `file`'s path below `root` that git tracks in the checkout at
/// `root`: the file itself, or a parent of it.
fn committed_part(
    root: &Path,
    file: &Path,
) -> Result<Option<std::path::PathBuf>, maw_git::GitError> {
    use maw_git::GitRepo as _;

    // No repository, or a bare one (the v2 layout): nothing here is a checkout.
    if !root.join(".git").exists() {
        return Ok(None);
    }
    let repo = maw_git::GixRepo::open(root)?;
    if repo.workdir().is_none() {
        return Ok(None);
    }
    let Ok(relative) = file.strip_prefix(root) else {
        return Ok(None);
    };
    let index = repo.read_index()?;
    let head = repo.rev_parse_opt("HEAD")?;
    for part in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        // Without case: `.MAW` is `.maw` on some file systems.
        let name = part.to_string_lossy();
        let in_index = index.iter().any(|e| e.path.eq_ignore_ascii_case(&name));
        // The index can be out of step with the last commit.
        let in_head = match head {
            Some(head) => repo.blob_oid_at_commit(head, part)?.is_some(),
            None => false,
        };
        if in_index || in_head {
            return Ok(Some(part.to_owned()));
        }
    }
    Ok(None)
}

/// Read a TOML file as a raw table; `Ok(None)` if it does not exist.
fn read_toml_table(path: &Path) -> Result<Option<toml::Table>, ConfigError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(ConfigError {
                path: Some(path.to_owned()),
                message: format!("could not read file: {e}"),
            });
        }
    };
    contents
        .parse::<toml::Table>()
        .map(Some)
        .map_err(|e| ConfigError {
            path: Some(path.to_owned()),
            message: e.message().to_owned(),
        })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_all_fields() {
        let cfg = ManifoldConfig::default();
        assert_eq!(cfg.repo.branch, "main");
        assert_eq!(cfg.workspace.backend, BackendKind::Auto);
        assert!(cfg.workspace.git_compat_refs);
        assert_eq!(cfg.merge.validation.command, None);
        assert!(cfg.merge.validation.commands.is_empty());
        assert_eq!(cfg.merge.validation.timeout_seconds, 60);
        assert_eq!(cfg.merge.validation.on_failure, OnFailure::BlockQuarantine);
        assert!(!cfg.merge.validation.has_commands());
        assert!(cfg.merge.drivers.is_empty());

        let defaults = cfg.merge.effective_drivers();
        assert!(
            defaults
                .iter()
                .any(|d| d.match_glob == "Cargo.lock" && d.kind == MergeDriverKind::Regenerate)
        );
        assert!(
            defaults
                .iter()
                .any(|d| d.match_glob == "package-lock.json"
                    && d.kind == MergeDriverKind::Regenerate)
        );
    }

    #[test]
    fn parse_empty_string() {
        let cfg = ManifoldConfig::parse("").expect("operation should succeed");
        assert_eq!(cfg, ManifoldConfig::default());
    }

    #[test]
    fn parse_full_config() {
        let toml = r#"
[repo]
branch = "develop"

[workspace]
backend = "git-worktree"

[merge.validation]
command = "cargo test"
timeout_seconds = 120
on_failure = "block"

[[merge.drivers]]
match = "Cargo.lock"
kind = "regenerate"
command = "cargo generate-lockfile"

[[merge.drivers]]
match = "generated/**"
kind = "theirs"
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.repo.branch, "develop");
        assert_eq!(cfg.workspace.backend, BackendKind::GitWorktree);
        assert!(cfg.workspace.git_compat_refs);
        assert_eq!(cfg.merge.validation.command.as_deref(), Some("cargo test"));
        assert_eq!(cfg.merge.validation.timeout_seconds, 120);
        assert_eq!(cfg.merge.validation.on_failure, OnFailure::Block);
        assert_eq!(cfg.merge.drivers.len(), 2);
        assert_eq!(cfg.merge.drivers[0].match_glob, "Cargo.lock");
        assert_eq!(cfg.merge.drivers[0].kind, MergeDriverKind::Regenerate);
        assert_eq!(
            cfg.merge.drivers[0].command.as_deref(),
            Some("cargo generate-lockfile")
        );
        assert_eq!(cfg.merge.drivers[1].match_glob, "generated/**");
        assert_eq!(cfg.merge.drivers[1].kind, MergeDriverKind::Theirs);
        assert!(cfg.merge.drivers[1].command.is_none());
    }

    #[test]
    fn append_only_defaults_empty() {
        let cfg = ManifoldConfig::default();
        assert!(cfg.merge.append_only.is_empty());
    }

    #[test]
    fn parse_append_only_globs() {
        let toml = r#"
[merge]
append_only = [".bones/events/*.events", "CHANGELOG.md"]
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(
            cfg.merge.append_only,
            vec![
                ".bones/events/*.events".to_owned(),
                "CHANGELOG.md".to_owned(),
            ]
        );
    }

    #[test]
    fn parse_workspace_git_compat_refs_false() {
        let toml = r#"
[workspace]
backend = "git-worktree"
git_compat_refs = false
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.workspace.backend, BackendKind::GitWorktree);
        assert!(!cfg.workspace.git_compat_refs);
    }

    #[test]
    fn parse_commands_array() {
        let toml = r#"
[merge.validation]
commands = ["cargo check", "cargo test"]
timeout_seconds = 120
on_failure = "block"
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.merge.validation.command, None);
        assert_eq!(
            cfg.merge.validation.commands,
            vec!["cargo check", "cargo test"]
        );
        assert_eq!(
            cfg.merge.validation.effective_commands(),
            vec!["cargo check", "cargo test"]
        );
        assert!(cfg.merge.validation.has_commands());
    }

    #[test]
    fn parse_command_and_commands_together() {
        let toml = r#"
[merge.validation]
command = "cargo fmt --check"
commands = ["cargo check", "cargo test"]
on_failure = "block-quarantine"
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(
            cfg.merge.validation.effective_commands(),
            vec!["cargo fmt --check", "cargo check", "cargo test"]
        );
    }

    #[test]
    fn parse_partial_config_uses_defaults() {
        let toml = r#"
[repo]
branch = "trunk"
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.repo.branch, "trunk");
        // Everything else is default.
        assert_eq!(cfg.workspace.backend, BackendKind::Auto);
        assert!(cfg.workspace.git_compat_refs);
        assert_eq!(cfg.merge.validation.timeout_seconds, 60);
        assert!(cfg.merge.validation.commands.is_empty());
    }

    #[test]
    fn parse_rejects_unknown_top_level_field() {
        let toml = r"
unknown_field = true
";
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("unknown field"),
            "error should mention unknown field: {}",
            err.message
        );
    }

    #[test]
    fn parse_rejects_unknown_nested_field() {
        let toml = r#"
[repo]
branch = "main"
extra = "oops"
"#;
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("unknown field"),
            "error should mention unknown field: {}",
            err.message
        );
    }

    #[test]
    fn parse_rejects_invalid_backend() {
        let toml = r#"
[workspace]
backend = "quantum-teleport"
"#;
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("unknown variant"),
            "error should mention unknown variant: {}",
            err.message
        );
    }

    #[test]
    fn parse_rejects_invalid_on_failure() {
        let toml = r#"
[merge.validation]
on_failure = "explode"
"#;
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("unknown variant"),
            "error should mention unknown variant: {}",
            err.message
        );
    }

    #[test]
    fn parse_includes_line_number_on_error() {
        let toml = "good = 1\n[repo]\nbranch = 42\n";
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("line"),
            "error should include line number: {}",
            err.message
        );
    }

    // -- load_layered (bn-ila3) --

    fn write(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).expect("write");
        p
    }

    #[test]
    fn layered_maw_toml_validation_alone_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let maw = write(
            dir.path(),
            ".maw.toml",
            "[merge.validation]\ncommand = \"cargo test\"\n",
        );
        let manifold = write(dir.path(), "config.toml", "[repo]\nbranch = \"main\"\n");
        let missing = dir.path().join("nope.toml");
        for path in [&manifold, &missing] {
            let err = ManifoldConfig::load_layered(path, Some(&maw)).expect_err("refused");
            let text = err.to_string();
            assert!(text.contains(".maw.toml"), "{text}");
            assert!(text.contains(&path.display().to_string()), "{text}");
        }
    }

    #[test]
    fn defines_commands_finds_every_kind() {
        let yes = [
            "[merge.validation]\ncommand = \"x\"",
            "[merge.validation]\ncommands = [\"x\"]",
            "[merge.validation]\npreset = \"auto\"",
            "[[merge.drivers]]\nmatch = \"a\"\nkind = \"regenerate\"\ncommand = \"x\"",
        ];
        let no = [
            "",
            "[merge]\nauto_absorb_ff = false",
            "[merge.validation]\ntimeout_seconds = 5",
            "[[merge.drivers]]\nmatch = \"a\"\nkind = \"ours\"",
        ];
        let has = |src: &str| defines_commands(&src.parse().expect("toml"));
        assert!(yes.into_iter().all(has));
        assert!(!no.into_iter().any(has));
    }

    #[test]
    fn layered_manifold_validation_wins_and_warns_about_shadowed_maw_toml() {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifold = write(
            dir.path(),
            "config.toml",
            "[merge.validation]\ncommand = \"make check\"\n",
        );
        let maw = write(
            dir.path(),
            ".maw.toml",
            "[merge.validation]\ncommand = \"cargo test\"\n",
        );
        let l = ManifoldConfig::load_layered(&manifold, Some(&maw)).expect("load");
        assert_eq!(
            l.config.merge.validation.command.as_deref(),
            Some("make check")
        );
        assert_eq!(l.warnings.len(), 1);
        assert!(l.warnings[0].contains("not used"), "{:?}", l.warnings);
    }

    #[test]
    fn layered_warns_on_ignored_maw_toml_merge_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifold = dir.path().join("config.toml");
        let maw = write(
            dir.path(),
            ".maw.toml",
            "[merge]\nauto_resolve_from_main = []\nappend_only = [\"x\"]\n",
        );
        let l = ManifoldConfig::load_layered(&manifold, Some(&maw)).expect("load");
        assert_eq!(l.warnings.len(), 1, "{:?}", l.warnings);
        assert!(l.warnings[0].contains("append_only"));
        assert!(l.config.merge.append_only.is_empty());
        assert!(!l.config.merge.validation.has_commands());
    }

    #[test]
    fn load_missing_file_returns_defaults() {
        let cfg = ManifoldConfig::load(Path::new("/nonexistent/config.toml"))
            .expect("operation should succeed");
        assert_eq!(cfg, ManifoldConfig::default());
    }

    #[test]
    fn load_existing_file() {
        let dir = tempfile::tempdir().expect("operation should succeed");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[repo]
branch = "release"
"#,
        )
        .expect("operation should succeed");
        let cfg = ManifoldConfig::load(&path).expect("operation should succeed");
        assert_eq!(cfg.repo.branch, "release");
    }

    #[test]
    fn load_invalid_file_shows_path() {
        let dir = tempfile::tempdir().expect("operation should succeed");
        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "not valid [[[toml").expect("operation should succeed");
        let err = ManifoldConfig::load(&path).expect_err("operation should fail");
        assert_eq!(err.path.as_deref(), Some(path.as_path()));
        assert!(!err.message.is_empty());
    }

    // -- BackendKind Display --

    #[test]
    fn backend_kind_display() {
        assert_eq!(format!("{}", BackendKind::Auto), "auto");
        assert_eq!(format!("{}", BackendKind::GitWorktree), "git-worktree");
        assert_eq!(format!("{}", BackendKind::Reflink), "reflink");
        assert_eq!(format!("{}", BackendKind::Overlay), "overlay");
        assert_eq!(format!("{}", BackendKind::Copy), "copy");
    }

    // -- OnFailure Display --

    #[test]
    fn on_failure_display() {
        assert_eq!(format!("{}", OnFailure::Warn), "warn");
        assert_eq!(format!("{}", OnFailure::Block), "block");
        assert_eq!(format!("{}", OnFailure::Quarantine), "quarantine");
        assert_eq!(
            format!("{}", OnFailure::BlockQuarantine),
            "block+quarantine"
        );
    }

    // -- MergeDriverKind Display --

    #[test]
    fn merge_driver_kind_display() {
        assert_eq!(format!("{}", MergeDriverKind::Regenerate), "regenerate");
        assert_eq!(format!("{}", MergeDriverKind::Ours), "ours");
        assert_eq!(format!("{}", MergeDriverKind::Theirs), "theirs");
    }

    // -- All BackendKind variants parse --

    #[test]
    fn all_backend_kinds_parse() {
        for (input, expected) in [
            ("auto", BackendKind::Auto),
            ("git-worktree", BackendKind::GitWorktree),
            ("reflink", BackendKind::Reflink),
            ("overlay", BackendKind::Overlay),
            ("copy", BackendKind::Copy),
        ] {
            let toml = format!("[workspace]\nbackend = \"{input}\"");
            let cfg = ManifoldConfig::parse(&toml).expect("operation should succeed");
            assert_eq!(cfg.workspace.backend, expected, "variant: {input}");
        }
    }

    // -- All OnFailure variants parse --

    #[test]
    fn all_on_failure_variants_parse() {
        for (input, expected) in [
            ("warn", OnFailure::Warn),
            ("block", OnFailure::Block),
            ("quarantine", OnFailure::Quarantine),
            ("block-quarantine", OnFailure::BlockQuarantine),
        ] {
            let toml = format!("[merge.validation]\non_failure = \"{input}\"");
            let cfg = ManifoldConfig::parse(&toml).expect("operation should succeed");
            assert_eq!(
                cfg.merge.validation.on_failure, expected,
                "variant: {input}"
            );
        }
    }

    // -- ConfigError Display --

    #[test]
    fn config_error_display_with_path() {
        let err = ConfigError {
            path: Some(std::path::PathBuf::from("/repo/.manifold/config.toml")),
            message: "bad field".to_owned(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("/repo/.manifold/config.toml"));
        assert!(msg.contains("bad field"));
    }

    #[test]
    fn config_error_display_without_path() {
        let err = ConfigError {
            path: None,
            message: "parse error".to_owned(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("config error"));
        assert!(msg.contains("parse error"));
    }

    // -- LanguagePreset --

    #[test]
    fn language_preset_display() {
        assert_eq!(format!("{}", LanguagePreset::Auto), "auto");
        assert_eq!(format!("{}", LanguagePreset::Rust), "rust");
        assert_eq!(format!("{}", LanguagePreset::Python), "python");
        assert_eq!(format!("{}", LanguagePreset::TypeScript), "typescript");
    }

    #[test]
    fn language_preset_commands_rust() {
        let cmds = LanguagePreset::Rust.commands();
        assert_eq!(cmds, &["cargo check", "cargo test --no-run"]);
    }

    #[test]
    fn language_preset_commands_python() {
        let cmds = LanguagePreset::Python.commands();
        assert_eq!(cmds, &["python -m py_compile", "pytest -q --co"]);
    }

    #[test]
    fn language_preset_commands_typescript() {
        let cmds = LanguagePreset::TypeScript.commands();
        assert_eq!(cmds, &["tsc --noEmit"]);
    }

    #[test]
    fn language_preset_auto_has_no_commands() {
        // Auto is resolved externally via detect_language_preset.
        assert!(LanguagePreset::Auto.commands().is_empty());
    }

    #[test]
    fn all_language_presets_parse() {
        for (input, expected) in [
            ("auto", LanguagePreset::Auto),
            ("rust", LanguagePreset::Rust),
            ("python", LanguagePreset::Python),
            ("typescript", LanguagePreset::TypeScript),
        ] {
            let toml = format!("[merge.validation]\npreset = \"{input}\"");
            let cfg = ManifoldConfig::parse(&toml).expect("operation should succeed");
            assert_eq!(
                cfg.merge
                    .validation
                    .preset
                    .as_ref()
                    .expect("operation should succeed"),
                &expected,
                "variant: {input}"
            );
        }
    }

    #[test]
    fn validation_config_preset_defaults_to_none() {
        let cfg = ManifoldConfig::default();
        assert!(cfg.merge.validation.preset.is_none());
    }

    #[test]
    fn validation_config_has_any_validation_with_preset() {
        let cfg = ManifoldConfig::parse("[merge.validation]\npreset = \"rust\"")
            .expect("operation should succeed");
        assert!(cfg.merge.validation.has_any_validation());
        // No explicit commands set
        assert!(!cfg.merge.validation.has_commands());
    }

    #[test]
    fn validation_config_has_any_validation_with_command() {
        let cfg = ManifoldConfig::parse("[merge.validation]\ncommand = \"cargo test\"")
            .expect("operation should succeed");
        assert!(cfg.merge.validation.has_any_validation());
        assert!(cfg.merge.validation.has_commands());
    }

    #[test]
    fn validation_config_has_no_validation_by_default() {
        let cfg = ManifoldConfig::default();
        assert!(!cfg.merge.validation.has_any_validation());
    }

    #[test]
    fn parse_preset_with_explicit_commands_coexist() {
        // Explicit commands take precedence over preset in resolve_commands,
        // but both can be specified in TOML.
        let toml = r#"
[merge.validation]
command = "cargo fmt --check"
preset = "rust"
on_failure = "block"
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(
            cfg.merge.validation.command.as_deref(),
            Some("cargo fmt --check")
        );
        assert_eq!(cfg.merge.validation.preset, Some(LanguagePreset::Rust));
        // effective_commands only returns explicit (not preset)
        assert_eq!(
            cfg.merge.validation.effective_commands(),
            vec!["cargo fmt --check"]
        );
        assert!(cfg.merge.validation.has_any_validation());
    }

    #[test]
    fn parse_rejects_invalid_language_preset() {
        let toml = "[merge.validation]\npreset = \"cobol\"";
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("unknown variant"),
            "expected 'unknown variant' but got: {}",
            err.message
        );
    }

    // -----------------------------------------------------------------------
    // AST merge config tests
    // -----------------------------------------------------------------------

    #[test]
    fn ast_config_defaults_to_all_packs() {
        let cfg = ManifoldConfig::default();
        assert!(
            cfg.merge.ast.languages.is_empty(),
            "explicit language list should default to empty"
        );
        assert!(
            cfg.merge.ast.packs.contains(&AstLanguagePack::Core),
            "AST core pack should be enabled by default"
        );
        assert!(
            cfg.merge.ast.packs.contains(&AstLanguagePack::Web),
            "AST web pack should be enabled by default"
        );
        assert!(
            cfg.merge.ast.packs.contains(&AstLanguagePack::Backend),
            "AST backend pack should be enabled by default"
        );
        assert_eq!(cfg.merge.ast.semantic_false_positive_budget_pct, 5);
        assert_eq!(cfg.merge.ast.semantic_min_confidence, 70);
    }

    #[test]
    fn parse_ast_config_all_languages() {
        let toml = r#"
[merge.ast]
languages = ["rust", "python", "typescript"]
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.merge.ast.languages.len(), 3);
        assert!(cfg.merge.ast.languages.contains(&AstConfigLanguage::Rust));
        assert!(cfg.merge.ast.languages.contains(&AstConfigLanguage::Python));
        assert!(
            cfg.merge
                .ast
                .languages
                .contains(&AstConfigLanguage::TypeScript)
        );
    }

    #[test]
    fn parse_ast_config_single_language() {
        let toml = r#"
[merge.ast]
languages = ["rust"]
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.merge.ast.languages.len(), 1);
        assert_eq!(cfg.merge.ast.languages[0], AstConfigLanguage::Rust);
    }

    #[test]
    fn parse_ast_config_ts_alias() {
        let toml = r#"
[merge.ast]
languages = ["ts"]
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.merge.ast.languages.len(), 1);
        assert_eq!(cfg.merge.ast.languages[0], AstConfigLanguage::TypeScript);
    }

    #[test]
    fn parse_ast_config_javascript_and_go() {
        let toml = r#"
[merge.ast]
languages = ["javascript", "go"]
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.merge.ast.languages.len(), 2);
        assert!(
            cfg.merge
                .ast
                .languages
                .contains(&AstConfigLanguage::JavaScript)
        );
        assert!(cfg.merge.ast.languages.contains(&AstConfigLanguage::Go));
    }

    #[test]
    fn parse_ast_config_packs_and_semantic_thresholds() {
        let toml = r#"
[merge.ast]
packs = ["core", "web"]
semantic_false_positive_budget_pct = 3
semantic_min_confidence = 80
"#;
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert_eq!(cfg.merge.ast.packs.len(), 2);
        assert!(cfg.merge.ast.packs.contains(&AstLanguagePack::Core));
        assert!(cfg.merge.ast.packs.contains(&AstLanguagePack::Web));
        assert_eq!(cfg.merge.ast.semantic_false_positive_budget_pct, 3);
        assert_eq!(cfg.merge.ast.semantic_min_confidence, 80);
    }

    #[test]
    fn parse_ast_config_empty_languages() {
        let toml = r"
[merge.ast]
languages = []
";
        let cfg = ManifoldConfig::parse(toml).expect("operation should succeed");
        assert!(cfg.merge.ast.languages.is_empty());
    }

    #[test]
    fn parse_ast_config_rejects_unknown_language() {
        let toml = r#"
[merge.ast]
languages = ["cobol"]
"#;
        let err = ManifoldConfig::parse(toml).expect_err("operation should fail");
        assert!(
            err.message.contains("unknown variant"),
            "expected 'unknown variant' but got: {}",
            err.message
        );
    }

    // -- bn-2dyz: single canonical manifold config + legacy fallback --------

    fn consolidated_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".maw").join("manifold")).expect("mkdir");
        dir
    }

    #[test]
    fn load_for_root_reads_canonical_manifold_config_in_consolidated_layout() {
        let dir = consolidated_root();
        let root = dir.path();
        write(
            &root.join(".maw").join("manifold"),
            "config.toml",
            "[merge]\nauto_absorb_ff = false\n",
        );
        // Bootstrap file as `maw init` writes it: [repo] only.
        write(
            &root.join(".maw"),
            "config.toml",
            "[repo]\nbranch = \"main\"\n",
        );
        let r = ManifoldConfig::load_for_root(root).expect("load");
        assert!(!r.config.merge.auto_absorb_ff);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert!(r.adopted_legacy_keys.is_empty());
    }

    #[test]
    fn load_for_root_adopts_legacy_only_key_with_deprecation_warning() {
        let dir = consolidated_root();
        let root = dir.path();
        write(
            &root.join(".maw").join("manifold"),
            "config.toml",
            "[repo]\nbranch = \"main\"\n",
        );
        write(
            &root.join(".maw"),
            "config.toml",
            "[repo]\nbranch = \"main\"\n[merge]\nauto_rebase_siblings = false\n",
        );
        let r = ManifoldConfig::load_for_root(root).expect("load");
        assert!(!r.config.merge.auto_rebase_siblings);
        assert_eq!(r.adopted_legacy_keys, vec!["merge.auto_rebase_siblings"]);
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert!(r.warnings[0].contains("deprecated"), "{:?}", r.warnings);
        assert!(
            r.warnings[0].contains("manifold/config.toml"),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn load_for_root_canonical_wins_over_conflicting_legacy_key() {
        let dir = consolidated_root();
        let root = dir.path();
        write(
            &root.join(".maw").join("manifold"),
            "config.toml",
            "[merge]\nauto_absorb_ff = false\n",
        );
        write(
            &root.join(".maw"),
            "config.toml",
            "[merge]\nauto_absorb_ff = true\n",
        );
        let r = ManifoldConfig::load_for_root(root).expect("load");
        assert!(!r.config.merge.auto_absorb_ff, "canonical must win");
        assert!(r.adopted_legacy_keys.is_empty());
        assert!(
            r.warnings.iter().any(|w| w.contains("shadowed")),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn load_for_root_ignores_invalid_legacy_with_warning() {
        let dir = consolidated_root();
        let root = dir.path();
        write(
            &root.join(".maw"),
            "config.toml",
            "[merge]\nno_such_key = 1\n",
        );
        let r = ManifoldConfig::load_for_root(root).expect("load");
        assert_eq!(r.config, ManifoldConfig::default());
        assert!(r.adopted_legacy_keys.is_empty());
        assert!(
            r.warnings.iter().any(|w| w.contains("ignoring")),
            "{:?}",
            r.warnings
        );
    }

    /// bn-ggo5: in the consolidated layout `.maw/config.toml` is also the
    /// `.maw.toml` fallback, so it may legitimately hold `[merge]
    /// auto_resolve_from_main` (a `.maw.toml` key the manifold schema does
    /// not have). That key must not poison the legacy adoption of real
    /// manifold keys next to it, and must not be reported as something to
    /// move into the manifold config (doing so would make that file fail to
    /// parse and every merge fail).
    #[test]
    fn load_for_root_legacy_maw_toml_only_key_does_not_block_adoption() {
        let dir = consolidated_root();
        let root = dir.path();
        write(
            &root.join(".maw"),
            "config.toml",
            "[repo]\nbranch = \"main\"\n[merge]\nauto_resolve_from_main = [\".beads/**\"]\nauto_absorb_ff = false\n",
        );
        let r = ManifoldConfig::load_for_root(root).expect("load");
        assert!(!r.config.merge.auto_absorb_ff, "legacy key must be adopted");
        assert_eq!(r.adopted_legacy_keys, vec!["merge.auto_absorb_ff"]);
        assert!(
            !r.warnings
                .iter()
                .any(|w| w.contains("auto_resolve_from_main")),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn load_for_root_v2_has_no_legacy_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join(".manifold")).expect("mkdir");
        std::fs::create_dir_all(root.join(".maw")).expect("mkdir");
        write(
            &root.join(".maw"),
            "config.toml",
            "[merge]\nauto_absorb_ff = false\n",
        );
        let r = ManifoldConfig::load_for_root(root).expect("load");
        assert!(r.config.merge.auto_absorb_ff);
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn load_layered_for_root_does_not_double_layer_legacy_as_maw_toml() {
        let dir = consolidated_root();
        let root = dir.path();
        let legacy = write(
            &root.join(".maw"),
            "config.toml",
            "[merge]\nauto_absorb_ff = false\n[merge.validation]\ncommand = \"true\"\n",
        );
        // `.maw/config.toml` is also the `.maw.toml` fallback in this layout.
        let l = ManifoldConfig::load_layered_for_root(root, Some(&legacy)).expect("load");
        assert!(!l.config.merge.auto_absorb_ff);
        assert_eq!(l.config.merge.validation.command.as_deref(), Some("true"));
        assert!(
            !l.warnings
                .iter()
                .any(|w| w.contains("ignored in .maw.toml")),
            "{:?}",
            l.warnings
        );
    }
}
