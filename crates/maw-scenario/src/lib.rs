//! Driver-agnostic scenario plan generator for maw (T1.2 substrate, T2.1 factor).
//!
//! # What this crate is
//!
//! Implements the **driver-agnostic plan stream** specified in
//! `notes/sg1-dst-architecture.md` §2 — the single shared substrate consumed
//! by **both** SG1's in-process model driver (T1.3/T1.4/T1.5/T1.6) **and**
//! SG2's real-agent benchmark driver (T2.1 / T2.2 / T2.3). The phrase from
//! the architecture doc is "**build once, drive two ways**" and this crate
//! is the "built once" half — both drivers consume the SAME `ScenarioPlan`,
//! emitted by the SAME `ScenarioGenerator`, so the seed-determinism guarantee
//! is shared.
//!
//! A pure, deterministic, side-effect-free generator. It:
//!
//! - **Never** calls `maw`, **never** spawns a process, **never** links the
//!   merge FSM, **never** touches the disk.
//! - Knows only the **abstract** model state (workspace set, per-workspace
//!   committed/uncommitted/stale flag, in-flight merges, epoch counter) — just
//!   enough to emit only model-valid ops, yet hostile enough to reach the
//!   bn-cm63 class (concurrent destroy of a workspace that is a live merge
//!   source).
//! - Is **byte-identical for a given `(seed, profile)`** across runs and across
//!   machines (no `HashMap` iteration, no PID/host/wall-clock in the plan, no
//!   filesystem-order dependence). See [`ScenarioPlan::canonical_json`].
//!
//! # What this crate is NOT
//!
//! - Not a driver. The two drivers (in-proc and real-agent) live in
//!   `maw-assurance` (`in_proc`, behind `oracles` feature) and in the SG2
//!   benchmark harness (T2.2, bn-1sqo) respectively. They both interpret the
//!   same [`ScenarioPlan`] in their own substrates. See [`ScenarioDriver`].
//! - Not a fault implementor. The fault selection vocabulary
//!   ([`FaultSpec`]) names sites from [`CRASHABLE_BY_PHASE`] (see below);
//!   actually arming a failpoint or delivering a real `SIGKILL` is the
//!   driver's job (`maw_assurance::fault` for the in-proc/faithful drivers,
//!   `MAW_FP=...` env-bridge for the agent driver).
//!
//! # T2.1 factoring rationale (bn-4qwp)
//!
//! The pre-factor code lived at `crates/maw-assurance/src/scenario.rs` and
//! pulled in `maw-core` + `failpoints` + `tempfile` + the oracle stack
//! through the maw-assurance feature graph. The SG2 real-agent driver
//! (T2.2 bn-1sqo) and substrate adapters (T2.3 bn-mit2) need ONLY the plan
//! types and the generator — they have no use for the in-proc oracle, the
//! shrinker, or the failpoint registry. Moving the generator into this
//! sibling crate gives T2.2/T2.3 a sub-second compile surface with just
//! `rand` + `serde`. SG1's existing import path (`maw_assurance::scenario`)
//! is preserved by re-exporting this crate from `maw-assurance` behind its
//! existing `scenario` feature.
//!
//! # Hostile interleavings
//!
//! The generator can deliberately schedule a [`Op::Destroy`] of a workspace
//! that is currently a source of an in-flight [`Op::Merge`] — the
//! **bn-cm63 class**. This is the canonical acceptance test for the gate.
//! See [`tests::seed_reaches_bn_cm63_class`].
//!
//! # Determinism contract (sg1-dst-architecture.md §5)
//!
//! Each [`PlannedStep`] carries a seed-derived `git_time` that drivers MUST
//! pin into `GIT_AUTHOR_DATE` / `GIT_COMMITTER_DATE`. The plan's git_time
//! sequence is non-decreasing across the plan so committer dates make sense
//! to git. Without this pin, commit OIDs embed wall-clock time and replay is
//! not bit-exact (SP1 proved seed 42 produced two different candidate OIDs
//! until the dates were pinned).

#![allow(clippy::doc_markdown)]
#![allow(clippy::too_long_first_doc_paragraph)]

use std::collections::{BTreeMap, BTreeSet};

use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Crashable failpoint table — owned here because the generator selects from
// it. Re-exported by `maw_assurance::fault` for back-compat with the in-proc
// driver and the failpoint registry consumer.
// ---------------------------------------------------------------------------

/// The full pool of crashable `FP_*` sites, grouped by FSM phase, that the
/// seed selects from. Mirrors the canonical
/// `maw_core::failpoints::KNOWN_FAILPOINTS` table but ordered by phase so a
/// seed maps stably to a `(phase, failpoint)` pair across releases (new
/// failpoints appended per-phase do not reshuffle existing seeds for earlier
/// phases).
///
/// Owned by `maw-scenario` (not `maw-assurance::fault`) because the
/// scenario generator's [`FaultSpec::Failpoint`] selection is the load-bearing
/// use site: every driver — in-proc, faithful subprocess, real-agent — picks
/// failpoint sites by the SAME indexing into this table. `maw_assurance::fault`
/// re-exports this constant so the existing import path continues to work.
pub const CRASHABLE_BY_PHASE: &[(&str, &[&str])] = &[
    (
        "prepare",
        &[
            "FP_PREPARE_BEFORE_STATE_WRITE",
            "FP_PREPARE_AFTER_STATE_WRITE",
        ],
    ),
    (
        "build",
        &[
            "FP_BUILD_BEFORE_WORKTREE_ADD",
            "FP_BUILD_AFTER_WORKTREE_ADD",
            "FP_BUILD_BEFORE_MERGE_COMPUTE",
            "FP_BUILD_AFTER_MERGE_COMPUTE",
        ],
    ),
    (
        "validate",
        &["FP_VALIDATE_BEFORE_CHECK", "FP_VALIDATE_AFTER_CHECK"],
    ),
    (
        "commit",
        &[
            "FP_COMMIT_BEFORE_BRANCH_CAS",
            "FP_COMMIT_BETWEEN_CAS_OPS",
            "FP_COMMIT_AFTER_EPOCH_CAS",
        ],
    ),
    (
        "cleanup",
        &[
            "FP_CLEANUP_AFTER_CAPTURE",
            "FP_CLEANUP_BEFORE_DEFAULT_CHECKOUT",
            // bn-1sbjf: the two target-update windows added by bn-3jqfk and
            // bn-15fzo, in execution order inside `update_default_workspace`.
            // `FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT` is an error-style site: an
            // injected `error` is HANDLED (snapshot-failed fallback: pin the
            // in-memory capture, force checkout, repair from memory), see
            // `maw_assurance::fault::HANDLED_ERROR_FAILPOINTS`.
            // `FP_CLEANUP_AFTER_DEFAULT_CHECKOUT` is a real crash window (tree
            // already merged, user edits only in the pinned snapshot).
            // Appending here widened the cleanup phase's site range, which
            // deliberately re-pinned the op-stream digests (campaign reset).
            "FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT",
            "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT",
            // bn-36chi: the rest of the target update's crash windows,
            // appended (a deliberate re-pin of every op-stream digest, batched
            // with the soak re-pin). `FP_SNAPSHOT_AFTER_CLEAN`: the tree was
            // cleaned after the snapshot and intent, before the checkout.
            // `FP_CLEANUP_FALLBACK_AFTER_CHECKOUT` (bn-1eg2u): inside the
            // snapshot-failed fallback, after its force checkout — reached
            // only with the snapshot failing too, which drivers arm alongside
            // (`maw_assurance::fault::prerequisite_fp`).
            // `FP_CLEANUP_REPLAY_BEFORE_APPLY` (bn-1eg2u): inside the replay,
            // after the replay commit is pinned, before `stash_apply`.
            "FP_SNAPSHOT_AFTER_CLEAN",
            "FP_CLEANUP_FALLBACK_AFTER_CHECKOUT",
            "FP_CLEANUP_REPLAY_BEFORE_APPLY",
        ],
    ),
];

// ---------------------------------------------------------------------------
// Stable identifier / payload types (sg1-dst-architecture.md §2.1 placeholders)
// ---------------------------------------------------------------------------

/// Abstract workspace identifier. Stable across runs for a given seed.
///
/// In the in-proc driver this becomes a `ws/<id>/` directory name; in the
/// real-agent driver it is the same name the harness asks the agent to use.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WsId(pub String);

impl WsId {
    /// Construct a stable `WsId` from a non-negative integer slot.
    ///
    /// The format `ws-<n>` is deliberately short and matches the convention
    /// used throughout the maw test corpus.
    #[must_use]
    pub fn slot(n: usize) -> Self {
        Self(format!("ws-{n}"))
    }
}

/// The base ref a new workspace is created from. Driver-agnostic: the in-proc
/// driver maps this to a git ref; the real-agent driver passes it as
/// `--from <ref>` on the spawned `maw ws create`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum BaseRef {
    /// The configured project branch (e.g. `main`). Stable across replays.
    Main,
    /// The current epoch ref at plan-emit time. The generator never resolves
    /// this — the driver does, at apply-time.
    Epoch,
}

/// A seed-derived file edit. Content is byte-identical for a given
/// `(seed, ws, step_index, path)` so two replays yield identical blob OIDs
/// (combined with the pinned git_time, this is what makes in-proc replay
/// bit-exact per the determinism contract).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileEdit {
    /// Relative path inside the workspace.
    pub path: String,
    /// Seed-derived deterministic content.
    pub content: String,
    /// What the edit does to `path` (bn-1h9ue). [`EditKind::Write`] — the only
    /// kind any generator emitted before the `trunk_weight` knob — is the
    /// default and is omitted from the serialized form, so every pre-existing
    /// plan, corpus entry and op-stream digest is byte-identical.
    #[serde(default, skip_serializing_if = "EditKind::is_write")]
    pub kind: EditKind,
}

impl FileEdit {
    /// A plain regular-file write of `content` at `path`.
    #[must_use]
    pub fn write(path: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            content: content.into(),
            kind: EditKind::Write,
        }
    }
}

/// The worktree mutation a [`FileEdit`] performs (bn-1h9ue).
///
/// Only [`EditKind::Write`] is emitted unless a profile sets
/// [`ConditionProfile::trunk_weight`] `> 0`; the richer kinds exist so the
/// dirty-trunk soak can reach the replay paths that regressed this cycle
/// (bn-3fcbu exec bits, bn-2ygs0 symlink type changes, bn-3jqfk symlink /
/// directory capture). Every kind REPLACES whatever entry is at `path` (file,
/// symlink or directory) and creates missing parent directories, replacing a
/// non-directory that is in the way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    /// A regular (non-executable) file holding `content`.
    #[default]
    Write,
    /// Toggle the executable bit of the regular file at `path`, keeping its
    /// bytes. If `path` is not a regular file, write `content` there as an
    /// EXECUTABLE file instead.
    ExecFlip,
    /// Remove whatever is at `path` (`content` is unused).
    Delete,
    /// A symbolic link whose target is `content` (may dangle).
    Symlink,
    /// A directory at `path` holding one regular file `<path>/inner.txt` with
    /// `content` — the file<->directory type change.
    Dir,
}

impl EditKind {
    /// `true` for the default plain write (serde skip predicate).
    #[must_use]
    pub const fn is_write(&self) -> bool {
        matches!(self, Self::Write)
    }
}

/// A seed-derived value (commit message etc.) the driver renders verbatim.
///
/// Wrapping the string in a named newtype makes it explicit in the contract
/// that the value is generated, not free-form, and protects against drivers
/// "fixing it up" out-of-band (which would break bit-exact OID replay).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seeded(pub String);

/// The target of a merge. Mirrors `maw ws merge --into <target>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum Target {
    /// Merge into the default workspace (the maw v2 convention).
    Default,
    /// Merge into a named change/branch.
    Change(String),
    /// Merge into the named non-default workspace (`--into ws:<name>`), which
    /// is attached to its own branch (bn-1ldwy). The generator only ever names
    /// [`INTO_WS_TARGET`]; drivers create that workspace lazily, attached to
    /// [`INTO_WS_TARGET_BRANCH`]. The repo root / default workspace must not
    /// move.
    Workspace(String),
}

/// The persistent, branch-attached workspace every generated `--into
/// ws:<name>` merge targets (bn-1ldwy). Not a generator slot (`ws-<n>`), so no
/// generated op ever edits, merges, destroys or recovers it.
pub const INTO_WS_TARGET: &str = "sg1-attached";

/// Branch [`INTO_WS_TARGET`] is attached to. Drivers fork it from `main` when
/// they create the workspace.
pub const INTO_WS_TARGET_BRANCH: &str = "sg1-attached-br";

// ---------------------------------------------------------------------------
// FaultSpec — minimal seam interoperating with maw_assurance::fault (T1.5)
// ---------------------------------------------------------------------------

/// A driver-agnostic fault attached to a [`PlannedStep`].
///
/// This is the **interop seam** with `maw_assurance::fault` (T1.5). The generator
/// decides only *which* steps carry a fault and *where* the fault lands
/// (which FSM phase / which named failpoint). The actual arming/SIGKILL is
/// the driver's job:
///
/// - In-proc driver → translates `Failpoint{..}` to `maw_core::failpoints::set`.
/// - Faithful subprocess driver → exports `MAW_FP=...` on the spawned `maw`,
///   then delivers a real `SIGKILL` once the state file shows the target
///   phase (SP1 env bridge).
/// - Real-agent driver (T2.2) → exports `MAW_FP=...` on the spawned `maw`
///   under whichever substrate adapter (T2.3) wraps the per-arm invocation.
///
/// We deliberately keep the type tiny (no `Signal`, no `Action` enum) so the
/// generator stays serializable without pulling in OS-specific machinery.
/// Drivers that need richer info derive it from `(failpoint, phase)` —
/// `maw_assurance::fault::FaultPlan::from_seed` is the canonical translator.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum FaultSpec {
    /// No fault. Most steps.
    None,
    /// A failpoint-mediated fault landing at the given named site, in the
    /// given FSM phase. The phase is redundant with the site (the site name
    /// encodes the phase) but is included for trace-readability.
    Failpoint {
        /// Named failpoint, e.g. `"FP_COMMIT_BETWEEN_CAS_OPS"`. Must be one of
        /// the canonical sites in [`CRASHABLE_BY_PHASE`].
        name: String,
        /// FSM phase the site lives in, e.g. `"commit"`.
        phase: String,
    },
}

impl FaultSpec {
    /// `true` iff this step carries any fault.
    #[must_use]
    pub const fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }
}

// ---------------------------------------------------------------------------
// Op — driver-agnostic operation vocabulary (sg1-dst-architecture.md §2.1)
// ---------------------------------------------------------------------------

/// Driver-agnostic operation vocabulary.
///
/// Mirrors `maw`'s CLI surface AND the merge FSM phases so both drivers and
/// the oracle speak one language. The discriminant tag `"op"` in the JSON
/// makes plans grep-friendly and tool-readable.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum Op {
    /// Create workspace `ws` from `from`.
    WsCreate {
        /// New workspace id.
        ws: WsId,
        /// Base ref to create from.
        from: BaseRef,
    },
    /// Apply one or more seed-derived file edits inside `ws`.
    EditFiles {
        /// Target workspace.
        ws: WsId,
        /// Seed-derived edits, in canonical (path-sorted) order.
        files: Vec<FileEdit>,
    },
    /// Commit pending edits in `ws` with a seed-derived message.
    Commit {
        /// Target workspace.
        ws: WsId,
        /// Seed-derived commit message.
        msg: Seeded,
    },
    /// Merge source workspaces into `into`, optionally destroying the sources.
    ///
    /// Note: `srcs` is canonically sorted by `WsId` to keep the plan
    /// byte-identical regardless of how the generator selected them.
    Merge {
        /// Source workspaces (sorted).
        srcs: Vec<WsId>,
        /// Merge target.
        into: Target,
        /// Whether to destroy sources on success (`maw ws merge --destroy`).
        destroy: bool,
    },
    /// Sync `ws` to the current epoch (`maw ws sync`).
    Sync {
        /// Target workspace.
        ws: WsId,
    },
    /// Destroy `ws` (`maw ws destroy`, optionally `--force`).
    Destroy {
        /// Target workspace.
        ws: WsId,
        /// Force destroy even with unmerged work (Prime-Invariant guard
        /// captures recovery snapshot).
        force: bool,
    },
    /// Recover a destroyed workspace into `to` (`maw ws recover <ws> --to <to>`).
    Recover {
        /// Destroyed workspace to recover from.
        ws: WsId,
        /// New workspace name to materialize into.
        to: WsId,
    },
    /// Advance a workspace onto the current epoch (`maw ws advance <ws>`).
    /// Routes committed-ahead work through the guarded rebase path (bn-8flz).
    /// Only generated when a profile sets `advance_weight > 0`; the default
    /// soak profile keeps it 0 so the in-proc campaign's seed→plan stream
    /// stays byte-identical.
    Advance {
        /// Target workspace.
        ws: WsId,
    },
    /// A commit made **directly on trunk** (the default workspace's branch)
    /// **outside of maw** — i.e. a plain `git commit` on `main` in the repo
    /// root, not routed through `maw ws merge`. This is the exact arming
    /// condition for the FF-absorb / `reconcile_epoch_with_branch` path
    /// (bn-11ip / bn-rah2): it advances the branch ahead of
    /// `refs/manifold/epoch/current`, so the next merge must absorb the drift.
    ///
    /// Only generated when a profile sets `escape_weight > 0` (see
    /// [`ConditionProfile::with_escape_weight`]); the default soak profile
    /// keeps it 0, so the default-profile seed→plan byte stream (the bn-2yzz
    /// campaign) is unchanged.
    OutOfMawCommit {
        /// Seed-derived files committed on trunk, in canonical (path-sorted)
        /// order. Paths may overlap with workspace-touched `shared/*` paths
        /// (per `overlapping_edit_rate`) to exercise the FF-range-vs-sibling
        /// path-overlap classification, or be trunk-private (disjoint).
        files: Vec<FileEdit>,
        /// Seed-derived commit message.
        msg: Seeded,
    },
    /// An **uncommitted** modification to a tracked file in the default
    /// workspace (the repo root). Models the bn-1xmk killer case: a dirty
    /// tracked trunk file riding through a subsequent merge's
    /// preserve-and-replay, whose committed content may change under it.
    ///
    /// Gated on `escape_weight > 0` (see [`Op::OutOfMawCommit`]).
    DirtyTrunkWrite {
        /// Seed-derived edits written (but not committed) into the default
        /// workspace's working tree, in canonical (path-sorted) order.
        files: Vec<FileEdit>,
    },
    /// Run `maw gc`, optionally the recovery-snapshot age sweep
    /// (`--recovery-snapshots --older-than <older_than_days>`). Models the
    /// destroy-record ↔ recovery-ref lifecycle (bn-3uou): the sweep must keep
    /// destroy records coherent with the recovery refs they claim.
    ///
    /// Gated on `escape_weight > 0` (see [`Op::OutOfMawCommit`]).
    Gc {
        /// `true` ⇒ `maw gc --recovery-snapshots` (also age-sweeps recovery
        /// refs and prunes desynced destroy records). `false` ⇒ plain
        /// `maw gc` (epoch GC + dangling head-ref self-heal only).
        recovery_snapshots: bool,
        /// Age threshold in days for the recovery-snapshot sweep. `0` drains
        /// the whole recover queue (the most hostile setting for bn-3uou).
        older_than_days: u64,
    },
    /// Poison one tracked file in `ws` with **stale bytes of the same length**
    /// and then mask the index stat cache so every status-shaped query — `git
    /// status`, `git diff HEAD`, gix's `status_head_to_worktree` — reports the
    /// workspace CLEAN (bn-22jy).
    ///
    /// # Why the DST needs this primitive
    ///
    /// This is the on-disk signature of the bn-p3m9 field report, and it is the
    /// **arming condition** for two production guards that no other generator
    /// op can reach:
    ///
    /// * bn-154g — `maw ws sync`'s fast-forward `checkout_detach` overwrites
    ///   the whole worktree, so it must PIN the divergent bytes to a
    ///   `refs/manifold/recovery/<ws>/materialize-*` ref **before** the
    ///   checkout; afterwards the evidence is gone.
    /// * bn-3gba — `verify_clean_materialization`'s post-hoc
    ///   detect → pin → repair path.
    ///
    /// Both refuse to run on a *visibly* dirty workspace, so an ordinary
    /// [`Op::EditFiles`] can never arm them: the sync is simply refused. Only a
    /// divergence git itself calls clean gets past the front door — which is
    /// precisely what this op manufactures.
    ///
    /// # Determinism
    ///
    /// The stale bytes are derived from `nonce` and stretched to the victim
    /// file's exact length by the driver, so the plan stays a pure function of
    /// the seed while the payload adapts to whatever the file contains.
    ///
    /// Gated on `corrupt_weight > 0` (see
    /// [`ConditionProfile::with_corrupt_weight`]); the default soak profile
    /// keeps it 0, so the default-profile seed→plan byte stream (the bn-2yzz
    /// campaign) is unchanged — pinned by
    /// [`DEFAULT_PROFILE_OP_STREAM_DIGEST`].
    CorruptWorktreeStatMasked {
        /// Workspace whose worktree is poisoned. Never the default workspace:
        /// trunk's dirty-byte lifecycle is [`Op::DirtyTrunkWrite`]'s territory.
        ws: WsId,
        /// Preferred tracked path to poison, when the abstract model knows one
        /// this workspace has committed. `None` ⇒ "driver picks", which it does
        /// deterministically (the first path in `HEAD` that is a non-empty
        /// regular file currently equal to its HEAD blob). The hint is advisory
        /// for the same reason [`Op::EditFiles`] may target a workspace whose
        /// create failed: the abstract model is not a replica of the repo.
        path: Option<String>,
        /// Seed-derived nonce selecting the stale byte pattern. The driver
        /// stretches it to the victim's exact length so `(size, mtime)` — the
        /// whole of `core.checkStat = minimal` — still matches the index entry.
        nonce: u64,
    },
}

// ---------------------------------------------------------------------------
// ConditionProfile (sg1-dst-architecture.md §2.1)
// ---------------------------------------------------------------------------

/// All knobs the seed parameterises. One profile = one knob vector.
///
/// All values are clamped at plan-emit time (`new` / `Default`); rates outside
/// `[0.0, 1.0]` and a `concurrency_degree` of 0 are coerced to safe values so
/// a malformed external profile cannot silently produce a nonsensical plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConditionProfile {
    /// Parallel in-flight ops the generator targets. `>= 1`.
    pub concurrency_degree: u8,
    /// Per-step probability of carrying a kill/failpoint fault.
    pub mid_op_kill_prob: f64,
    /// Per-edit probability of two workspaces editing the same path
    /// (forces diff3).
    pub overlapping_edit_rate: f64,
    /// Per-step probability of leaving a workspace un-synced across an
    /// epoch bump (the bn-7phd "stale source" class).
    pub stale_workspace_rate: f64,
    /// Selection weight for the `Advance` op (`maw ws advance`). **0 by
    /// default**, which keeps the op out of the chooser entirely so the
    /// default-profile seed→plan byte stream (the bn-2yzz in-proc campaign)
    /// is unchanged. Set `> 0` (via [`ConditionProfile::with_advance_weight`])
    /// only on drivers that want production-code advance coverage, e.g. the
    /// `dst_production_tier`. Comparable in magnitude to the other op weights
    /// in `choose_op` (WsCreate=6 … EditFiles=18).
    #[serde(default)]
    pub advance_weight: u32,
    /// Selection weight for the **2026-07 escape-path ops** (bn-2bcx):
    /// [`Op::OutOfMawCommit`], [`Op::DirtyTrunkWrite`], and [`Op::Gc`]. **0 by
    /// default**, which keeps all three out of the chooser entirely so the
    /// default-profile seed→plan byte stream (the bn-2yzz in-proc campaign) is
    /// unchanged. Set `> 0` (via
    /// [`with_escape_weight`](Self::with_escape_weight)) on drivers that want
    /// escape-path coverage — the production-code DST tier enables it so the
    /// real FF-absorb / dirty-trunk-replay / gc-recover lifecycle is exercised.
    /// Kept low relative to the core op weights in `choose_op` so the fast tier
    /// stays within budget; the soak profile turns it up.
    #[serde(default)]
    pub escape_weight: u32,
    /// Selection weight for the **stat-cache-masked worktree corruption** op
    /// (bn-22jy): [`Op::CorruptWorktreeStatMasked`]. **0 by default**, which
    /// keeps it out of the chooser entirely so the default-profile seed→plan
    /// byte stream (the bn-2yzz in-proc campaign) is unchanged — pinned by
    /// [`DEFAULT_PROFILE_OP_STREAM_DIGEST`]. Set `> 0` (via
    /// [`with_corrupt_weight`](Self::with_corrupt_weight)) on drivers that want
    /// to arm the preserve-before-overwrite pin (bn-154g) and the
    /// materialization repair path (bn-3gba).
    ///
    /// Deliberately a knob **separate** from `escape_weight`: the bn-2bcx
    /// escape ops are pure "unusual but legal user behaviour", while this one
    /// injects a corruption no user action can produce. Keeping them separate
    /// means the escape-path soak budget can be raised without also raising the
    /// corruption rate (which suppresses `CleanMaterialization` coverage on the
    /// poisoned workspace — see `oracle_worktree`'s masked-stale carveout).
    #[serde(default)]
    pub corrupt_weight: u32,
    /// Percent chance (0..=100) that a `Merge` planned AFTER a
    /// [`Op::DirtyTrunkWrite`] carries a crash inside the target update — the
    /// window where the user's uncommitted trunk bytes are off disk
    /// ([`DIRTY_TRUNK_CRASH_SITES`]). **0 by default** (bn-1jfui).
    ///
    /// The random faulted tier otherwise almost never lines up a dirty trunk,
    /// a merge that reaches the target update, and a fault in that window, so
    /// a displacement across a crash was only ever reached by the targeted
    /// bn-1sbjf test.
    ///
    /// It never moves an op: the decision is drawn from a side RNG keyed on
    /// `(seed, step)`, not the plan RNG, so a profile with this knob produces
    /// exactly the same ops and `git_time`s as the same profile without it —
    /// only some `Merge` steps' [`FaultSpec`] change. A faulted seed therefore
    /// still replays the same ops as its unfaulted twin.
    #[serde(default)]
    pub dirty_trunk_crash_pct: u32,
    /// Selection weight for the **dirty-trunk soak** (bn-1h9ue). **0 by
    /// default**, which leaves the chooser, every `FileEdit` and every fault
    /// draw byte-identical (pinned by [`DEFAULT_PROFILE_OP_STREAM_DIGEST`] and
    /// [`PRODUCTION_TIER_OP_STREAM_DIGEST`]). When `> 0`:
    ///
    /// * [`Op::DirtyTrunkWrite`] joins the chooser at this weight and draws
    ///   RICH edits ([`EditKind`]: content writes, new untracked files,
    ///   deletions, exec-bit flips, symlinks and retargets, file<->directory)
    ///   over the `shared/*` paths workspaces also commit, so the next merge's
    ///   replay of the uncommitted trunk meets a changed committed side;
    /// * workspace [`Op::EditFiles`] on `shared/*` paths may commit exec-bit
    ///   flips, symlinks and file->directory changes, so merges change modes
    ///   and entry types under the dirty trunk;
    ///
    /// Crashes inside the target update over a dirty trunk come from the
    /// separate [`ConditionProfile::dirty_trunk_crash_pct`] knob (bn-1jfui).
    /// The in-proc SG1 soak runs [`ConditionProfile::sg1_soak`], which sets
    /// both.
    #[serde(default)]
    pub trunk_weight: u32,
    /// Percent chance (0..=100) that a generated `Merge` targets the attached
    /// non-default workspace ([`Target::Workspace`] of [`INTO_WS_TARGET`],
    /// i.e. `maw ws merge --into ws:<name>`) instead of the default (bn-1ldwy).
    /// **0 by default.**
    ///
    /// Like [`dirty_trunk_crash_pct`](Self::dirty_trunk_crash_pct) it never
    /// moves an op: the draw comes from a side RNG keyed on `(seed, step)`, so
    /// a profile with this knob produces exactly the same ops, faults and
    /// `git_time`s as without it — only some `Merge` steps' `into` change.
    #[serde(default)]
    pub into_ws_pct: u32,
}

/// The target-update crash sites a dirty-trunk merge is biased towards by
/// [`ConditionProfile::dirty_trunk_crash_pct`] (bn-1jfui), all cleanup-phase
/// sites of [`CRASHABLE_BY_PHASE`]. `FP_CLEANUP_AFTER_DEFAULT_CHECKOUT` is
/// listed twice: it was the first crash that leaves the user's edits only in
/// the pinned snapshot (the displacement a recovering merge must undo); the
/// bn-36chi windows (after the clean, inside the fallback, inside the replay)
/// leave them there too.
pub const DIRTY_TRUNK_CRASH_SITES: &[&str] = &[
    "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT",
    "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT",
    "FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT",
    "FP_CLEANUP_BEFORE_DEFAULT_CHECKOUT",
    // bn-36chi: the other windows inside the update.
    "FP_SNAPSHOT_AFTER_CLEAN",
    "FP_CLEANUP_FALLBACK_AFTER_CHECKOUT",
    "FP_CLEANUP_REPLAY_BEFORE_APPLY",
];

/// Every crash window INSIDE the production target update
/// (`update_default_workspace`), in execution order. A driver that models the
/// update runs these inside it; any other fault is "died before the update".
pub const TARGET_UPDATE_WINDOWS: &[&str] = &[
    "FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT",
    "FP_CLEANUP_FALLBACK_AFTER_CHECKOUT",
    "FP_SNAPSHOT_AFTER_CLEAN",
    "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT",
    "FP_CLEANUP_REPLAY_BEFORE_APPLY",
];

impl ConditionProfile {
    /// Construct a profile with clamped fields. `advance_weight` defaults to 0
    /// (see the field doc); use [`with_advance_weight`](Self::with_advance_weight)
    /// to enable it.
    #[must_use]
    pub fn new(
        concurrency_degree: u8,
        mid_op_kill_prob: f64,
        overlapping_edit_rate: f64,
        stale_workspace_rate: f64,
    ) -> Self {
        Self {
            concurrency_degree: concurrency_degree.max(1),
            mid_op_kill_prob: mid_op_kill_prob.clamp(0.0, 1.0),
            overlapping_edit_rate: overlapping_edit_rate.clamp(0.0, 1.0),
            stale_workspace_rate: stale_workspace_rate.clamp(0.0, 1.0),
            advance_weight: 0,
            escape_weight: 0,
            corrupt_weight: 0,
            dirty_trunk_crash_pct: 0,
            trunk_weight: 0,
            into_ws_pct: 0,
        }
    }

    /// Return a copy of this profile with
    /// [`into_ws_pct`](Self::into_ws_pct) set to `pct` (clamped to 100).
    /// Changes only `Merge` targets, never an op.
    #[must_use]
    pub fn with_into_ws_pct(mut self, pct: u32) -> Self {
        self.into_ws_pct = pct.min(100);
        self
    }

    /// Return a copy of this profile with the dirty-trunk soak weight
    /// (bn-1h9ue, see [`ConditionProfile::trunk_weight`]) set to `w`. `w = 0`
    /// leaves the seed→plan byte stream identical to a profile without it.
    #[must_use]
    pub const fn with_trunk_weight(mut self, w: u32) -> Self {
        self.trunk_weight = w;
        self
    }

    /// The profile the **in-proc SG1 soak** (the v1.0 release gate, bn-2yzz)
    /// runs: the default knobs plus the dirty-trunk soak
    /// ([`SG1_SOAK_TRUNK_WEIGHT`]) and target-update crashes over it
    /// ([`SG1_SOAK_DIRTY_TRUNK_CRASH_PCT`]). Pinned by
    /// [`SG1_SOAK_PROFILE_OP_STREAM_DIGEST`] — changing it re-pins the soak.
    #[must_use]
    pub fn sg1_soak() -> Self {
        Self::default()
            .with_trunk_weight(SG1_SOAK_TRUNK_WEIGHT)
            .with_dirty_trunk_crash_pct(SG1_SOAK_DIRTY_TRUNK_CRASH_PCT)
            .with_into_ws_pct(SG1_SOAK_INTO_WS_PCT)
    }

    /// Return a copy of this profile with the `Advance`-op selection weight
    /// set to `w`. `w = 0` leaves the chooser's op set (and therefore the
    /// seed→plan byte stream) identical to a profile without advance.
    #[must_use]
    pub const fn with_advance_weight(mut self, w: u32) -> Self {
        self.advance_weight = w;
        self
    }

    /// Return a copy of this profile with the escape-path op selection weight
    /// (bn-2bcx: `OutOfMawCommit` / `DirtyTrunkWrite` / `Gc`) set to `w`.
    /// `w = 0` leaves the chooser's op set — and therefore the seed→plan byte
    /// stream — identical to a profile without the escape ops.
    #[must_use]
    pub const fn with_escape_weight(mut self, w: u32) -> Self {
        self.escape_weight = w;
        self
    }

    /// Return a copy of this profile with the stat-cache-masked corruption op
    /// weight (bn-22jy: [`Op::CorruptWorktreeStatMasked`]) set to `w`. `w = 0`
    /// leaves the chooser's op set — and therefore the seed→plan byte stream —
    /// identical to a profile without the corruption op.
    #[must_use]
    pub const fn with_corrupt_weight(mut self, w: u32) -> Self {
        self.corrupt_weight = w;
        self
    }

    /// Return a copy of this profile with
    /// [`dirty_trunk_crash_pct`](Self::dirty_trunk_crash_pct) set to `pct`
    /// (clamped to 100). Changes only `Merge` faults, never an op.
    #[must_use]
    pub fn with_dirty_trunk_crash_pct(mut self, pct: u32) -> Self {
        self.dirty_trunk_crash_pct = pct.min(100);
        self
    }
}

impl Default for ConditionProfile {
    /// Default soak profile: moderate concurrency, frequent enough faults to
    /// be interesting, moderate hostility. Tuned for the bounded per-commit
    /// SG1 budget (sg1-dst-architecture.md §7).
    fn default() -> Self {
        Self::new(3, 0.15, 0.30, 0.20)
    }
}

// ---------------------------------------------------------------------------
// PlannedStep / ScenarioPlan (sg1-dst-architecture.md §2.1)
// ---------------------------------------------------------------------------

/// A single step in a [`ScenarioPlan`].
///
/// Carries the deterministic `git_time` per the mandatory determinism contract
/// (sg1-dst-architecture.md §5). Drivers MUST pin `GIT_AUTHOR_DATE` and
/// `GIT_COMMITTER_DATE` to this value around the underlying git write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedStep {
    /// 0-based position in the plan.
    pub index: usize,
    /// The abstract operation.
    pub op: Op,
    /// Seed-selected fault (or [`FaultSpec::None`]).
    pub fault: FaultSpec,
    /// Deterministic git clock for this step (Unix seconds).
    /// Pinned into `GIT_AUTHOR_DATE` / `GIT_COMMITTER_DATE` by drivers.
    /// Non-decreasing across the plan.
    pub git_time: i64,
}

/// A replayable scenario plan. The unit of a regression seed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScenarioPlan {
    /// Seed that produced this plan.
    pub seed: u64,
    /// Profile that produced this plan.
    pub profile: ConditionProfile,
    /// Steps, model-valid by construction.
    pub steps: Vec<PlannedStep>,
}

impl ScenarioPlan {
    /// Serialize this plan to canonical JSON (compact, BTreeMap-stable). The
    /// byte-output is the equality predicate for the "same seed ⇒ identical
    /// plan" determinism test.
    ///
    /// # Errors
    ///
    /// Returns `serde_json::Error` if serialization fails. In practice this is
    /// infallible for the types in this module — they are all `Serialize`-clean
    /// and contain no maps with non-string keys.
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

// ---------------------------------------------------------------------------
// ScenarioDriver (the trait the two drivers implement; we do NOT implement it)
// ---------------------------------------------------------------------------

/// The trait each driver implements. The generator constructs one
/// [`ScenarioPlan`]; **two** implementations of this trait are the "two ways"
/// the SG1 architecture refers to.
///
/// **This crate intentionally does not provide an implementation.** The
/// in-proc driver lands with T1.3 (bn-1z8q) / T1.4 (bn-3ji6), the real-agent
/// driver lands with T2.2 (bn-1sqo).
pub trait ScenarioDriver {
    /// Whatever the driver returns after replaying the plan. The in-proc
    /// driver returns an oracle report; the real-agent driver returns a
    /// benchmark trace.
    type Outcome;

    /// Drive `plan` end-to-end, invoking the oracle (or the agent) per the
    /// driver's substrate.
    fn drive(&mut self, plan: &ScenarioPlan) -> Self::Outcome;
}

// ---------------------------------------------------------------------------
// ScenarioGenerator (the trait + the canonical implementation)
// ---------------------------------------------------------------------------

/// The trait T1.2 provides; T1.3 / T1.4 / T1.6 / T2.2 consume.
pub trait ScenarioGenerator {
    /// Produce a model-valid plan deterministically from `(seed, profile)`.
    fn generate(seed: u64, profile: &ConditionProfile) -> ScenarioPlan;
}

/// The canonical [`ScenarioGenerator`] implementation.
///
/// Driven by a `StdRng` seeded from `seed`. Tracks a tiny abstract model
/// state ([`AbstractModel`]) so it can emit only model-valid ops while still
/// reaching hostile interleavings (concurrent destroy of a merge source — the
/// bn-cm63 class — stale-ws-into-merge, overlapping edits forcing diff3,
/// faults at every FSM boundary).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScenarioGenerator;

/// Number of steps in a default plan. Small enough to keep the per-commit
/// SG1 budget tractable, large enough that the bn-cm63 class is reachable
/// under typical seeds. Soak campaigns multiply this externally.
const DEFAULT_PLAN_STEPS: usize = 32;

/// Base for the deterministic git clock — 2026-01-01T00:00:00 UTC. Matches
/// the `GIT_AUTHOR_DATE` constant the faithful tier (`maw_assurance::fault`)
/// already uses, so a plan replayed across both tiers produces consistent
/// committer dates.
const GIT_TIME_BASE: i64 = 1_767_225_600;

/// Public re-export of [`GIT_TIME_BASE`] for downstream drivers
/// (`maw_assurance::in_proc::InProcDriver`, the SG2 real-agent driver) that
/// need to pin the repo-init commit's clock to the same epoch the generator
/// uses for step 0. Without this, the repo-init commit OID would vary
/// between runs even though every subsequent step's OID is bit-exact.
pub const GIT_TIME_BASE_FOR_DRIVER: i64 = GIT_TIME_BASE;

/// The canonical regression seed for the **bn-cm63 hostile interleaving**.
///
/// Under [`ConditionProfile::default`], the plan produced by
/// `DefaultScenarioGenerator::generate(CANONICAL_BN_CM63_SEED, &default)`
/// contains an `Op::Destroy { ws, .. }` that fires while `ws` is a source
/// of a concurrent in-flight `Op::Merge` — the exact pattern that produced
/// the dangling `refs/manifold/head/<ws>` leak in the original incident.
///
/// Pinned here as a `pub const` so downstream tasks (T1.4 Oracle B B1
/// check, T1.6 shrinker, T1.8 permanent regression seed corpus bn-3ryq)
/// can hard-code the seed without re-discovering it. The
/// `seed_reaches_bn_cm63_class` test asserts this value remains the first
/// such seed in `0..200`; if the chooser's distribution shifts, that test
/// fires and we re-pin (and propagate to the corpus).
///
/// # History
///
/// **bn-18mv (2026-05-27)**: extended `choose_fault` to attach
/// commit-phase failpoints to `Op::Commit` (in addition to `Op::Merge`).
/// The extra RNG dice rolled per Commit step shift the chooser's
/// deterministic stream, so this constant was re-verified end-to-end:
/// the `seed_reaches_bn_cm63_class` test below sweeps `0..200` under
/// the default profile and asserts seed `1` is still the first to
/// reach the class. The committed corpus entry at
/// `tests/corpus/dst/bn-cm63-destroy-vs-inflight-merge.json` ships a
/// pre-recorded `plan` array (driven verbatim, not regenerated from
/// seed), so the existing corpus replay is unaffected by changes to
/// the generator's RNG stream.
pub const CANONICAL_BN_CM63_SEED: u64 = 1;

impl ScenarioGenerator for DefaultScenarioGenerator {
    fn generate(seed: u64, profile: &ConditionProfile) -> ScenarioPlan {
        generate_plan(seed, profile, DEFAULT_PLAN_STEPS)
    }
}

/// Generate a plan with `n_steps`. Public so soak campaigns can vary length
/// without ducking through the trait.
#[must_use]
pub fn generate_plan(seed: u64, profile: &ConditionProfile, n_steps: usize) -> ScenarioPlan {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut model = AbstractModel::default();
    // Pre-seed: one starter workspace exists, so EditFiles/Commit/Destroy
    // can fire from step 0 (without this every plan starts with the same
    // boring WsCreate prelude, halving the interesting tail).
    let starter = WsId::slot(model.alloc_slot());
    model.create_ws(starter.clone(), /*synthetic*/ true);
    let mut steps: Vec<PlannedStep> = Vec::with_capacity(n_steps);
    // Pre-seed step #0 is the synthetic create (so the plan is self-contained
    // and a fresh driver can replay it from a clean repo).
    steps.push(PlannedStep {
        index: 0,
        op: Op::WsCreate {
            ws: starter,
            from: BaseRef::Main,
        },
        fault: FaultSpec::None,
        git_time: GIT_TIME_BASE,
    });

    let mut git_time = GIT_TIME_BASE + 1;
    let mut trunk_dirty = false;
    for index in 1..n_steps {
        let op = choose_op(&mut rng, &mut model, profile);
        let mut fault = choose_fault(&mut rng, profile, &op);
        // bn-1jfui: side-RNG bias, see `ConditionProfile::dirty_trunk_crash_pct`.
        if profile.dirty_trunk_crash_pct > 0 {
            if trunk_dirty
                && matches!(op, Op::Merge { .. })
                && let Some(biased) = dirty_trunk_crash_fault(seed, index, profile)
            {
                fault = biased;
            }
            if matches!(op, Op::DirtyTrunkWrite { .. }) {
                trunk_dirty = true;
            }
        }
        // bn-1ldwy: side-RNG redirect, see `ConditionProfile::into_ws_pct`.
        let mut op = op;
        if profile.into_ws_pct > 0
            && let Op::Merge { into, .. } = &mut op
            && into_ws_redirect(seed, index, profile)
        {
            *into = Target::Workspace(INTO_WS_TARGET.to_owned());
        }
        // Each step advances git_time by 1..=60 seconds — monotonic and
        // deterministic, so committer dates make sense to git AND replays
        // are bit-exact. `random_range` is exclusive at top so add 1.
        let bump: i64 = rng.random_range(1..=60);
        steps.push(PlannedStep {
            index,
            op,
            fault,
            git_time,
        });
        git_time = git_time.saturating_add(bump);
    }

    ScenarioPlan {
        seed,
        profile: profile.clone(),
        steps,
    }
}

// ---------------------------------------------------------------------------
// bn-2bcx: named deterministic regression scenarios for the 2026-07 escapes
// ---------------------------------------------------------------------------

/// Sentinel seed tagging the [`bn_rah2_regression_plan`] (FF-absorb orphaned
/// committed-ahead sibling). Not a generator seed — the plan is hand-built and
/// driven verbatim — but pinned so downstream corpus/replay tooling has a
/// stable identifier. The nibble tag `2BCC` reads "bn-2bcc-ish escape".
pub const BN_RAH2_REGRESSION_SEED: u64 = 0x2BCC_0000_0000_0001;

/// Sentinel seed tagging the [`bn_1xmk_regression_plan`] (dirty-trunk file
/// clobbered by preserve-and-replay). See [`BN_RAH2_REGRESSION_SEED`].
pub const BN_1XMK_REGRESSION_SEED: u64 = 0x2BCC_0000_0000_0002;

/// Sentinel seed tagging the [`bn_286g_regression_plan`] (conflicting sibling
/// replay — conflict-as-data must not read as an orphan). See
/// [`BN_RAH2_REGRESSION_SEED`].
pub const BN_286G_REGRESSION_SEED: u64 = 0x2BCC_0000_0000_0003;

/// Sentinel seed tagging the [`bn_154g_regression_plan`] (stat-cache-masked
/// worktree corruption absorbed by a `ws sync` fast-forward). See
/// [`BN_RAH2_REGRESSION_SEED`].
pub const BN_154G_REGRESSION_SEED: u64 = 0x2BCC_0000_0000_0004;

/// Sentinel seed tagging the [`bn_m7kjy_regression_plan`] (explicit
/// `maw gc --recovery-snapshots --older-than 0` drains the recover queue).
/// See [`BN_RAH2_REGRESSION_SEED`].
pub const BN_M7KJY_REGRESSION_SEED: u64 = 0x2BCC_0000_0000_0005;

/// Sentinel seed tagging the [`bn_1sbjf_target_update_crash_plan`] family
/// (a merge faulted inside the target update, with a dirty trunk, recovered by
/// the next merge). The low byte is the failpoint's index in the cleanup
/// phase of [`CRASHABLE_BY_PHASE`], so each targeted site has its own stable
/// seed. See [`BN_RAH2_REGRESSION_SEED`].
pub const BN_1SBJF_REGRESSION_SEED_BASE: u64 = 0x2BCC_0000_0000_0500;

/// Tracked trunk path the [`bn_1sbjf_target_update_crash_plan`] dirties. It is
/// seeded by `TestRepo::seed_files` and touched by no workspace, so after the
/// recovered merges its bytes must be on disk verbatim.
pub const BN_1SBJF_DIRTY_TRACKED_PATH: &str = "base.txt";

/// Untracked trunk path the [`bn_1sbjf_target_update_crash_plan`] writes.
pub const BN_1SBJF_DIRTY_UNTRACKED_PATH: &str = "trunk/untracked.txt";

/// Tracked path the [`bn_154g_regression_plan`] poisons. Seeded into every
/// production-tier repo by `TestRepo::seed_files`, so it is tracked in every
/// workspace's HEAD from the moment the workspace exists.
pub const BN_154G_VICTIM_PATH: &str = "base.txt";

/// Build a `PlannedStep` with a monotonic seed-independent clock derived from
/// the step index (regression plans are hand-built, so the clock is a simple
/// deterministic ramp off `GIT_TIME_BASE`).
fn regression_step(index: usize, op: Op) -> PlannedStep {
    // Regression plans are short and hand-built; the clock is a simple ramp.
    let bump = i64::try_from(index).unwrap_or(i64::MAX);
    PlannedStep {
        index,
        op,
        fault: FaultSpec::None,
        git_time: GIT_TIME_BASE.saturating_add(bump),
    }
}

/// Convenience: a single seed-stable [`FileEdit`].
fn edit(path: &str, content: &str) -> FileEdit {
    FileEdit {
        kind: EditKind::Write,
        path: path.to_owned(),
        content: content.to_owned(),
    }
}

/// The **bn-rah2** incident shape as a named, deterministic regression plan.
///
/// Reproduces the exact FF-absorb data-loss trigger: a workspace with
/// **committed-ahead** work exists as a sibling when an **out-of-maw trunk
/// commit** (disjoint paths) is absorbed by a subsequent merge. The buggy
/// code raw-reset the sibling's HEAD to the absorbed branch tip, orphaning
/// the sibling's commit; the fix (68abe479) replays it. The
/// `SiblingRefFaithfulness` oracle asserts the sibling's committed HEAD stays
/// reachable across the absorbing merge.
///
/// Steps:
/// 0. create `ws-sibling` (persistent), from main
/// 1. edit a sibling-private file
/// 2. commit it → `ws-sibling` is now committed-ahead of its base epoch
/// 3. out-of-maw commit on trunk (disjoint `trunk/*` paths) → arms FF-absorb
/// 4. create `ws-merge`, from main
/// 5. edit a `ws-merge` file
/// 6. commit `ws-merge`
/// 7. merge `ws-merge` into default → `reconcile_epoch_with_branch` must
///    absorb the trunk drift AND replay (not orphan) `ws-sibling`.
#[must_use]
pub fn bn_rah2_regression_plan() -> ScenarioPlan {
    let sibling = WsId("ws-sibling".to_owned());
    let merge_ws = WsId("ws-merge".to_owned());
    let steps = vec![
        regression_step(
            0,
            Op::WsCreate {
                ws: sibling.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            1,
            Op::EditFiles {
                ws: sibling.clone(),
                files: vec![edit("sibling/work.txt", "sibling committed-ahead work\n")],
            },
        ),
        regression_step(
            2,
            Op::Commit {
                ws: sibling,
                msg: Seeded("sibling: committed-ahead work (bn-rah2)".to_owned()),
            },
        ),
        regression_step(
            3,
            Op::OutOfMawCommit {
                files: vec![edit("trunk/out.txt", "out-of-maw trunk commit (bn-rah2)\n")],
                msg: Seeded("out-of-maw trunk commit (bn-rah2)".to_owned()),
            },
        ),
        regression_step(
            4,
            Op::WsCreate {
                ws: merge_ws.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            5,
            Op::EditFiles {
                ws: merge_ws.clone(),
                files: vec![edit("merge/feature.txt", "mergeable feature\n")],
            },
        ),
        regression_step(
            6,
            Op::Commit {
                ws: merge_ws.clone(),
                msg: Seeded("merge-ws: feature".to_owned()),
            },
        ),
        regression_step(
            7,
            Op::Merge {
                srcs: vec![merge_ws],
                into: Target::Default,
                destroy: false,
            },
        ),
    ];
    ScenarioPlan {
        seed: BN_RAH2_REGRESSION_SEED,
        profile: ConditionProfile::default().with_escape_weight(1),
        steps,
    }
}

/// The **bn-1xmk** incident shape as a named, deterministic regression plan.
///
/// Reproduces trunk preserve-and-replay clobbering an uncommitted tracked
/// trunk file whose committed content changes via a merge: a workspace commits
/// a change to `shared/hot.txt`, the default workspace then has **uncommitted**
/// edits to that same tracked path, and the workspace is merged into default —
/// the merge's preserve-and-replay must not lose the dirty trunk bytes. The
/// `TrunkDirtyPreservation` oracle asserts the dirty bytes survive (or are
/// surfaced in a recovery ref).
///
/// Steps:
/// 0. create `ws-a`, from main
/// 1. edit `shared/hot.txt` in `ws-a`
/// 2. commit `ws-a` (so the merge changes `shared/hot.txt`'s committed content)
/// 3. dirty-trunk write to the same `shared/hot.txt` in the default workspace
/// 4. merge `ws-a` into default → preserve-and-replay must keep the dirty bytes.
#[must_use]
pub fn bn_1xmk_regression_plan() -> ScenarioPlan {
    let ws_a = WsId("ws-a".to_owned());
    let steps = vec![
        regression_step(
            0,
            Op::WsCreate {
                ws: ws_a.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            1,
            Op::EditFiles {
                ws: ws_a.clone(),
                files: vec![edit("shared/hot.txt", "ws-a committed change to hot\n")],
            },
        ),
        regression_step(
            2,
            Op::Commit {
                ws: ws_a.clone(),
                msg: Seeded("ws-a: change shared/hot.txt".to_owned()),
            },
        ),
        regression_step(
            3,
            Op::DirtyTrunkWrite {
                files: vec![edit(
                    "shared/hot.txt",
                    "UNCOMMITTED dirty trunk bytes (bn-1xmk)\n",
                )],
            },
        ),
        regression_step(
            4,
            Op::Merge {
                srcs: vec![ws_a],
                into: Target::Default,
                destroy: false,
            },
        ),
    ];
    ScenarioPlan {
        seed: BN_1XMK_REGRESSION_SEED,
        profile: ConditionProfile::default().with_escape_weight(1),
        steps,
    }
}

/// The **bn-286g** shape as a named, deterministic regression plan: a
/// sibling replay that **conflicts**.
///
/// A sibling workspace commits `shared/hot.txt`; a second workspace commits a
/// DIFFERENT `shared/hot.txt` and is merged into default. The merge advances
/// the epoch and leaves the sibling alone (bn-1gy5s; it used to rebase it). The
/// sibling's sync then replays it, which conflicts on that path — so
/// maw rewrites the sibling's committed blob into a diff3 conflict-marker blob
/// (fresh OID) and pins the original OID in the sibling's
/// `rebase-conflicts.json`. The original blob is then reachable from no tree.
///
/// That is maw's first-class **conflict-as-data** state, not work loss:
/// the oracles must stay GREEN. Before bn-286g, `SiblingRefFaithfulness` fired
/// `SiblingWorkOrphaned` on the replay inside the merge — the deep-DST failure (`DST_TRACES=48
/// DST_STEPS=48`, seeds 0/15/18) that the 16x24 default budget never reached.
/// Reverting the bn-286g conflict-as-data carveout turns this plan RED.
///
/// Steps:
/// 0. create `ws-sibling` (persistent), from main
/// 1. edit `shared/hot.txt` in `ws-sibling`
/// 2. commit `ws-sibling` → committed-ahead, owns a unique blob
/// 3. create `ws-merge`, from main
/// 4. edit the SAME `shared/hot.txt` in `ws-merge`, different content
/// 5. commit `ws-merge`
/// 6. merge `ws-merge` into default → epoch bump
/// 7. sync `ws-sibling` → conflicting replay
#[must_use]
pub fn bn_286g_regression_plan() -> ScenarioPlan {
    let sibling = WsId("ws-sibling".to_owned());
    let merge_ws = WsId("ws-merge".to_owned());
    let steps = vec![
        regression_step(
            0,
            Op::WsCreate {
                ws: sibling.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            1,
            Op::EditFiles {
                ws: sibling.clone(),
                files: vec![edit(
                    "shared/hot.txt",
                    "SIBLING SIDE: committed-ahead content (bn-286g)\n",
                )],
            },
        ),
        regression_step(
            2,
            Op::Commit {
                ws: sibling.clone(),
                msg: Seeded("sibling: commit shared/hot.txt (bn-286g)".to_owned()),
            },
        ),
        regression_step(
            3,
            Op::WsCreate {
                ws: merge_ws.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            4,
            Op::EditFiles {
                ws: merge_ws.clone(),
                files: vec![edit(
                    "shared/hot.txt",
                    "MERGE SIDE: conflicting content (bn-286g)\n",
                )],
            },
        ),
        regression_step(
            5,
            Op::Commit {
                ws: merge_ws.clone(),
                msg: Seeded("merge-ws: commit shared/hot.txt (bn-286g)".to_owned()),
            },
        ),
        regression_step(
            6,
            Op::Merge {
                srcs: vec![merge_ws],
                into: Target::Default,
                destroy: false,
            },
        ),
        regression_step(7, Op::Sync { ws: sibling }),
    ];
    ScenarioPlan {
        seed: BN_286G_REGRESSION_SEED,
        profile: ConditionProfile::default().with_escape_weight(1),
        steps,
    }
}

/// The **bn-m7kjy** shapes as a named, deterministic regression plan: an
/// explicit `maw gc --recovery-snapshots --older-than 0` ("drain the whole
/// recover queue") run after
///
/// - `ws-a` committed unmerged work and was `destroy --force`d, so its ONLY
///   copy is its destroy snapshot (seeds 5/10/26/46 of the 48x48
///   escape-weight-8 faulted run) — the sweep is entitled to drop it; and
/// - a merge of `ws-b` hit a local-vs-merge conflict with uncommitted trunk
///   bytes on the same path, leaving them as the `default` side of diff3
///   markers on disk AND in a `recovery/default/*` pin (seed 12) — the bytes
///   survive on disk as conflict-as-data, and (bn-wxg28) the sweep keeps the
///   live `default` workspace's pin (no `--include-live`).
///
/// Both must be GREEN under every oracle.
#[must_use]
pub fn bn_m7kjy_regression_plan() -> ScenarioPlan {
    let ws_a = WsId("ws-a".to_owned());
    let ws_b = WsId("ws-b".to_owned());
    let ops = vec![
        Op::WsCreate {
            ws: ws_a.clone(),
            from: BaseRef::Main,
        },
        Op::EditFiles {
            ws: ws_a.clone(),
            files: vec![edit("ws-a/only.txt", "ws-a abandoned work (bn-m7kjy)\n")],
        },
        Op::Commit {
            ws: ws_a.clone(),
            msg: Seeded("ws-a: unmerged work".to_owned()),
        },
        Op::Destroy {
            ws: ws_a,
            force: true,
        },
        Op::WsCreate {
            ws: ws_b.clone(),
            from: BaseRef::Main,
        },
        Op::EditFiles {
            ws: ws_b.clone(),
            files: vec![edit("shared/hot.txt", "ws-b committed hot\n")],
        },
        Op::Commit {
            ws: ws_b.clone(),
            msg: Seeded("ws-b: add shared/hot.txt".to_owned()),
        },
        Op::DirtyTrunkWrite {
            files: vec![edit("shared/hot.txt", "UNCOMMITTED trunk hot (bn-m7kjy)\n")],
        },
        Op::Merge {
            srcs: vec![ws_b],
            into: Target::Default,
            destroy: false,
        },
        Op::Gc {
            recovery_snapshots: true,
            older_than_days: 0,
        },
    ];
    ScenarioPlan {
        seed: BN_M7KJY_REGRESSION_SEED,
        profile: ConditionProfile::default().with_escape_weight(1),
        steps: ops
            .into_iter()
            .enumerate()
            .map(|(i, op)| regression_step(i, op))
            .collect(),
    }
}

/// The **bn-154g** shape as a named, deterministic regression plan: a
/// stat-cache-masked worktree corruption that a `maw ws sync` fast-forward is
/// about to flatten.
///
/// `ws-victim` is created, poisoned behind an index stat-cache mask, and then
/// left behind by an epoch bump. Because the mask makes it look CLEAN to every
/// query maw makes, the epoch bump's sibling auto-rebase treats it as an
/// ordinary stale-but-clean workspace and fast-forwards it — through
/// `sync::checks::sync_worktree_to_epoch_quiet`, i.e. the very
/// `sync_worktree_to_epoch_inner` the `maw ws sync` command uses. Its
/// `checkout_detach` materializes every entry of the target tree with
/// `overwrite_existing = true`, so the poisoned bytes are destroyed by design.
///
/// The op order is load-bearing: **corrupt BEFORE the epoch bump.** Corrupting
/// afterwards proves nothing, because the merge's auto-rebase has already
/// brought the sibling to the new epoch and the trailing `maw ws sync` then
/// reports "up to date" without touching the worktree at all.
///
/// bn-154g's fix is `preserve_divergence_before_overwrite`: detect the hidden
/// divergence, PIN the doomed bytes to
/// `refs/manifold/recovery/<ws>/materialize-*`, warn, and only then let the
/// caller's checkout perform the repair. `MaskedStalePreservation`
/// (`maw_assurance::oracle_worktree`) asserts exactly that observable — once
/// the stale bytes leave the disk they MUST be reachable from that workspace's
/// own recovery namespace. Reverting the bn-154g guard turns it RED.
///
/// Steps:
/// 0. create `ws-victim`, from main (tracks the seeded `base.txt`)
/// 1. create `ws-a`, from main
/// 2. edit a `ws-a`-private file
/// 3. commit `ws-a`
/// 4. poison `ws-victim`'s `base.txt` behind a stat-cache mask
/// 5. merge `ws-a` into default → epoch bump; the sibling auto-rebase
///    fast-forwards `ws-victim` straight over the poisoned bytes
/// 6. sync `ws-victim` → the front-door command, asserting the same guard is
///    reachable from the CLI and that the workspace really did land clean
#[must_use]
pub fn bn_154g_regression_plan() -> ScenarioPlan {
    let victim = WsId("ws-victim".to_owned());
    let ws_a = WsId("ws-a".to_owned());
    let steps = vec![
        regression_step(
            0,
            Op::WsCreate {
                ws: victim.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            1,
            Op::WsCreate {
                ws: ws_a.clone(),
                from: BaseRef::Main,
            },
        ),
        regression_step(
            2,
            Op::EditFiles {
                ws: ws_a.clone(),
                files: vec![edit("ws-a/work.txt", "ws-a work that bumps the epoch\n")],
            },
        ),
        regression_step(
            3,
            Op::Commit {
                ws: ws_a.clone(),
                msg: Seeded("ws-a: work (bn-154g)".to_owned()),
            },
        ),
        regression_step(
            4,
            Op::CorruptWorktreeStatMasked {
                ws: victim.clone(),
                path: Some(BN_154G_VICTIM_PATH.to_owned()),
                // Fixed nonce: the plan is hand-built and driven verbatim, so
                // the stale payload must not depend on a generator draw.
                nonce: 0x0154_0000_0000_0154,
            },
        ),
        regression_step(
            5,
            Op::Merge {
                srcs: vec![ws_a],
                into: Target::Default,
                destroy: false,
            },
        ),
        regression_step(6, Op::Sync { ws: victim }),
    ];
    ScenarioPlan {
        seed: BN_154G_REGRESSION_SEED,
        profile: ConditionProfile::default().with_corrupt_weight(1),
        steps,
    }
}

/// The **bn-1sbjf** targeted crash plan: a merge into a DIRTY default
/// workspace faulted at `failpoint` inside the target update
/// (`update_default_workspace`), then recovered by the next merge's start.
///
/// `failpoint` must be a cleanup-phase site of [`CRASHABLE_BY_PHASE`]; the
/// plan's only fault is attached to step 7. With
/// `FP_CLEANUP_AFTER_DEFAULT_CHECKOUT` the merge dies with the merged tree on
/// disk and the user's edits only in the pinned snapshot, and the bn-15fzo
/// checkout-intent resume must replay them. With
/// `FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT` (an `error`-style site) the merge takes
/// the bn-3jqfk snapshot-failed fallback.
///
/// Steps:
/// 0-2. create `ws-a`, edit `ws-a/merged.txt`, commit
/// 3-5. create `ws-b`, edit `ws-b/merged.txt`, commit
/// 6. dirty the trunk: modify [`BN_1SBJF_DIRTY_TRACKED_PATH`], add
///    [`BN_1SBJF_DIRTY_UNTRACKED_PATH`] (both disjoint from every merge)
/// 7. merge `ws-a` into default — FAULTED at `failpoint`
/// 8. merge `ws-b` into default — its start recovers the interrupted merge
///
/// # Panics
///
/// If `failpoint` is not a cleanup-phase site of [`CRASHABLE_BY_PHASE`].
#[must_use]
pub fn bn_1sbjf_target_update_crash_plan(failpoint: &str) -> ScenarioPlan {
    let cleanup = CRASHABLE_BY_PHASE
        .iter()
        .find(|(phase, _)| *phase == "cleanup")
        .map(|(_, sites)| *sites)
        .expect("cleanup phase in CRASHABLE_BY_PHASE");
    let site_index = cleanup
        .iter()
        .position(|s| *s == failpoint)
        .unwrap_or_else(|| panic!("{failpoint} is not a cleanup-phase crash site"));
    let ws_a = WsId("ws-a".to_owned());
    let ws_b = WsId("ws-b".to_owned());
    let mut steps = Vec::new();
    for (base, ws) in [(0, &ws_a), (3, &ws_b)] {
        steps.push(regression_step(
            base,
            Op::WsCreate {
                ws: ws.clone(),
                from: BaseRef::Main,
            },
        ));
        steps.push(regression_step(
            base + 1,
            Op::EditFiles {
                ws: ws.clone(),
                files: vec![edit(
                    &format!("{}/merged.txt", ws.0),
                    &format!("{} committed work (bn-1sbjf)\n", ws.0),
                )],
            },
        ));
        steps.push(regression_step(
            base + 2,
            Op::Commit {
                ws: ws.clone(),
                msg: Seeded(format!("{}: work (bn-1sbjf)", ws.0)),
            },
        ));
    }
    steps.push(regression_step(
        6,
        Op::DirtyTrunkWrite {
            files: vec![
                edit(
                    BN_1SBJF_DIRTY_TRACKED_PATH,
                    "base content\nUNCOMMITTED trunk edit (bn-1sbjf)\n",
                ),
                edit(
                    BN_1SBJF_DIRTY_UNTRACKED_PATH,
                    "UNCOMMITTED untracked trunk file (bn-1sbjf)\n",
                ),
            ],
        },
    ));
    let mut faulted = regression_step(
        7,
        Op::Merge {
            srcs: vec![ws_a],
            into: Target::Default,
            destroy: false,
        },
    );
    faulted.fault = FaultSpec::Failpoint {
        name: failpoint.to_owned(),
        phase: "cleanup".to_owned(),
    };
    steps.push(faulted);
    steps.push(regression_step(
        8,
        Op::Merge {
            srcs: vec![ws_b],
            into: Target::Default,
            destroy: false,
        },
    ));
    ScenarioPlan {
        seed: BN_1SBJF_REGRESSION_SEED_BASE + u64::try_from(site_index).unwrap_or(0xFF),
        profile: ConditionProfile::default().with_escape_weight(1),
        steps,
    }
}

// ---------------------------------------------------------------------------
// Abstract model — minimum state to keep ops valid + reach hostile interleavings
// ---------------------------------------------------------------------------

/// Per-workspace state the generator tracks.
///
/// Each bool is an independent dimension of validity the chooser must
/// respect (commit/dirty/stale/in-flight); a bitflags struct would be
/// strictly cosmetic here and uglier at the use-sites, so the explicit
/// fields are preferred over satisfying the four-bool clippy heuristic.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
struct WsState {
    /// `true` once a Commit has fired (so Merge has something to take).
    has_commit: bool,
    /// `true` after EditFiles before the next Commit (so Destroy without
    /// `--force` is a Prime-Invariant violation we don't emit).
    has_uncommitted: bool,
    /// `true` once the workspace's epoch has been bumped by a merge it did
    /// not participate in (the bn-7phd stale-source class).
    is_stale: bool,
    /// `true` while this workspace is a source of an in-flight Merge. Used
    /// to *deliberately* schedule the bn-cm63 concurrent-destroy class.
    in_flight_merge_source: bool,
    /// Paths written by `EditFiles` since the last `Commit` (bn-22jy). Moved
    /// into `committed_paths` when a `Commit` fires.
    pending_paths: BTreeSet<String>,
    /// Paths this workspace has committed at least once (bn-22jy). Used ONLY
    /// to give [`Op::CorruptWorktreeStatMasked`] a plausible victim hint; the
    /// driver validates the hint against the real HEAD tree and falls back if
    /// it does not hold, so a stale entry here can never invalidate a plan.
    committed_paths: BTreeSet<String>,
}

/// The whole abstract model. Uses `BTreeMap` / `BTreeSet` throughout — the
/// determinism contract (§5.5) forbids `HashMap` iteration in plan output.
#[derive(Clone, Debug, Default)]
struct AbstractModel {
    /// Live workspaces (id → state).
    workspaces: BTreeMap<WsId, WsState>,
    /// Destroyed workspaces (recoverable). Used to gate `Op::Recover`.
    destroyed: BTreeSet<WsId>,
    /// Monotonic slot counter; new workspaces never reuse a freed id, which
    /// keeps subsequent ops in the plan readable and avoids accidental
    /// collisions with a yet-to-recover ghost.
    next_slot: usize,
    /// Currently in-flight merges: for each, the set of source ws ids.
    /// Vec because order of inception matters for the bn-cm63 schedule.
    in_flight_merges: Vec<BTreeSet<WsId>>,
    /// Epoch counter; bumped on every Merge complete (Sync clears `is_stale`).
    epoch: u64,
}

impl AbstractModel {
    const fn alloc_slot(&mut self) -> usize {
        let s = self.next_slot;
        self.next_slot += 1;
        s
    }

    fn create_ws(&mut self, id: WsId, synthetic: bool) {
        let _ = synthetic;
        self.workspaces.insert(
            id,
            WsState {
                has_commit: false,
                has_uncommitted: false,
                is_stale: false,
                in_flight_merge_source: false,
                pending_paths: BTreeSet::new(),
                committed_paths: BTreeSet::new(),
            },
        );
    }

    fn live_ws_ids(&self) -> Vec<WsId> {
        // BTreeMap iteration is ordered → byte-stable.
        self.workspaces.keys().cloned().collect()
    }

    /// Schedule a Merge in flight: mark sources, bump nothing yet (the merge
    /// itself completes on the *next* mutating step, modelling the
    /// concurrent window the bn-cm63 class lives in).
    fn begin_merge(&mut self, srcs: &[WsId]) {
        let set: BTreeSet<WsId> = srcs.iter().cloned().collect();
        for s in srcs {
            if let Some(ws) = self.workspaces.get_mut(s) {
                ws.in_flight_merge_source = true;
            }
        }
        self.in_flight_merges.push(set);
    }

    /// Eagerly settle the oldest in-flight merge if there is one. Models the
    /// driver completing one of the in-flight ops between plan steps.
    /// Destroys here are explicitly NOT done (the driver layer handles
    /// `destroy: true`) — this is just the abstract bookkeeping.
    ///
    /// Invariant kept narrow on purpose: settling a merge **only** bumps the
    /// epoch and marks non-participating live workspaces stale (bn-7phd
    /// class). It does NOT touch the participating workspaces'
    /// `has_commit` / `has_uncommitted` flags — those reflect the workspace
    /// file/index state, which a merge into default does not clear. (Whether
    /// `--destroy` removes them is the [`Op::Destroy`] step's job, emitted
    /// separately by the chooser.) Keeping settle narrow is what lets the
    /// test replay validate every plan against the same abstract model
    /// without having to replicate the chooser's settle dice.
    fn settle_one_in_flight_merge(&mut self) {
        if self.in_flight_merges.is_empty() {
            return;
        }
        let done = self.in_flight_merges.remove(0);
        self.epoch += 1;
        for (id, st) in &mut self.workspaces {
            if done.contains(id) {
                // Source is no longer mid-merge; its file state is untouched.
                st.in_flight_merge_source = false;
            } else {
                // Non-participants miss this epoch bump → stale (bn-7phd).
                st.is_stale = true;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Op selection — the policy that enforces validity + reaches hostile cases
// ---------------------------------------------------------------------------

/// Op kinds the chooser ranks; we then *narrow* to validity in-model.
#[derive(Clone, Copy, Debug)]
enum OpKind {
    WsCreate,
    EditFiles,
    Commit,
    Merge,
    Sync,
    Destroy,
    Recover,
    /// Advance a workspace onto the current epoch (gated on
    /// `profile.advance_weight > 0`; never ranked otherwise).
    Advance,
    /// Commit directly on trunk outside maw — arms FF-absorb (bn-rah2). Gated
    /// on `profile.escape_weight > 0`; never ranked otherwise.
    OutOfMawCommit,
    /// Uncommitted write to a tracked trunk file (bn-1xmk). Gated on
    /// `profile.escape_weight > 0`; never ranked otherwise.
    DirtyTrunkWrite,
    /// Run `maw gc` (optionally the recovery-snapshot sweep; bn-3uou). Gated
    /// on `profile.escape_weight > 0`; never ranked otherwise.
    Gc,
    /// Poison a tracked file behind an index stat-cache mask (bn-22jy). Gated
    /// on `profile.corrupt_weight > 0`; never ranked otherwise.
    CorruptWorktreeStatMasked,
    /// Special: emit a destroy of a live merge source (bn-cm63 class).
    DestroyLiveMergeSource,
}

/// Choose the next op. May settle an in-flight merge first (to bump the
/// epoch and create stale-source pressure). The chosen op is always valid
/// in the post-settle model state.
fn choose_op(rng: &mut StdRng, model: &mut AbstractModel, profile: &ConditionProfile) -> Op {
    // With concurrency_degree controlling how willing we are to settle: low
    // concurrency → settle eagerly (serial merges); high → keep merges piled
    // up (so destroy-of-merge-source becomes reachable). bn-cm63.
    let settle_prob = 1.0 / f64::from(profile.concurrency_degree.max(1));
    if !model.in_flight_merges.is_empty() && rng.random_bool(settle_prob) {
        model.settle_one_in_flight_merge();
    }

    // Roll a desired op kind, then narrow to a valid one. The dice are tuned
    // to keep an interesting steady-state mix without starving any kind.
    //
    // DETERMINISM (bn-2byw): the base 8-entry array below is IDENTICAL to its
    // historical form. `Advance` is appended ONLY when `advance_weight > 0`, so
    // for the default soak profile (weight 0) the slice — and therefore the
    // `weighted_choice` draw, `kinds.len()`, and the whole seed→plan byte
    // stream — is unchanged. The bn-2yzz campaign is the default profile.
    let mut kinds: Vec<(OpKind, u32)> = vec![
        (OpKind::WsCreate, 6),
        (OpKind::EditFiles, 18),
        (OpKind::Commit, 14),
        (OpKind::Merge, 10),
        (OpKind::Sync, 6),
        (OpKind::Destroy, 4),
        (OpKind::Recover, 2),
        // Explicit hostile draw — small but nonzero so every long plan
        // reliably gets at least one bn-cm63 attempt.
        (OpKind::DestroyLiveMergeSource, 4),
    ];
    if profile.advance_weight > 0 {
        kinds.push((OpKind::Advance, profile.advance_weight));
    }
    // bn-2bcx: the three 2026-07 escape-path ops are appended ONLY when
    // `escape_weight > 0`. Like `Advance`, for the default soak profile
    // (weight 0) the slice — and therefore the whole seed→plan byte stream —
    // is unchanged.
    if profile.escape_weight > 0 {
        kinds.push((OpKind::OutOfMawCommit, profile.escape_weight));
        kinds.push((OpKind::DirtyTrunkWrite, profile.escape_weight));
        kinds.push((OpKind::Gc, profile.escape_weight));
    }
    // bn-22jy: the stat-cache-masked corruption op is appended ONLY when
    // `corrupt_weight > 0`. Same rule as `Advance` / the escape ops — at weight
    // 0 the slice, the `weighted_choice` draw and the whole seed→plan byte
    // stream are unchanged (pinned by `DEFAULT_PROFILE_OP_STREAM_DIGEST`).
    if profile.corrupt_weight > 0 {
        kinds.push((OpKind::CorruptWorktreeStatMasked, profile.corrupt_weight));
    }
    // bn-1h9ue: the dirty-trunk soak. Appended ONLY when `trunk_weight > 0`
    // (same rule as the other gated knobs), so at weight 0 the slice and the
    // whole seed→plan byte stream are unchanged. With `escape_weight > 0` too,
    // `DirtyTrunkWrite` simply appears twice (its weights add).
    if profile.trunk_weight > 0 {
        kinds.push((OpKind::DirtyTrunkWrite, profile.trunk_weight));
    }
    let mut desired = weighted_choice(rng, &kinds);

    // Validity narrowing: if the desired op isn't legal right now, fall back
    // along a stable priority list (deterministic, no Hash iteration).
    for _ in 0..kinds.len() {
        if let Some(op) = try_emit(rng, model, profile, desired) {
            apply_to_model(model, &op);
            return op;
        }
        desired = next_kind_fallback(desired);
    }

    // Absolute fallback: a fresh WsCreate is always legal. Peek the next
    // slot (don't bump here — `apply_to_model` does the bump) so the
    // model state stays consistent with the regular try_emit/apply path.
    let op = Op::WsCreate {
        ws: WsId::slot(model.next_slot),
        from: BaseRef::Main,
    };
    apply_to_model(model, &op);
    op
}

const fn next_kind_fallback(k: OpKind) -> OpKind {
    // Fixed cycle, never random — keeps fallback chain deterministic. Every
    // kind appears exactly once in the cycle so the fallback eventually
    // tries every option before giving up to the absolute WsCreate fallback.
    match k {
        OpKind::DestroyLiveMergeSource => OpKind::Merge,
        OpKind::Merge => OpKind::Commit,
        OpKind::Commit => OpKind::Sync,
        OpKind::Sync => OpKind::Destroy,
        OpKind::Destroy => OpKind::Recover,
        // `Advance`, the bn-2bcx escape ops and the bn-22jy corruption op share
        // `Recover`'s fallback target (WsCreate). They are spurs INTO the
        // cycle, not part of it: no existing kind falls back to them, so the
        // historical 8-kind fallback chains are byte-identical. They are
        // reachable only when directly desired (`advance_weight` /
        // `escape_weight` / `corrupt_weight > 0`); from there they join the
        // normal cycle at WsCreate.
        OpKind::Recover
        | OpKind::Advance
        | OpKind::OutOfMawCommit
        | OpKind::DirtyTrunkWrite
        | OpKind::Gc
        | OpKind::CorruptWorktreeStatMasked => OpKind::WsCreate,
        OpKind::WsCreate => OpKind::EditFiles,
        OpKind::EditFiles => OpKind::DestroyLiveMergeSource,
    }
}

#[allow(clippy::too_many_lines)]
fn try_emit(
    rng: &mut StdRng,
    model: &AbstractModel,
    profile: &ConditionProfile,
    kind: OpKind,
) -> Option<Op> {
    match kind {
        OpKind::WsCreate => {
            // Always legal up to a soft cap that keeps plans tractable.
            if model.workspaces.len() >= 8 {
                return None;
            }
            let id = WsId::slot(model.next_slot);
            Some(Op::WsCreate {
                ws: id,
                from: if rng.random_bool(0.5) {
                    BaseRef::Main
                } else {
                    BaseRef::Epoch
                },
            })
        }
        OpKind::EditFiles => {
            let ws = pick_live_ws(rng, model)?;
            // 1..=3 files; each may overlap with a path another ws also edits
            // (to force diff3 at merge time per `overlapping_edit_rate`).
            let n: usize = rng.random_range(1..=3);
            let mut files = Vec::with_capacity(n);
            for i in 0..n {
                let path = if rng.random_bool(profile.overlapping_edit_rate) {
                    // Shared path across workspaces → diff3 overlap.
                    let slot: u64 = rng.random_range(0..4);
                    format!("shared/file-{slot}.txt")
                } else {
                    // Ws-private path → no overlap.
                    format!("{}/file-{i}.txt", ws.0)
                };
                let blob: u64 = rng.random();
                let content = format!("ws={}\nseed-slot={blob}\nidx={i}\n", ws.0);
                // bn-1h9ue: under the dirty-trunk soak, a shared path may
                // commit an exec-bit flip, a symlink or a file->directory
                // change, so merges change modes and entry types under the
                // uncommitted trunk. Extra draws ONLY when the knob is on.
                if profile.trunk_weight > 0 && path.starts_with("shared/") {
                    files.push(rich_ws_edit(rng, path, content));
                } else {
                    files.push(FileEdit::write(path, content));
                }
            }
            // Canonical order: sort by path so the same `(ws, draws)` ⇒ same
            // bytes regardless of the chooser's draw order.
            files.sort_by(|a, b| a.path.cmp(&b.path));
            Some(Op::EditFiles { ws, files })
        }
        OpKind::Commit => {
            let candidates: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| s.has_uncommitted)
                .map(|(k, _)| k.clone())
                .collect();
            let ws = pick_from(rng, &candidates)?;
            let msg = Seeded(format!("commit @ {} #{}", ws.0, rng.random::<u32>()));
            Some(Op::Commit { ws, msg })
        }
        OpKind::Merge => {
            let candidates: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| s.has_commit && !s.in_flight_merge_source)
                .map(|(k, _)| k.clone())
                .collect();
            if candidates.is_empty() {
                return None;
            }
            let cap = candidates.len().min(2);
            let n = rng.random_range(1..=cap);
            let mut srcs: Vec<WsId> = candidates.choose_multiple(rng, n).cloned().collect();
            srcs.sort();
            Some(Op::Merge {
                srcs,
                into: Target::Default,
                destroy: rng.random_bool(0.5),
            })
        }
        OpKind::Sync => {
            let candidates: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| s.is_stale && !s.has_uncommitted)
                .map(|(k, _)| k.clone())
                .collect();
            let ws = pick_from(rng, &candidates)?;
            Some(Op::Sync { ws })
        }
        OpKind::Destroy => {
            let candidates: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| !s.in_flight_merge_source)
                .map(|(k, _)| k.clone())
                .collect();
            let ws = pick_from(rng, &candidates)?;
            // We require `force = true` whenever there is uncommitted work,
            // to remain Prime-Invariant compliant (the gen only emits ops the
            // driver could execute without abuse of `--force`).
            let st = model.workspaces.get(&ws)?;
            let force = st.has_uncommitted || rng.random_bool(0.25);
            Some(Op::Destroy { ws, force })
        }
        OpKind::Advance => {
            // Advance a workspace that has committed work and is clean — the
            // committed-ahead case routes through the guarded rebase path
            // (bn-8flz), which is the production code worth exercising. Falls
            // through (None) if no such workspace exists.
            let candidates: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| s.has_commit && !s.has_uncommitted)
                .map(|(k, _)| k.clone())
                .collect();
            let ws = pick_from(rng, &candidates)?;
            Some(Op::Advance { ws })
        }
        OpKind::OutOfMawCommit => {
            // A trunk commit is always model-valid (the default workspace
            // always exists). 1..=2 files, each either a `shared/*` path that
            // overlaps a workspace-touched path (per `overlapping_edit_rate` —
            // the FF-range-vs-sibling overlap case) or a trunk-private path.
            let n: usize = rng.random_range(1..=2);
            let mut files = Vec::with_capacity(n);
            for i in 0..n {
                let path = if rng.random_bool(profile.overlapping_edit_rate) {
                    let slot: u64 = rng.random_range(0..4);
                    format!("shared/file-{slot}.txt")
                } else {
                    format!("trunk/file-{i}.txt")
                };
                let blob: u64 = rng.random();
                let content = format!("trunk-commit\nseed-slot={blob}\nidx={i}\n");
                files.push(FileEdit::write(path, content));
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let msg = Seeded(format!("out-of-maw trunk commit #{}", rng.random::<u32>()));
            Some(Op::OutOfMawCommit { files, msg })
        }
        OpKind::DirtyTrunkWrite if profile.trunk_weight > 0 => Some(Op::DirtyTrunkWrite {
            files: rich_trunk_edits(rng),
        }),
        OpKind::DirtyTrunkWrite => {
            // Uncommitted write to a tracked trunk file — always valid. Bias
            // toward `shared/*` paths whose committed content a later merge can
            // change under the dirty bytes (the bn-1xmk killer shape).
            let n: usize = rng.random_range(1..=2);
            let mut files = Vec::with_capacity(n);
            for i in 0..n {
                let slot: u64 = rng.random_range(0..4);
                let path = format!("shared/file-{slot}.txt");
                let blob: u64 = rng.random();
                let content = format!("dirty-trunk\nseed-slot={blob}\nidx={i}\n");
                files.push(FileEdit::write(path, content));
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            Some(Op::DirtyTrunkWrite { files })
        }
        OpKind::Gc => {
            // gc is always valid. Half the time run the recovery-snapshot
            // sweep; pick a hostile-ish age threshold (0 drains the queue —
            // the bn-3uou stressor).
            let recovery_snapshots = rng.random_bool(0.5);
            let older_than_days = *[0_u64, 7, 30].choose(rng).expect("non-empty age set");
            Some(Op::Gc {
                recovery_snapshots,
                older_than_days,
            })
        }
        OpKind::CorruptWorktreeStatMasked => {
            // Only a workspace the model believes is status-CLEAN can be
            // poisoned: the mask recipe rebuilds the index from HEAD and then
            // asserts `git status --porcelain` is empty, which a genuinely
            // dirty workspace would fail. (The driver re-checks against the
            // real repo and no-ops if the model was optimistic.)
            let candidates: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| !s.has_uncommitted)
                .map(|(k, _)| k.clone())
                .collect();
            let ws = pick_from(rng, &candidates)?;
            // Victim hint: a path this workspace has committed, when we know
            // one. BTreeSet iteration is ordered, so the Vec is byte-stable.
            let known: Vec<String> = model
                .workspaces
                .get(&ws)
                .map(|s| s.committed_paths.iter().cloned().collect())
                .unwrap_or_default();
            let path = pick_from(rng, &known);
            Some(Op::CorruptWorktreeStatMasked {
                ws,
                path,
                nonce: rng.random(),
            })
        }
        OpKind::Recover => {
            let candidates: Vec<WsId> = model.destroyed.iter().cloned().collect();
            let src = pick_from(rng, &candidates)?;
            // Recover into a fresh slot; never overwrite a live ws.
            let to = WsId::slot(model.next_slot);
            Some(Op::Recover { ws: src, to })
        }
        OpKind::DestroyLiveMergeSource => {
            // The bn-cm63 class: pick a workspace that is *currently* a
            // source of an in-flight merge and destroy it. Only legal when
            // we actually have an in-flight merge; otherwise drop through.
            let live_sources: Vec<WsId> = model
                .workspaces
                .iter()
                .filter(|(_, s)| s.in_flight_merge_source)
                .map(|(k, _)| k.clone())
                .collect();
            let ws = pick_from(rng, &live_sources)?;
            // The Prime-Invariant `--force` is what the bn-cm63 chaos pattern
            // exercises; the destroy MUST capture a recovery snapshot.
            Some(Op::Destroy { ws, force: true })
        }
    }
}

/// Apply the just-emitted op to the abstract model so subsequent ops are
/// legal given the new state. Mirrors the driver's effect (abstractly).
fn apply_to_model(model: &mut AbstractModel, op: &Op) {
    match op {
        Op::WsCreate { ws, .. } => {
            // Allocate a slot equal to the id we emitted (slot was peeked).
            model.alloc_slot();
            model.create_ws(ws.clone(), false);
        }
        Op::EditFiles { ws, files } => {
            if let Some(st) = model.workspaces.get_mut(ws) {
                st.has_uncommitted = true;
                for f in files {
                    st.pending_paths.insert(f.path.clone());
                }
            }
        }
        Op::Commit { ws, .. } => {
            if let Some(st) = model.workspaces.get_mut(ws) {
                st.has_uncommitted = false;
                st.has_commit = true;
                st.committed_paths.append(&mut st.pending_paths);
            }
        }
        Op::Merge { srcs, destroy, .. } => {
            model.begin_merge(srcs);
            if *destroy {
                // The merge's `--destroy` semantics: sources will be gone
                // after the merge completes. The driver settles that; our
                // abstract bookkeeping just notes the *intent*: if this is
                // settled by `settle_one_in_flight_merge`, those sources
                // remain live in the model (matches "destroy may fail under
                // concurrent destroy"). The Destroy op explicitly removes.
            }
        }
        Op::Sync { ws } => {
            if let Some(st) = model.workspaces.get_mut(ws) {
                st.is_stale = false;
            }
        }
        Op::Destroy { ws, .. } => {
            if model.workspaces.remove(ws).is_some() {
                model.destroyed.insert(ws.clone());
            }
            // Also drop from any in-flight merge source set (the destroy
            // wins over the merge if it lands first; the driver records the
            // race). This is the bn-cm63 class — we *expect* a coherent
            // recovery; the oracle checks that.
            for set in &mut model.in_flight_merges {
                set.remove(ws);
            }
        }
        Op::Recover { ws, to } => {
            model.destroyed.remove(ws);
            model.create_ws(to.clone(), false);
            // Bump slot counter to match the `to` id we emitted.
            model.alloc_slot();
        }
        Op::Advance { ws } => {
            // Advance brings the workspace onto the current epoch (like sync,
            // but also replays committed-ahead work). Abstractly it clears
            // staleness; the commit stays (it is replayed, not dropped).
            if let Some(st) = model.workspaces.get_mut(ws) {
                st.is_stale = false;
            }
        }
        // bn-2bcx escape ops operate on trunk / global state, not a specific
        // tracked workspace, so they leave the per-workspace abstract model
        // untouched (they are always model-valid — see `try_emit`). The driver
        // materialises their real effect (trunk drift / dirty bytes / gc sweep)
        // and the new oracles judge it.
        Op::OutOfMawCommit { .. } | Op::DirtyTrunkWrite { .. } | Op::Gc { .. } => {}
        // bn-22jy: the corruption is INVISIBLE to git by construction — that is
        // the entire point of the stat-cache mask — so it must NOT set
        // `has_uncommitted`. Leaving the model's view "clean" is what keeps
        // `Op::Sync` emittable for the poisoned workspace, and the sync is the
        // production site (bn-154g preserve-before-overwrite) this op exists to
        // arm. A model that "knew" about the corruption would gate away the
        // very interleaving under test.
        Op::CorruptWorktreeStatMasked { ws, .. } => {
            // Explicitly a no-op on `ws`, spelled out rather than folded into
            // the trunk-op arm above: the reasons differ, and a future reader
            // must not "tidy" this into "the corruption dirties the workspace".
            debug_assert!(!ws.0.is_empty(), "corruption op must name a workspace");
        }
    }
}

// ---------------------------------------------------------------------------
// Fault selection — interop with maw_assurance::fault (T1.5)
// ---------------------------------------------------------------------------

/// Decide whether `op` carries a fault, and which named failpoint it lands
/// on. Faults attach only to ops whose execution path can plausibly reach
/// a `maw` invocation that trips the failpoint registry — currently
/// `Op::Merge` (any FSM phase) and `Op::Commit` (commit phase only, see
/// bn-18mv note below). Other ops (`Edit`, `Sync`, `Destroy`, …) carry
/// `FaultSpec::None` because the agent's reaction to them does not pass
/// through a phase a failpoint registry site fires from.
///
/// # bn-18mv: Commit ops also carry faults (commit-phase only)
///
/// Originally faults attached only to `Op::Merge`. The 2026-05-27 chaos
/// smoke surfaced that short plans (`plan_steps=4`, the sg2-sweep-pilot
/// bin default) frequently never emit a `Merge` step — the typical
/// shape is `ws_create / ws_create / edit / commit`. Without merges,
/// no fault, no `MAW_FP` env, no chaos. The fix below extends the seam
/// so an `Op::Commit` may carry one of the **commit-phase** failpoints
/// (`FP_COMMIT_BEFORE_BRANCH_CAS`, `FP_COMMIT_BETWEEN_CAS_OPS`,
/// `FP_COMMIT_AFTER_EPOCH_CAS`). These are legitimate chaos targets:
/// the maw-bench harness exports `MAW_FP=<spec>` on the agent
/// subprocess for the **entire run**, so any subsequent `maw ws merge`
/// the agent performs (organically, to leave the substrate coherent)
/// will trip the failpoint — even when the plan itself has no Merge.
///
/// Restricting Commit-op faults to the `commit` phase preserves the
/// invariant that a fault's named phase matches an FSM phase a `maw`
/// invocation can plausibly reach from the carrying op's execution
/// context. Merges still draw from every phase (no behaviour change
/// for the longer plans that contain Merge steps).
fn choose_fault(rng: &mut StdRng, profile: &ConditionProfile, op: &Op) -> FaultSpec {
    let phase_filter: Option<&str> = match op {
        Op::Merge { .. } => None, // any phase (preserves pre-bn-18mv behaviour)
        Op::Commit { .. } => Some("commit"), // commit-phase failpoints only
        _ => return FaultSpec::None,
    };
    if !rng.random_bool(profile.mid_op_kill_prob) {
        return FaultSpec::None;
    }
    let (phase, sites) = if let Some(want) = phase_filter {
        // Find the entry for the named phase. The CRASHABLE_BY_PHASE table is
        // a fixed compile-time constant so this lookup never fails in practice;
        // the fallback to the full draw is defensive (a future edit that
        // renames `"commit"` would otherwise silently revert to merge-only
        // chaos for Commit ops).
        CRASHABLE_BY_PHASE
            .iter()
            .copied()
            .find(|(p, _)| *p == want)
            .unwrap_or_else(|| CRASHABLE_BY_PHASE[rng.random_range(0..CRASHABLE_BY_PHASE.len())])
    } else {
        CRASHABLE_BY_PHASE[rng.random_range(0..CRASHABLE_BY_PHASE.len())]
    };
    let name = sites[rng.random_range(0..sites.len())];
    FaultSpec::Failpoint {
        name: name.to_string(),
        phase: phase.to_string(),
    }
}

/// bn-1jfui: the biased target-update fault for a dirty-trunk `Merge` at
/// `index`, or `None` when the side draw says "leave the fault alone".
///
/// Uses its own RNG keyed on `(seed, index)` so the plan RNG — and with it
/// every op — is untouched.
fn dirty_trunk_crash_fault(
    seed: u64,
    index: usize,
    profile: &ConditionProfile,
) -> Option<FaultSpec> {
    let key = seed ^ 0xD1B7_7C2A_5EED_0000_u64 ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut side = StdRng::seed_from_u64(key);
    if side.random_range(0..100_u32) >= profile.dirty_trunk_crash_pct {
        return None;
    }
    let name = DIRTY_TRUNK_CRASH_SITES[side.random_range(0..DIRTY_TRUNK_CRASH_SITES.len())];
    debug_assert!(
        CRASHABLE_BY_PHASE
            .iter()
            .any(|(phase, sites)| *phase == "cleanup" && sites.contains(&name)),
        "{name} must be a cleanup-phase crash site"
    );
    Some(FaultSpec::Failpoint {
        name: name.to_owned(),
        phase: "cleanup".to_owned(),
    })
}

/// bn-1ldwy: whether the `Merge` at `(seed, index)` targets the attached
/// workspace. Side RNG (its own key), so no op, fault or clock moves.
fn into_ws_redirect(seed: u64, index: usize, profile: &ConditionProfile) -> bool {
    let key = seed ^ 0x1D3A_77E5_0B5E_0000_u64 ^ (index as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    StdRng::seed_from_u64(key).random_range(0..100_u32) < profile.into_ws_pct
}

// ---------------------------------------------------------------------------
// bn-1h9ue: rich dirty-trunk / workspace edits for the dirty-trunk soak
// ---------------------------------------------------------------------------

/// The `trunk_weight` of [`ConditionProfile::sg1_soak`]. With the default
/// core op weights (sum 64) this makes roughly one step in six an uncommitted
/// trunk edit; since the trunk is never committed, nearly every merge after
/// the first such edit replays a dirty trunk.
pub const SG1_SOAK_TRUNK_WEIGHT: u32 = 12;

/// The `dirty_trunk_crash_pct` of [`ConditionProfile::sg1_soak`]: one merge
/// in ten after the first dirty-trunk write crashes inside the target update
/// ([`DIRTY_TRUNK_CRASH_SITES`] — half of them in the bn-15fzo resume window).
pub const SG1_SOAK_DIRTY_TRUNK_CRASH_PCT: u32 = 10;

/// The `into_ws_pct` of [`ConditionProfile::sg1_soak`] (bn-1ldwy): one merge
/// in five goes `--into ws:<name>` ([`INTO_WS_TARGET`]). Low enough that most merges
/// still replay the dirty default trunk.
pub const SG1_SOAK_INTO_WS_PCT: u32 = 20;

/// The `into_ws_pct` the production-code DST tier runs (bn-1ldwy).
pub const PRODUCTION_TIER_INTO_WS_PCT: u32 = 20;

/// Symlink targets the rich edits draw from, relative to `shared/`: siblings
/// the workspaces also commit (so a link can point at tracked content), a
/// path outside `shared/`, and dangling names.
const LINK_TARGETS: &[&str] = &[
    "file-0.txt",
    "file-1.txt",
    "file-2.txt",
    "../README.md",
    "dangling-a",
    "dangling-b",
];

fn draw_link_target(rng: &mut StdRng) -> String {
    LINK_TARGETS[rng.random_range(0..LINK_TARGETS.len())].to_owned()
}

/// A workspace edit of a `shared/*` path under the dirty-trunk soak: mostly
/// plain writes, sometimes an exec-bit flip, a symlink or a file->directory
/// change. Workspaces never emit `Delete` (deletions reach trunk through the
/// merge of a tree that lacks a path).
fn rich_ws_edit(rng: &mut StdRng, path: String, content: String) -> FileEdit {
    let roll: u32 = rng.random_range(0..100);
    let (kind, content) = match roll {
        0..60 => (EditKind::Write, content),
        60..75 => (EditKind::ExecFlip, content),
        75..90 => (EditKind::Symlink, draw_link_target(rng)),
        _ => (EditKind::Dir, content),
    };
    FileEdit {
        path,
        content,
        kind,
    }
}

/// The edits of one dirty-trunk step under the soak: 1..=3 uncommitted
/// mutations of the default worktree, mostly over the `shared/*` paths the
/// workspaces commit (so the next merge's replay meets a changed committed
/// side), sometimes a brand-new untracked `trunk/*` file.
fn rich_trunk_edits(rng: &mut StdRng) -> Vec<FileEdit> {
    let n: usize = rng.random_range(1..=3);
    let mut files = Vec::with_capacity(n);
    for i in 0..n {
        let path = if rng.random_bool(0.85) {
            format!("shared/file-{}.txt", rng.random_range(0..4_u32))
        } else {
            format!("trunk/new-{}.txt", rng.random_range(0..2_u32))
        };
        let blob: u64 = rng.random();
        let content = format!("dirty-trunk\nseed-slot={blob}\nidx={i}\n");
        let roll: u32 = rng.random_range(0..100);
        let (kind, content) = match roll {
            0..45 => (EditKind::Write, content),
            45..60 => (EditKind::ExecFlip, content),
            60..75 => (EditKind::Symlink, draw_link_target(rng)),
            75..85 => (EditKind::Dir, content),
            _ => (EditKind::Delete, String::new()),
        };
        files.push(FileEdit {
            path,
            content,
            kind,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

// ---------------------------------------------------------------------------
// Small RNG helpers — kept inline and free of any HashMap iteration
// ---------------------------------------------------------------------------

fn weighted_choice(rng: &mut StdRng, choices: &[(OpKind, u32)]) -> OpKind {
    let total: u32 = choices.iter().map(|(_, w)| *w).sum();
    let pick = rng.random::<u32>() % total.max(1);
    let mut acc = 0;
    for (k, w) in choices {
        acc += *w;
        if pick < acc {
            return *k;
        }
    }
    choices[0].0
}

fn pick_live_ws(rng: &mut StdRng, model: &AbstractModel) -> Option<WsId> {
    pick_from(rng, &model.live_ws_ids())
}

fn pick_from<T: Clone>(rng: &mut StdRng, xs: &[T]) -> Option<T> {
    if xs.is_empty() {
        return None;
    }
    Some(xs[rng.random_range(0..xs.len())].clone())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Determinism: same `(seed, profile)` ⇒ byte-identical canonical JSON.
    #[test]
    fn plan_is_byte_identical_for_same_seed() {
        let profile = ConditionProfile::default();
        for seed in [0_u64, 1, 7, 42, 99, 12345, u64::MAX] {
            let a = DefaultScenarioGenerator::generate(seed, &profile);
            let b = DefaultScenarioGenerator::generate(seed, &profile);
            assert_eq!(
                a.canonical_json().expect("ser a"),
                b.canonical_json().expect("ser b"),
                "seed {seed} replay diverged",
            );
        }
    }

    /// Determinism also holds across profiles: changing the profile changes
    /// the bytes (sanity), but the same profile bytes again ⇒ identical.
    #[test]
    fn plan_distinguishes_profiles_but_is_byte_identical_per_profile() {
        let p1 = ConditionProfile::new(2, 0.10, 0.20, 0.10);
        let p2 = ConditionProfile::new(5, 0.25, 0.40, 0.30);
        let a = DefaultScenarioGenerator::generate(123, &p1);
        let b = DefaultScenarioGenerator::generate(123, &p1);
        let c = DefaultScenarioGenerator::generate(123, &p2);
        assert_eq!(
            a.canonical_json().expect("ser a"),
            b.canonical_json().expect("ser b"),
        );
        assert_ne!(
            a.canonical_json().expect("ser a"),
            c.canonical_json().expect("ser c"),
        );
    }

    /// The generator only emits ops valid in the abstract model state.
    /// Replay each plan through the same abstract model and assert no op
    /// fires against an impossible precondition.
    #[test]
    fn only_emits_model_valid_ops() {
        let profile = ConditionProfile::default();
        for seed in 0..200_u64 {
            let plan = DefaultScenarioGenerator::generate(seed, &profile);
            validate_plan_against_model(&plan, seed);
        }
    }

    /// Stronger validity sweep across a long plan and several profile shapes.
    #[test]
    fn only_emits_model_valid_ops_long_plan_many_profiles() {
        let profiles = [
            ConditionProfile::new(1, 0.0, 0.0, 0.0),
            ConditionProfile::new(2, 0.5, 0.0, 0.5),
            ConditionProfile::new(4, 0.0, 1.0, 0.0),
            ConditionProfile::new(8, 1.0, 1.0, 1.0),
        ];
        for profile in &profiles {
            for seed in 0..40_u64 {
                let plan = generate_plan(seed, profile, 256);
                validate_plan_against_model(&plan, seed);
            }
        }
    }

    /// `git_time` is monotonic non-decreasing and seed-derived.
    #[test]
    fn git_time_is_monotonic_and_deterministic() {
        let profile = ConditionProfile::default();
        for seed in 0..50_u64 {
            let plan = DefaultScenarioGenerator::generate(seed, &profile);
            // Monotonic.
            for w in plan.steps.windows(2) {
                assert!(
                    w[0].git_time <= w[1].git_time,
                    "seed {seed}: git_time regressed {} -> {}",
                    w[0].git_time,
                    w[1].git_time,
                );
            }
            // Strict-ish progression (at least the last step is past the base).
            let last = plan.steps.last().expect("plan has steps");
            assert!(
                last.git_time > GIT_TIME_BASE,
                "seed {seed}: git_time never advanced past base",
            );
            // Deterministic across replays.
            let plan2 = DefaultScenarioGenerator::generate(seed, &profile);
            let g1: Vec<i64> = plan.steps.iter().map(|s| s.git_time).collect();
            let g2: Vec<i64> = plan2.steps.iter().map(|s| s.git_time).collect();
            assert_eq!(g1, g2, "seed {seed}: git_time not seed-derived");
        }
    }

    /// The bn-cm63 class is reachable: there exists a seed under which the
    /// plan contains an `Op::Destroy` of a workspace that is, *at the moment
    /// of destroy emission*, a source of a concurrent in-flight `Op::Merge`.
    ///
    /// We assert by **construction**: replay the plan through the same
    /// abstract model the generator uses; when an `Op::Destroy { ws, .. }`
    /// fires while `ws` is in some `in_flight_merges` set, that is the
    /// hostile interleaving. The first seed that produces this is pinned as
    /// the canonical regression seed for downstream T1.4 / T1.6 to consume.
    #[test]
    fn seed_reaches_bn_cm63_class() {
        let profile = ConditionProfile::default();
        let mut found: Option<u64> = None;
        for seed in 0..200_u64 {
            if plan_reaches_bn_cm63(&DefaultScenarioGenerator::generate(seed, &profile)) {
                found = Some(seed);
                break;
            }
        }
        let seed = found.expect("no seed in 0..200 reached the bn-cm63 class");
        // Pin the *canonical* seed (the first one) for downstream T1.4 /
        // T1.6 to hard-code as a permanent regression seed (bn-3ryq corpus).
        // At the time of writing the first hit was seed = 1 (re-verified
        // post-bn-18mv: the extra RNG dice rolled per Commit step did NOT
        // shift the first-hit index).
        assert_eq!(
            seed, CANONICAL_BN_CM63_SEED,
            "first bn-cm63-reaching seed shifted; downstream regression seeds need re-pinning",
        );
        // Re-derive to be sure the same seed reproduces under another sweep.
        assert!(plan_reaches_bn_cm63(&DefaultScenarioGenerator::generate(
            seed, &profile
        )));
    }

    /// Test-local alias for the module-level [`super::CANONICAL_BN_CM63_SEED`].
    use super::CANONICAL_BN_CM63_SEED;

    /// The hostile interleaving is reachable under a *spectrum* of profiles
    /// (not a freak of the default knob vector).
    #[test]
    fn bn_cm63_reachable_under_multiple_profiles() {
        let profiles = [
            ConditionProfile::new(2, 0.0, 0.0, 0.0),
            ConditionProfile::new(4, 0.5, 0.5, 0.5),
            ConditionProfile::new(8, 1.0, 1.0, 1.0),
        ];
        for profile in &profiles {
            let mut hit = false;
            for seed in 0..500_u64 {
                if plan_reaches_bn_cm63(&generate_plan(seed, profile, 128)) {
                    hit = true;
                    break;
                }
            }
            assert!(
                hit,
                "no seed in 0..500 reached bn-cm63 under profile {profile:?}"
            );
        }
    }

    /// `FaultSpec` only attaches to merge or commit ops (bn-18mv), and only
    /// at known failpoints. Commit ops carry **commit-phase** failpoints only;
    /// merges may carry any phase. Other ops (`Edit`, `Sync`, `Destroy`, …)
    /// never carry a fault because no failpoint registry site fires from
    /// their execution context.
    #[test]
    fn faults_attach_only_to_merges_or_commits_at_known_sites() {
        let known: std::collections::HashSet<&str> = CRASHABLE_BY_PHASE
            .iter()
            .flat_map(|(_, sites)| sites.iter().copied())
            .collect();
        let commit_sites: std::collections::HashSet<&str> = CRASHABLE_BY_PHASE
            .iter()
            .find(|(p, _)| *p == "commit")
            .map(|(_, sites)| sites.iter().copied().collect())
            .unwrap_or_default();
        // mid_op_kill_prob=1.0 forces every Merge/Commit op to carry a fault.
        let profile = ConditionProfile::new(4, 1.0, 0.5, 0.3);
        let plan = generate_plan(7, &profile, 256);
        for step in &plan.steps {
            match (&step.op, &step.fault) {
                (Op::Merge { .. }, FaultSpec::Failpoint { name, .. }) => {
                    assert!(known.contains(name.as_str()), "unknown failpoint {name}");
                }
                (Op::Commit { .. }, FaultSpec::Failpoint { name, phase }) => {
                    assert!(known.contains(name.as_str()), "unknown failpoint {name}");
                    assert_eq!(phase, "commit", "Commit op fault outside commit phase");
                    assert!(
                        commit_sites.contains(name.as_str()),
                        "Commit op fault site {name} not in commit phase"
                    );
                }
                (_, FaultSpec::None) => {}
                (op, FaultSpec::Failpoint { .. }) => {
                    panic!("non-merge / non-commit op carries a fault: {op:?}");
                }
            }
        }
    }

    /// bn-18mv: under a chaos-armed profile (`mid_op_kill_prob` at the C4
    /// hostile knobs, the same value `SweepDriver::drive` injects via
    /// `to_profile_with_chaos(1.0)` when `--chaos=on` is asserted) at the
    /// driver's chaos-on plan-steps floor (8 — see `driver.rs:plan_steps_effective`),
    /// at least M out of N fixed seeds must emit ≥1 `FaultSpec::Failpoint`
    /// step. This is the integration pin for the chaos pipeline.
    ///
    /// Pre-bn-18mv, faults attached only to `Op::Merge` and ALL plans at
    /// the bin's `plan_steps=4` carried zero faults (the 2026-05-27 smoke
    /// surfaced empty `manifest.chaos_env`). The bn-18mv fix has two parts:
    /// (a) `choose_fault` here may also attach commit-phase faults to
    /// `Op::Commit`; (b) `SweepDriver` floors `plan_steps` to 8 when
    /// chaos is on (short plans starve the chooser of fault-eligible ops).
    /// Together these lift the per-plan failpoint coverage from ~0% to
    /// ~57% at `mid_op_kill_prob=1.0` — empirically measured.
    ///
    /// The threshold (3 of 10) is Wilson-loose to be flake-resistant: with
    /// p ≈ 0.57, Pr[<3 hits in 10] ≈ 0.7%. Any future regression that
    /// removes commit-phase chaos OR re-lowers the plan_steps floor will
    /// drop the hit rate to ~0% and trip this test deterministically.
    #[test]
    fn bn_18mv_chaos_armed_plans_emit_failpoint_at_target_rate() {
        const PLAN_STEPS: usize = 8; // SweepDriver chaos-on floor (bn-18mv)
        const N: usize = 10;
        const MIN_HITS: usize = 3; // Wilson-loose; expected ~5-6
        // Profile matches what `SweepDriver` builds at `--chaos=on` via
        // `to_profile_with_chaos(1.0)` over the C4 hostile cell.
        let profile = ConditionProfile::new(4, 1.0, 1.0, 0.2);
        let mut hits = 0;
        let mut plans_dump: Vec<String> = Vec::new();
        for seed in 0..N as u64 {
            let plan = generate_plan(seed, &profile, PLAN_STEPS);
            let n_faults = plan
                .steps
                .iter()
                .filter(|s| matches!(s.fault, FaultSpec::Failpoint { .. }))
                .count();
            if n_faults >= 1 {
                hits += 1;
            } else {
                plans_dump.push(format!(
                    "seed={seed} ops={:?}",
                    plan.steps.iter().map(|s| &s.op).collect::<Vec<_>>(),
                ));
            }
        }
        assert!(
            hits >= MIN_HITS,
            "bn-18mv regression: only {hits}/{N} plans carried >=1 failpoint \
             at plan_steps={PLAN_STEPS}, mid_op_kill_prob=1.0 \
             (expected >={MIN_HITS}). Misses:\n  {}",
            plans_dump.join("\n  "),
        );
    }

    /// A plan with zero `mid_op_kill_prob` never carries a fault.
    #[test]
    fn zero_fault_prob_means_no_faults() {
        let profile = ConditionProfile::new(3, 0.0, 0.3, 0.2);
        for seed in 0..50_u64 {
            let plan = generate_plan(seed, &profile, 256);
            for step in &plan.steps {
                assert!(matches!(step.fault, FaultSpec::None));
            }
        }
    }

    /// `Merge.srcs` is always canonically sorted (determinism contract:
    /// no chooser-order leak into the plan bytes).
    #[test]
    fn merge_srcs_are_sorted() {
        for seed in 0..50_u64 {
            let plan = generate_plan(seed, &ConditionProfile::default(), 256);
            for step in &plan.steps {
                if let Op::Merge { srcs, .. } = &step.op {
                    let mut sorted = srcs.clone();
                    sorted.sort();
                    assert_eq!(srcs, &sorted, "Merge.srcs not sorted in seed {seed}");
                }
            }
        }
    }

    /// `EditFiles.files` is always canonically sorted by path.
    #[test]
    fn edit_files_paths_are_sorted() {
        for seed in 0..50_u64 {
            let plan = generate_plan(seed, &ConditionProfile::default(), 256);
            for step in &plan.steps {
                if let Op::EditFiles { files, .. } = &step.op {
                    let mut sorted = files.clone();
                    sorted.sort_by(|a, b| a.path.cmp(&b.path));
                    assert_eq!(files, &sorted, "EditFiles.files not sorted in seed {seed}");
                }
            }
        }
    }

    // -------------------------------------------------------------------
    // bn-2bcx: escape-path op coverage
    // -------------------------------------------------------------------

    /// The escape weight defaults to 0 and is `#[serde(default)]`, so enabling
    /// it must be the ONLY thing that introduces the new ops. Critically: a
    /// default-profile plan (escape_weight = 0) is byte-identical to what it
    /// was before bn-2bcx — the bn-2yzz campaign's seed→plan stream is
    /// unchanged. We assert the default plan contains NONE of the escape ops.
    #[test]
    fn default_profile_never_emits_escape_ops() {
        let profile = ConditionProfile::default();
        assert_eq!(profile.escape_weight, 0, "default escape_weight must be 0");
        for seed in 0..200_u64 {
            let plan = generate_plan(profile_seed(seed), &profile, 128).steps;
            for step in &plan {
                assert!(
                    !matches!(
                        step.op,
                        Op::OutOfMawCommit { .. } | Op::DirtyTrunkWrite { .. } | Op::Gc { .. }
                    ),
                    "default profile emitted an escape op at seed {seed}: {:?}",
                    step.op
                );
            }
        }
    }

    /// Enabling `escape_weight` keeps every emitted plan model-valid and does
    /// actually surface the three new ops across a seed sweep.
    #[test]
    fn escape_weight_emits_valid_escape_ops() {
        let profile = ConditionProfile::default().with_escape_weight(8);
        let mut saw_commit = false;
        let mut saw_dirty = false;
        let mut saw_gc = false;
        for seed in 0..200_u64 {
            let plan = generate_plan(seed, &profile, 128);
            validate_plan_against_model(&plan, seed);
            for step in &plan.steps {
                match step.op {
                    Op::OutOfMawCommit { .. } => saw_commit = true,
                    Op::DirtyTrunkWrite { .. } => saw_dirty = true,
                    Op::Gc { .. } => saw_gc = true,
                    _ => {}
                }
            }
        }
        assert!(saw_commit, "no OutOfMawCommit op emitted across 0..200");
        assert!(saw_dirty, "no DirtyTrunkWrite op emitted across 0..200");
        assert!(saw_gc, "no Gc op emitted across 0..200");
    }

    /// Escape-enabled plans are still byte-identical per (seed, profile).
    #[test]
    fn escape_plan_is_byte_identical_for_same_seed() {
        let profile = ConditionProfile::default().with_escape_weight(8);
        for seed in [0_u64, 1, 42, 99, u64::MAX] {
            let a = generate_plan(seed, &profile, 96);
            let b = generate_plan(seed, &profile, 96);
            assert_eq!(
                a.canonical_json().expect("ser a"),
                b.canonical_json().expect("ser b"),
                "escape-profile seed {seed} replay diverged",
            );
        }
    }

    /// The bn-rah2 regression plan has the load-bearing shape: a
    /// committed-ahead sibling, an out-of-maw trunk commit, then a merge that
    /// must absorb the drift.
    #[test]
    fn bn_rah2_regression_plan_has_expected_shape() {
        let plan = bn_rah2_regression_plan();
        assert_eq!(plan.seed, BN_RAH2_REGRESSION_SEED);
        let ops: Vec<&Op> = plan.steps.iter().map(|s| &s.op).collect();
        // committed-ahead sibling: create + edit + commit of ws-sibling.
        assert!(matches!(ops[0], Op::WsCreate { ws, .. } if ws.0 == "ws-sibling"));
        assert!(matches!(ops[2], Op::Commit { ws, .. } if ws.0 == "ws-sibling"));
        // the arming out-of-maw trunk commit.
        assert!(ops.iter().any(|o| matches!(o, Op::OutOfMawCommit { .. })));
        // the absorbing merge is last.
        assert!(matches!(
            ops.last().unwrap(),
            Op::Merge {
                into: Target::Default,
                ..
            }
        ));
        // regression plans are self-consistent under the abstract model.
        validate_plan_against_model(&plan, plan.seed);
    }

    /// bn-1sbjf: the targeted crash plan faults exactly one merge, at the
    /// requested cleanup-phase site, after the trunk is dirtied, and a later
    /// merge follows it (the recovery trigger). One distinct seed per site.
    #[test]
    fn bn_1sbjf_target_update_crash_plan_has_expected_shape() {
        let mut seeds = std::collections::BTreeSet::new();
        for fp in [
            "FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT",
            "FP_CLEANUP_AFTER_DEFAULT_CHECKOUT",
        ] {
            let plan = bn_1sbjf_target_update_crash_plan(fp);
            assert!(seeds.insert(plan.seed), "seed reused for {fp}");
            let faulted: Vec<usize> = plan
                .steps
                .iter()
                .filter(|s| s.fault.is_some())
                .map(|s| s.index)
                .collect();
            assert_eq!(faulted, vec![7], "{fp}");
            assert_eq!(
                plan.steps[7].fault,
                FaultSpec::Failpoint {
                    name: fp.to_owned(),
                    phase: "cleanup".to_owned(),
                }
            );
            assert!(matches!(plan.steps[6].op, Op::DirtyTrunkWrite { .. }));
            assert!(matches!(plan.steps[7].op, Op::Merge { .. }));
            assert!(matches!(plan.steps[8].op, Op::Merge { .. }));
            validate_plan_against_model(&plan, plan.seed);
        }
    }

    /// A non-cleanup site is refused (the plan's fault phase would lie).
    #[test]
    #[should_panic(expected = "not a cleanup-phase crash site")]
    fn bn_1sbjf_target_update_crash_plan_rejects_other_phases() {
        let _ = bn_1sbjf_target_update_crash_plan("FP_COMMIT_BETWEEN_CAS_OPS");
    }

    /// The bn-1xmk regression plan dirties the same tracked trunk path the
    /// merge changes.
    #[test]
    fn bn_1xmk_regression_plan_has_expected_shape() {
        let plan = bn_1xmk_regression_plan();
        assert_eq!(plan.seed, BN_1XMK_REGRESSION_SEED);
        let mut committed_hot = false;
        let mut dirtied_hot = false;
        for step in &plan.steps {
            let hits_hot = |files: &[FileEdit]| files.iter().any(|f| f.path == "shared/hot.txt");
            match &step.op {
                Op::EditFiles { files, .. } => committed_hot |= hits_hot(files),
                Op::DirtyTrunkWrite { files } => dirtied_hot |= hits_hot(files),
                _ => {}
            }
        }
        assert!(committed_hot, "ws-a must commit a change to shared/hot.txt");
        assert!(dirtied_hot, "trunk must be dirtied on shared/hot.txt");
        assert!(matches!(
            plan.steps.last().unwrap().op,
            Op::Merge {
                into: Target::Default,
                ..
            }
        ));
        validate_plan_against_model(&plan, plan.seed);
    }

    /// The bn-286g regression plan makes TWO workspaces commit the SAME path
    /// before merging one of them — that collision is what forces the sibling's
    /// replay to conflict (and rewrite the sibling's blob into markers).
    /// Without the collision the plan would be vacuous.
    #[test]
    fn bn_286g_regression_plan_has_expected_shape() {
        let plan = bn_286g_regression_plan();
        assert_eq!(plan.seed, BN_286G_REGRESSION_SEED);
        let hot = "shared/hot.txt";
        let mut committers: Vec<&str> = Vec::new();
        for step in &plan.steps {
            if let Op::EditFiles { ws, files } = &step.op
                && files.iter().any(|f| f.path == hot)
            {
                committers.push(ws.0.as_str());
            }
        }
        committers.sort_unstable();
        assert_eq!(
            committers,
            vec!["ws-merge", "ws-sibling"],
            "both workspaces must edit {hot} or the sibling replay cannot conflict"
        );
        // The two sides must carry DIFFERENT bytes, else the replay is clean.
        let mut contents: Vec<&str> = plan
            .steps
            .iter()
            .filter_map(|s| match &s.op {
                Op::EditFiles { files, .. } => files
                    .iter()
                    .find(|f| f.path == hot)
                    .map(|f| f.content.as_str()),
                _ => None,
            })
            .collect();
        contents.sort_unstable();
        contents.dedup();
        assert_eq!(contents.len(), 2, "the two sides must differ textually");
        // The merge has only ws-merge as a source; the sibling's sync is last.
        let [.., merge, sync] = plan.steps.as_slice() else {
            panic!("too few steps");
        };
        assert!(matches!(
            &merge.op,
            Op::Merge { srcs, into: Target::Default, .. } if srcs.len() == 1 && srcs[0].0 == "ws-merge"
        ));
        assert!(matches!(&sync.op, Op::Sync { ws } if ws.0 == "ws-sibling"));
        validate_plan_against_model(&plan, plan.seed);
    }

    /// Tiny helper: mixes the loop index into a fixed base so
    /// `default_profile_never_emits_escape_ops` sweeps a spread of seeds.
    const fn profile_seed(i: u64) -> u64 {
        i.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    /// T2.1 (bn-4qwp) acceptance — "same seed yields the same scenario
    /// regardless of driver". Because the generator is now the single source
    /// of truth (this crate), the SG1 in-proc driver and the SG2 real-agent
    /// driver both consume the bytes asserted here. If this byte snapshot
    /// changes, BOTH downstream drivers see the change in lockstep — that is
    /// the "no fork/copy" guarantee in a regression test.
    #[test]
    fn t21_shared_generator_byte_pin_for_canonical_seed() {
        let profile = ConditionProfile::default();
        let plan_a = DefaultScenarioGenerator::generate(CANONICAL_BN_CM63_SEED, &profile);
        let plan_b = DefaultScenarioGenerator::generate(CANONICAL_BN_CM63_SEED, &profile);
        // Cross-replay byte-identity (same as plan_is_byte_identical_for_same_seed
        // but pinned specifically to the canonical seed downstream consumers
        // hard-code).
        assert_eq!(
            plan_a.canonical_json().expect("ser a"),
            plan_b.canonical_json().expect("ser b"),
            "T2.1 shared generator is NOT byte-identical for the canonical \
             bn-cm63 seed — both SG1 and SG2 drivers will diverge on replay"
        );
        // First op is always the synthetic starter create — pin its shape so
        // the contract any downstream driver (in-proc OR agent harness)
        // expects at step 0 is locked in this single source of truth.
        let first = plan_a.steps.first().expect("plan has at least one step");
        assert_eq!(first.index, 0);
        assert!(matches!(first.op, Op::WsCreate { .. }));
        assert!(matches!(first.fault, FaultSpec::None));
        assert_eq!(first.git_time, GIT_TIME_BASE_FOR_DRIVER);
    }

    // -------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------

    /// Replays `plan` through the same abstract model used by the generator
    /// and asserts every op's preconditions hold. This is the "no nonsense
    /// sequences" acceptance criterion (bn-1f53).
    pub fn validate_plan_against_model(plan: &ScenarioPlan, seed: u64) {
        let mut model = AbstractModel::default();
        for step in &plan.steps {
            // Settle an in-flight merge with the same probability the chooser
            // uses, but: validation is about preconditions of the op *as
            // emitted*, not about replicating the chooser's RNG. So we
            // validate against current state, without forcing settle.
            check_precondition(&model, &step.op, seed, step.index);
            apply_to_model(&mut model, &step.op);
        }
    }

    fn check_precondition(model: &AbstractModel, op: &Op, seed: u64, index: usize) {
        match op {
            Op::WsCreate { ws, .. } => {
                assert!(
                    !model.workspaces.contains_key(ws),
                    "seed {seed} step {index}: WsCreate of extant {ws:?}",
                );
            }
            Op::EditFiles { ws, files } => {
                assert!(
                    model.workspaces.contains_key(ws),
                    "seed {seed} step {index}: EditFiles on nonexistent {ws:?}",
                );
                assert!(!files.is_empty(), "EditFiles with zero files");
            }
            Op::Commit { ws, .. } => {
                let st = model.workspaces.get(ws).unwrap_or_else(|| {
                    panic!("seed {seed} step {index}: Commit on nonexistent {ws:?}")
                });
                assert!(
                    st.has_uncommitted,
                    "seed {seed} step {index}: Commit on clean {ws:?}",
                );
            }
            Op::Merge { srcs, .. } => {
                assert!(!srcs.is_empty(), "Merge with zero sources");
                for s in srcs {
                    let st = model.workspaces.get(s).unwrap_or_else(|| {
                        panic!("seed {seed} step {index}: Merge source nonexistent {s:?}")
                    });
                    assert!(
                        st.has_commit,
                        "seed {seed} step {index}: Merge source {s:?} has no commit",
                    );
                }
            }
            Op::Sync { ws } => {
                let st = model.workspaces.get(ws).unwrap_or_else(|| {
                    panic!("seed {seed} step {index}: Sync on nonexistent {ws:?}")
                });
                assert!(
                    !st.has_uncommitted,
                    "seed {seed} step {index}: Sync on dirty {ws:?}",
                );
            }
            Op::Destroy { ws, force } => {
                let st = model.workspaces.get(ws).unwrap_or_else(|| {
                    panic!("seed {seed} step {index}: Destroy of nonexistent {ws:?}")
                });
                if st.has_uncommitted {
                    assert!(*force, "Destroy of dirty {ws:?} without --force");
                }
            }
            Op::Recover { ws, to } => {
                assert!(
                    model.destroyed.contains(ws),
                    "seed {seed} step {index}: Recover of non-destroyed {ws:?}",
                );
                assert!(
                    !model.workspaces.contains_key(to),
                    "seed {seed} step {index}: Recover overwriting extant {to:?}",
                );
            }
            Op::Advance { ws } => {
                let st = model.workspaces.get(ws).unwrap_or_else(|| {
                    panic!("seed {seed} step {index}: Advance on nonexistent {ws:?}")
                });
                assert!(
                    st.has_commit && !st.has_uncommitted,
                    "seed {seed} step {index}: Advance on {ws:?} without clean committed work",
                );
            }
            Op::OutOfMawCommit { files, .. } | Op::DirtyTrunkWrite { files } => {
                // Trunk-level ops: always valid; just assert they carry work.
                assert!(
                    !files.is_empty(),
                    "seed {seed} step {index}: trunk op with zero files",
                );
            }
            Op::Gc { .. } => { /* always valid */ }
            Op::CorruptWorktreeStatMasked { ws, .. } => {
                let st = model.workspaces.get(ws).unwrap_or_else(|| {
                    panic!(
                        "seed {seed} step {index}: CorruptWorktreeStatMasked on nonexistent {ws:?}"
                    )
                });
                assert!(
                    !st.has_uncommitted,
                    "seed {seed} step {index}: CorruptWorktreeStatMasked on dirty {ws:?} \
                     (the stat mask can only be established on a status-clean workspace)",
                );
            }
        }
    }

    /// Returns `true` iff the plan contains an `Op::Destroy { ws, .. }` that
    /// fires while `ws` is in some in-flight merge source set. Reuses the
    /// generator's abstract-model bookkeeping verbatim.
    fn plan_reaches_bn_cm63(plan: &ScenarioPlan) -> bool {
        let mut model = AbstractModel::default();
        for step in &plan.steps {
            if let Op::Destroy { ws, .. } = &step.op {
                let is_live_source = model.in_flight_merges.iter().any(|s| s.contains(ws));
                if is_live_source {
                    return true;
                }
            }
            apply_to_model(&mut model, &step.op);
        }
        false
    }
}

// ---------------------------------------------------------------------------
// bn-22jy: pinned default-profile op-stream digest
// ---------------------------------------------------------------------------

/// FNV-1a 64-bit over `bytes`. Deliberately hand-rolled: the pinned
/// default-profile digest below must be stable **forever**, so it may not
/// depend on `std::collections::hash_map::DefaultHasher` (whose algorithm is
/// explicitly unspecified across Rust releases) nor on an external crate whose
/// version could change under us. FNV-1a is fully specified by these four
/// lines, so the constant means the same thing in ten years.
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x1000_0193);
    }
    h
}

/// Digest of the **op stream** (not the profile) produced by
/// [`ConditionProfile::default`] over a fixed seed/step sweep.
///
/// This is the artifact the "default profile stays byte-identical" rule
/// (bn-2bcx, restated by bn-22jy) is actually about: the sequence of ops a seed
/// expands into. The `ConditionProfile` struct itself gains a `#[serde(default)]`
/// field whenever a new gated op class is added — that changes the *profile*
/// JSON but MUST NOT change a single op, fault or `git_time` in the stream.
/// Hashing `plan.steps` (and not `plan.profile`) is what makes the distinction
/// testable instead of aspirational.
///
/// # Panics
///
/// If a generated plan fails to serialize, which would itself be a defect in
/// the plan types.
#[must_use]
pub fn default_profile_op_stream_digest() -> u64 {
    op_stream_digest(&ConditionProfile::default())
}

/// [`default_profile_op_stream_digest`] for an arbitrary profile: FNV-1a over
/// the JSON of `plan.steps` for seeds `0..256` at 128 steps each.
///
/// # Panics
///
/// If a generated plan fails to serialize, which would itself be a defect in
/// the plan types.
#[must_use]
pub fn op_stream_digest(profile: &ConditionProfile) -> u64 {
    let mut acc: Vec<u8> = Vec::new();
    for seed in 0..256_u64 {
        let plan = generate_plan(seed, profile, 128);
        acc.extend_from_slice(
            serde_json::to_string(&plan.steps)
                .expect("plan steps serialize")
                .as_bytes(),
        );
        acc.push(b'\n');
    }
    fnv1a64(&acc)
}

/// Op-stream digest of the profile the **production-code DST tier** runs
/// (`advance_weight = 8`, `escape_weight = 3`), captured at trunk `4537c51e`.
///
/// Pinned alongside [`DEFAULT_PROFILE_OP_STREAM_DIGEST`] because that tier —
/// not the bare default — is what CI actually executes, so it is the stream a
/// regression would silently perturb.
///
/// Re-pinned by bn-1sbjf (deliberate, user-approved campaign reset): the
/// cleanup phase of [`CRASHABLE_BY_PHASE`] gained two sites, so the
/// cleanup-phase `FaultSpec::Failpoint` names reshuffle. Ops, phases and
/// `git_time`s are byte-identical to the previous pin (verified by diffing
/// the 3 x 256 x 128 step streams with fault names masked).
/// Re-pinned by bn-36chi (deliberate campaign reset, batched with the SG1
/// soak re-pin): the cleanup phase of [`CRASHABLE_BY_PHASE`] gained
/// `FP_SNAPSHOT_AFTER_CLEAN`, `FP_CLEANUP_FALLBACK_AFTER_CHECKOUT` and
/// `FP_CLEANUP_REPLAY_BEFORE_APPLY`, so cleanup-phase fault names reshuffle.
/// Ops, phases and `git_time`s are byte-identical to the previous pin
/// (verified: FNV-1a over the 256 x 128 step streams with fault names masked
/// is unchanged for the default, production-tier, escape-heavy and soak
/// profiles).
/// Re-pinned by bn-1ldwy (batched with the SG1 soak re-pin): the tier now
/// runs `into_ws_pct = PRODUCTION_TIER_INTO_WS_PCT`, so some `Merge` steps
/// target `ws:sg1-attached`. Ops, faults and `git_time`s are otherwise
/// byte-identical (`into_ws_pct_changes_only_merge_targets`).
pub const PRODUCTION_TIER_OP_STREAM_DIGEST: u64 = 0x5dbd_fffb_8121_33f8;

/// Op-stream digest with BOTH pre-bn-22jy gated knobs turned up
/// (`advance_weight = 8`, `escape_weight = 8`), captured at trunk `4537c51e`.
/// Guards the soak-shaped corner of the knob space as well as CI's.
///
/// Re-pinned by bn-1sbjf (deliberate, user-approved campaign reset): the
/// cleanup phase of [`CRASHABLE_BY_PHASE`] gained two sites, so the
/// cleanup-phase `FaultSpec::Failpoint` names reshuffle. Ops, phases and
/// `git_time`s are byte-identical to the previous pin (verified by diffing
/// the 3 x 256 x 128 step streams with fault names masked).
/// Re-pinned by bn-36chi (deliberate campaign reset, batched with the SG1
/// soak re-pin): three cleanup-phase sites appended; fault-name-masked
/// streams unchanged (see [`DEFAULT_PROFILE_OP_STREAM_DIGEST`]).
pub const ESCAPE_HEAVY_OP_STREAM_DIGEST: u64 = 0x5e93_2bb6_6929_3ce4;

/// The digest [`default_profile_op_stream_digest`] produced at trunk
/// `4537c51e` — the last commit **before** bn-22jy added the
/// `CorruptWorktreeStatMasked` op and the `corrupt_weight` knob.
///
/// Pinned so that any future change to the generator which perturbs the
/// DEFAULT profile's op stream fails loudly instead of silently invalidating
/// the bn-2yzz in-proc soak campaign (whose accrued evidence is only valid for
/// the seed→plan stream it actually ran). Gated ops must stay gated.
///
/// If you are here because this test went red: you changed the default op
/// stream. That is allowed only as a deliberate campaign reset — not as a side
/// effect of adding an opt-in op.
///
/// Re-pinned by bn-1sbjf (deliberate, user-approved campaign reset): the
/// cleanup phase of [`CRASHABLE_BY_PHASE`] gained two sites, so the
/// cleanup-phase `FaultSpec::Failpoint` names reshuffle. Ops, phases and
/// `git_time`s are byte-identical to the previous pin (verified by diffing
/// the 3 x 256 x 128 step streams with fault names masked).
/// Re-pinned by bn-36chi (deliberate campaign reset, batched with the SG1
/// soak re-pin): the cleanup phase of [`CRASHABLE_BY_PHASE`] gained
/// `FP_SNAPSHOT_AFTER_CLEAN`, `FP_CLEANUP_FALLBACK_AFTER_CHECKOUT` and
/// `FP_CLEANUP_REPLAY_BEFORE_APPLY`, so cleanup-phase fault names reshuffle.
/// Ops, phases and `git_time`s are byte-identical to the previous pin
/// (verified: FNV-1a over the 256 x 128 step streams with fault names masked
/// is unchanged for the default, production-tier, escape-heavy and soak
/// profiles).
pub const DEFAULT_PROFILE_OP_STREAM_DIGEST: u64 = 0x1157_72df_91f0_8621;

/// Op-stream digest of [`ConditionProfile::sg1_soak`] — the in-proc SG1 soak
/// (the v1.0 release gate) — introduced by bn-1h9ue (dirty-trunk soak,
/// user-approved campaign reset). Changing it re-pins the soak.
///
/// Re-pinned by bn-36chi (deliberate campaign reset, batched with the SG1
/// soak re-pin): the cleanup phase of [`CRASHABLE_BY_PHASE`] gained
/// `FP_SNAPSHOT_AFTER_CLEAN`, `FP_CLEANUP_FALLBACK_AFTER_CHECKOUT` and
/// `FP_CLEANUP_REPLAY_BEFORE_APPLY`, so cleanup-phase fault names reshuffle.
/// Ops, phases and `git_time`s are byte-identical to the previous pin
/// (verified: FNV-1a over the 256 x 128 step streams with fault names masked
/// is unchanged for the default, production-tier, escape-heavy and soak
/// profiles).
/// Re-pinned by bn-1ldwy (deliberate campaign reset): the soak profile sets
/// `into_ws_pct = SG1_SOAK_INTO_WS_PCT`, so one merge in five targets
/// `ws:sg1-attached`. Ops, faults and `git_time`s are otherwise byte-identical
/// (`into_ws_pct_changes_only_merge_targets`).
pub const SG1_SOAK_PROFILE_OP_STREAM_DIGEST: u64 = 0xf790_4792_871e_87c1;

#[cfg(test)]
mod bn_1h9ue_tests {
    use super::{
        ConditionProfile, DEFAULT_PROFILE_OP_STREAM_DIGEST, DIRTY_TRUNK_CRASH_SITES, EditKind,
        FaultSpec, Op, SG1_SOAK_PROFILE_OP_STREAM_DIGEST, generate_plan, op_stream_digest,
    };
    use std::collections::BTreeSet;

    /// The soak profile's stream is pinned (a change is a campaign reset).
    #[test]
    fn sg1_soak_profile_op_stream_digest_is_pinned() {
        assert_eq!(
            op_stream_digest(&ConditionProfile::sg1_soak()),
            SG1_SOAK_PROFILE_OP_STREAM_DIGEST,
            "the in-proc SG1 soak profile's seed->plan op stream changed; re-pin ONLY as a \
             deliberate, approved campaign reset"
        );
    }

    /// `trunk_weight = 0` is byte-identical to the default (the knob is
    /// gated), and `> 0` really changes the stream.
    #[test]
    fn trunk_weight_is_gated() {
        assert_eq!(
            op_stream_digest(&ConditionProfile::default().with_trunk_weight(0)),
            DEFAULT_PROFILE_OP_STREAM_DIGEST
        );
        assert_ne!(
            op_stream_digest(&ConditionProfile::sg1_soak()),
            DEFAULT_PROFILE_OP_STREAM_DIGEST
        );
    }

    /// The soak profile emits every rich edit kind on trunk and on
    /// workspaces, dirty-trunk writes are common, and faulted merges land in
    /// every target-update window.
    #[test]
    fn sg1_soak_emits_rich_trunk_and_workspace_edits_and_target_update_faults() {
        let profile = ConditionProfile::sg1_soak();
        let mut trunk_kinds = BTreeSet::new();
        let mut ws_kinds = BTreeSet::new();
        let mut fps = BTreeSet::new();
        let (mut steps, mut dirty) = (0usize, 0usize);
        for seed in 0..200_u64 {
            let plan = generate_plan(seed, &profile, 64);
            for step in &plan.steps {
                steps += 1;
                match &step.op {
                    Op::DirtyTrunkWrite { files } => {
                        dirty += 1;
                        trunk_kinds.extend(files.iter().map(|f| format!("{:?}", f.kind)));
                    }
                    Op::EditFiles { files, .. } => {
                        ws_kinds.extend(files.iter().map(|f| format!("{:?}", f.kind)));
                        assert!(
                            files.iter().all(|f| f.kind != EditKind::Delete),
                            "workspaces never emit Delete"
                        );
                    }
                    Op::OutOfMawCommit { .. }
                    | Op::Gc { .. }
                    | Op::CorruptWorktreeStatMasked { .. } => {
                        panic!(
                            "the soak profile must not emit escape/corruption ops: {:?}",
                            step.op
                        )
                    }
                    _ => {}
                }
                if let (Op::Merge { .. }, FaultSpec::Failpoint { name, .. }) =
                    (&step.op, &step.fault)
                {
                    fps.insert(name.clone());
                }
            }
        }
        for k in ["Write", "ExecFlip", "Delete", "Symlink", "Dir"] {
            assert!(
                trunk_kinds.contains(k),
                "trunk kinds {trunk_kinds:?} lack {k}"
            );
        }
        for k in ["Write", "ExecFlip", "Symlink", "Dir"] {
            assert!(ws_kinds.contains(k), "ws kinds {ws_kinds:?} lack {k}");
        }
        for fp in DIRTY_TRUNK_CRASH_SITES {
            assert!(fps.contains(*fp), "no merge crashed at {fp}: {fps:?}");
        }
        assert!(
            dirty * 10 > steps,
            "dirty-trunk writes too rare: {dirty}/{steps}"
        );
    }
}

#[cfg(test)]
mod bn_22jy_tests {
    use super::{
        BN_154G_REGRESSION_SEED, BN_154G_VICTIM_PATH, ConditionProfile,
        DEFAULT_PROFILE_OP_STREAM_DIGEST, ESCAPE_HEAVY_OP_STREAM_DIGEST, Op,
        PRODUCTION_TIER_OP_STREAM_DIGEST, Target, bn_154g_regression_plan,
        default_profile_op_stream_digest, generate_plan, op_stream_digest,
    };

    /// **The byte-identical proof.** The DEFAULT profile's op stream is
    /// unchanged by bn-22jy (and by every future gated op).
    ///
    /// This hashes `plan.steps` — the ops, faults and `git_time`s — across
    /// 256 seeds x 128 steps, deliberately EXCLUDING `plan.profile`: adding a
    /// `#[serde(default)]` weight field does change the profile's JSON (that is
    /// unavoidable and harmless, since the corpus loader defaults it), but it
    /// must not move a single op. The constant was captured at trunk 4537c51e,
    /// before the `CorruptWorktreeStatMasked` op existed.
    #[test]
    fn default_profile_op_stream_digest_is_pinned() {
        assert_eq!(
            default_profile_op_stream_digest(),
            DEFAULT_PROFILE_OP_STREAM_DIGEST,
            "the DEFAULT profile's seed->plan op stream changed. The bn-2yzz \
             in-proc soak campaign's accrued evidence is only valid for the \
             stream it actually ran, so a new op MUST be gated behind a \
             weight that defaults to 0 (see with_corrupt_weight / \
             with_escape_weight / with_advance_weight). Re-pin this constant \
             ONLY as a deliberate campaign reset."
        );
    }

    /// The same pin for the two profiles that actually run in CI and in soak
    /// campaigns. `corrupt_weight` defaults to 0, so turning the OTHER gated
    /// knobs up must still reproduce the pre-bn-22jy stream exactly.
    #[test]
    fn gated_profiles_op_stream_digests_are_pinned() {
        let prod = ConditionProfile::default()
            .with_advance_weight(8)
            .with_escape_weight(3)
            .with_into_ws_pct(super::PRODUCTION_TIER_INTO_WS_PCT);
        assert_eq!(
            op_stream_digest(&prod),
            PRODUCTION_TIER_OP_STREAM_DIGEST,
            "the production-code DST tier's seed->plan op stream changed"
        );
        let heavy = ConditionProfile::default()
            .with_advance_weight(8)
            .with_escape_weight(8);
        assert_eq!(
            op_stream_digest(&heavy),
            ESCAPE_HEAVY_OP_STREAM_DIGEST,
            "the escape-heavy profile's seed->plan op stream changed"
        );
        // ...and the new knob is not a no-op: turning it on MUST change the
        // stream, or the primitive is never generated and every other
        // assertion here is vacuous.
        assert_ne!(
            op_stream_digest(&prod.with_corrupt_weight(10)),
            PRODUCTION_TIER_OP_STREAM_DIGEST,
            "corrupt_weight > 0 did not change the op stream"
        );
    }

    /// The corruption op is invisible at `corrupt_weight = 0` — including under
    /// profiles that turn every OTHER gated op on, which is the combination a
    /// soak driver actually uses.
    #[test]
    fn default_profile_never_emits_corruption_op() {
        let profiles = [
            ConditionProfile::default(),
            ConditionProfile::default()
                .with_advance_weight(8)
                .with_escape_weight(8),
            ConditionProfile::new(8, 1.0, 1.0, 1.0),
        ];
        for profile in &profiles {
            assert_eq!(
                profile.corrupt_weight, 0,
                "default corrupt_weight must be 0"
            );
            for seed in 0..200_u64 {
                for step in generate_plan(seed, profile, 128).steps {
                    assert!(
                        !matches!(step.op, Op::CorruptWorktreeStatMasked { .. }),
                        "a corrupt_weight=0 profile emitted the corruption op at seed {seed}"
                    );
                }
            }
        }
    }

    /// Enabling `corrupt_weight` surfaces the op, keeps every plan model-valid,
    /// and only ever targets a workspace the model believes is status-clean.
    #[test]
    fn corrupt_weight_emits_valid_corruption_ops() {
        let profile = ConditionProfile::default()
            .with_advance_weight(8)
            .with_escape_weight(3)
            .with_corrupt_weight(8);
        let mut saw = 0_u32;
        let mut saw_hinted = false;
        for seed in 0..200_u64 {
            let plan = generate_plan(seed, &profile, 128);
            super::tests::validate_plan_against_model(&plan, seed);
            for step in &plan.steps {
                if let Op::CorruptWorktreeStatMasked { path, .. } = &step.op {
                    saw += 1;
                    saw_hinted |= path.is_some();
                }
            }
        }
        assert!(
            saw > 0,
            "no CorruptWorktreeStatMasked op emitted across 0..200"
        );
        assert!(
            saw_hinted,
            "the generator never produced a victim-path hint, so the abstract \
             model's committed-path tracking is dead code"
        );
    }

    /// Corruption-enabled plans stay byte-identical per `(seed, profile)`.
    #[test]
    fn corrupt_plan_is_byte_identical_for_same_seed() {
        let profile = ConditionProfile::default().with_corrupt_weight(8);
        for seed in [0_u64, 1, 42, 99, u64::MAX] {
            let a = generate_plan(seed, &profile, 96);
            let b = generate_plan(seed, &profile, 96);
            assert_eq!(
                a.canonical_json().expect("ser a"),
                b.canonical_json().expect("ser b"),
                "corrupt-profile seed {seed} replay diverged",
            );
        }
    }

    /// The bn-154g regression plan has the load-bearing shape: a stale, clean
    /// victim workspace, poisoned, then synced.
    #[test]
    fn bn_154g_regression_plan_has_expected_shape() {
        let plan = bn_154g_regression_plan();
        assert_eq!(plan.seed, BN_154G_REGRESSION_SEED);
        let ops: Vec<&Op> = plan.steps.iter().map(|s| &s.op).collect();
        // A merge the victim does not take part in — that is what makes it stale.
        let merge_idx = ops
            .iter()
            .position(|o| {
                matches!(
                    o,
                    Op::Merge {
                        into: Target::Default,
                        ..
                    }
                )
            })
            .expect("plan must contain the epoch-bumping merge");
        let corrupt_idx = ops
            .iter()
            .position(|o| {
                matches!(
                    o,
                    Op::CorruptWorktreeStatMasked { ws, path: Some(p), .. }
                        if ws.0 == "ws-victim" && p == BN_154G_VICTIM_PATH
                )
            })
            .expect("plan must poison ws-victim's tracked base.txt");
        let sync_idx = ops
            .iter()
            .position(|o| matches!(o, Op::Sync { ws } if ws.0 == "ws-victim"))
            .expect("plan must sync ws-victim");
        assert!(
            corrupt_idx < merge_idx && merge_idx < sync_idx,
            "order must be corrupt (masked) -> merge (epoch bump, auto-rebase \
             overwrites) -> sync (front door): {corrupt_idx} / {merge_idx} / {sync_idx}"
        );
        assert!(
            ops.iter().any(|o| matches!(
                o,
                Op::Merge { srcs, .. } if srcs.iter().all(|s| s.0 != "ws-victim")
            )),
            "the victim must NOT be a merge source, or it would not go stale"
        );
        super::tests::validate_plan_against_model(&plan, plan.seed);
    }
}

#[cfg(test)]
mod bn_1jfui_tests {
    use super::{
        ConditionProfile, DIRTY_TRUNK_CRASH_SITES, FaultSpec, Op, PRODUCTION_TIER_OP_STREAM_DIGEST,
        generate_plan, op_stream_digest,
    };

    fn prod() -> ConditionProfile {
        ConditionProfile::default()
            .with_advance_weight(8)
            .with_escape_weight(3)
            .with_into_ws_pct(super::PRODUCTION_TIER_INTO_WS_PCT)
    }

    /// The knob never moves an op or a `git_time`: only `Merge` faults differ,
    /// and only on merges planned after a dirty-trunk write.
    #[test]
    fn dirty_trunk_crash_pct_changes_only_merge_faults() {
        for seed in 0..128_u64 {
            let base = generate_plan(seed, &prod(), 64);
            let biased = generate_plan(seed, &prod().with_dirty_trunk_crash_pct(100), 64);
            assert_eq!(base.steps.len(), biased.steps.len());
            let mut dirty = false;
            for (a, b) in base.steps.iter().zip(&biased.steps) {
                assert_eq!(a.op, b.op, "seed {seed} step {}: op moved", a.index);
                assert_eq!(a.git_time, b.git_time, "seed {seed} step {}", a.index);
                if a.fault != b.fault {
                    assert!(
                        dirty && matches!(a.op, Op::Merge { .. }),
                        "seed {seed} step {}: only a dirty-trunk merge may change fault",
                        a.index
                    );
                }
                if matches!(a.op, Op::DirtyTrunkWrite { .. }) {
                    dirty = true;
                }
            }
        }
    }

    /// Non-vacuity: at 100% every dirty-trunk merge carries a window fault,
    /// and across seeds every window site is drawn.
    #[test]
    fn dirty_trunk_crash_pct_targets_the_target_update_window() {
        let profile = prod().with_dirty_trunk_crash_pct(100);
        let mut seen = std::collections::BTreeSet::new();
        let mut biased_merges = 0;
        for seed in 0..128_u64 {
            let mut dirty = false;
            for step in generate_plan(seed, &profile, 64).steps {
                if dirty && matches!(step.op, Op::Merge { .. }) {
                    match &step.fault {
                        FaultSpec::Failpoint { name, phase } => {
                            assert_eq!(phase, "cleanup");
                            assert!(DIRTY_TRUNK_CRASH_SITES.contains(&name.as_str()));
                            seen.insert(name.clone());
                            biased_merges += 1;
                        }
                        FaultSpec::None => panic!("seed {seed}: unfaulted dirty-trunk merge"),
                    }
                }
                if matches!(step.op, Op::DirtyTrunkWrite { .. }) {
                    dirty = true;
                }
            }
        }
        assert!(biased_merges > 0, "no dirty-trunk merge in 128 seeds");
        for site in DIRTY_TRUNK_CRASH_SITES {
            assert!(seen.contains(*site), "{site} never drawn");
        }
    }

    /// Default 0: the pinned production-tier stream is untouched.
    #[test]
    fn dirty_trunk_crash_pct_defaults_to_zero() {
        assert_eq!(ConditionProfile::default().dirty_trunk_crash_pct, 0);
        assert_eq!(op_stream_digest(&prod()), PRODUCTION_TIER_OP_STREAM_DIGEST);
        assert_eq!(
            op_stream_digest(&prod().with_dirty_trunk_crash_pct(0)),
            PRODUCTION_TIER_OP_STREAM_DIGEST
        );
    }
}

#[cfg(test)]
mod bn_1ldwy_tests {
    use super::{
        ConditionProfile, DEFAULT_PROFILE_OP_STREAM_DIGEST, INTO_WS_TARGET, Op, Target,
        generate_plan, op_stream_digest,
    };

    /// `into_ws_pct` never moves an op, fault or clock: only `Merge` targets
    /// change, and only to the attached workspace.
    #[test]
    fn into_ws_pct_changes_only_merge_targets() {
        let base_profile = ConditionProfile::sg1_soak().with_into_ws_pct(0);
        let mut redirected = 0;
        let mut merges = 0;
        for seed in 0..128_u64 {
            let base = generate_plan(seed, &base_profile, 64);
            let into = generate_plan(seed, &ConditionProfile::sg1_soak(), 64);
            assert_eq!(base.steps.len(), into.steps.len());
            for (a, b) in base.steps.iter().zip(&into.steps) {
                assert_eq!(a.fault, b.fault, "seed {seed} step {}", a.index);
                assert_eq!(a.git_time, b.git_time, "seed {seed} step {}", a.index);
                match (&a.op, &b.op) {
                    (
                        Op::Merge {
                            srcs: sa,
                            into: ia,
                            destroy: da,
                        },
                        Op::Merge {
                            srcs: sb,
                            into: ib,
                            destroy: db,
                        },
                    ) => {
                        assert_eq!((sa, da), (sb, db), "seed {seed} step {}", a.index);
                        assert_eq!(ia, &Target::Default);
                        merges += 1;
                        if ib != ia {
                            assert_eq!(ib, &Target::Workspace(INTO_WS_TARGET.to_owned()));
                            redirected += 1;
                        }
                    }
                    (x, y) => assert_eq!(x, y, "seed {seed} step {}: op moved", a.index),
                }
            }
        }
        // ~20% of merges, comfortably non-vacuous and not all of them.
        assert!(
            redirected * 10 > merges && redirected * 3 < merges,
            "{redirected} of {merges} merges redirected"
        );
    }

    /// Default 0: the default profile's pinned stream is untouched.
    #[test]
    fn into_ws_pct_defaults_to_zero() {
        assert_eq!(ConditionProfile::default().into_ws_pct, 0);
        assert_eq!(
            op_stream_digest(&ConditionProfile::default().with_into_ws_pct(0)),
            DEFAULT_PROFILE_OP_STREAM_DIGEST
        );
    }
}
