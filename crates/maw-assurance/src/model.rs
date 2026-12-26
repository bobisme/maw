//! Stateright model of maw's multi-process protocol (bn-3ppf).
//!
//! This replaces the original single-actor merge phase machine (which had
//! drifted from the real code: it moved the epoch and branch refs in two
//! steps, never made a workspace dirty, and hard-coded ancestry). The model
//! now tracks *content*, not opaque OIDs, so the data-loss classes that have
//! actually shipped (bn-rah2, bn-p3m9, bn-mq3b, bn-29z8, bn-38vw) are
//! expressible and each has a mutation test proving the checker catches it.
//!
//! # Abstraction
//!
//! * **Content.** A repo has [`NPATHS`] paths. A [`Tree`] maps each path to a
//!   *set of atoms* (a `u16` bitmask). An atom is one unit of work (a hunk);
//!   agents only ever *add* atoms, so any atom that disappears from a live
//!   tree was dropped by maw. A 3-way merge is the set analogue of diff3:
//!   `ours ∪ (theirs − base) − (base − theirs)` per path ([`merge3`]) — a
//!   `theirs` that lacks a base atom *deletes* it, exactly how a stale
//!   worktree committed on top of a newer HEAD silently reverts epoch hunks.
//! * **Commits** live in an append-only table (index = OID, parents always
//!   have smaller indices, so the table is topologically ordered). Each commit
//!   carries its ancestor bitset, so ancestry / merge-base are exact.
//! * **Refs:** `refs/manifold/epoch/current` ([`State::epoch`]), the target
//!   branch ([`State::branch`]), per-workspace `HEAD`, per-workspace epoch ref
//!   `refs/manifold/epoch/ws/<name>` ([`Workspace::base`]) and pinned
//!   recovery refs ([`State::recovery`]).
//! * **Journals:** `merge-state.json` ([`MergeJournal`], maw-core
//!   `MergeStateFile`) and `commit-state.json` ([`CommitJournal`],
//!   `src/merge/commit.rs` `CommitStateFile`). Crash recovery dispatches on
//!   the journal phase through the REAL production function
//!   [`maw_core::merge_state::recovery_outcome_for_phase`].
//! * **Locks:** the repo epoch flock (`crates/maw-cli/src/epoch_lock.rs`,
//!   blocking with poll) and the per-workspace rebase flock
//!   (`workspace/sync/lock.rs`, try-lock only). A crash releases every lock
//!   (kernel flock semantics).
//!
//! # Actors
//!
//! Every maw process is an explicit program counter ([`Pc`]) whose steps are
//! interleaved with every other process and with agent actions:
//!
//! * `ws merge` ([`ProcSpec::Merge`]) — epoch lock, judge the source against
//!   the epoch to build on (`plan_absorb`, `judge_sources`: ws try-lock, refuse
//!   uncommitted work in a source that is behind), FF-absorb
//!   (`write_epoch_current`), bring the source up to date (`update_sources`),
//!   PREPARE → BUILD → VALIDATE → COMMIT (phase
//!   write carrying the bn-38vw `epoch_after` in the SAME atomic journal
//!   write (bn-3w2b), commit-state write, ONE atomic 2-ref
//!   CAS via `update_refs_atomic`, or the branch-only `write_ref_cas` path for
//!   `--into <change>`), CLEANUP. It writes to no other workspace (bn-1gy5s):
//!   how those stand is only computed, which has no effect on this state.
//! * `ws sync` ([`ProcSpec::Sync`]) — epoch lock, then ws try-lock, refuse
//!   dirty, then the update.
//! * `ws destroy` ([`ProcSpec::Destroy`]) — epoch lock, status, refuse or
//!   (with `--force`) capture a recovery snapshot, then remove.
//! * `maw merge promote` ([`ProcSpec::QuarantinePromote`]) — epoch lock,
//!   then ONE atomic 2-ref CAS of epoch + branch from the quarantine's
//!   `epoch_before` to its candidate (bn-3w2b); the pre-fix shape (no lock,
//!   two separate CASes) is [`Mutation::QuarantinePromoteUnlockedSplitCas`].
//! * `auto_sync_if_stale` ([`ProcSpec::AutoSync`]) — without commits of its
//!   own: NO epoch lock; ws try-lock only around the decision, released before
//!   the checkout, with the bn-29z8 HEAD CAS + ancestor refusal before the
//!   checkout. With commits: try-lock the epoch, then the workspace, and the
//!   update (bn-1gy5s).
//! * The update of a workspace that these three share (`move_to_replay`,
//!   [`Pc::UFiles`] → [`Pc::UHead`] → [`Pc::URef`]) — re-check HEAD and the
//!   dirty set, write the files, HEAD CAS, epoch ref. A crash or an agent can
//!   come between any two.
//! * Agents (unlocked, always interleavable subject to [`AgentPolicy`]): edit a
//!   file in a workspace, commit in a workspace, commit directly on the target
//!   branch (the FF-absorb trigger).
//! * Crash: any running process may be killed (bounded budget); a crashed
//!   merge is followed by the next invocation's recovery.
//!
//! # Properties
//!
//! See [`ProtocolModel::properties`]. The headline safety properties are
//! [`P_NO_LOST_WORK`] (G1 + G4: every atom ever created stays in a live tip,
//! a live worktree or a recovery ref), [`P_NO_SILENT_REVERT`] (no commit ever
//! drops an atom its parent had), [`P_WS_COHERENT`] (a quiescent workspace's
//! epoch ref is an ancestor of its HEAD and its worktree contains HEAD's
//! content — the precursor of the bn-p3m9/bn-mq3b revert),
//! [`P_OTHERS_ALONE`] (no process writes to a workspace that is not its own,
//! bn-1gy5s), and [`P_NO_DEADLOCK`] (the lock wait-for graph is acyclic).
//!
//! # Fidelity notes (what is abstracted away)
//!
//! * The default (target) workspace's worktree is not modelled; it is assumed
//!   clean and equal to the branch. Trunk commits advance the branch directly.
//!   The one thing tracked about it is the checkout a committed merge still
//!   owes it (ghost [`State::target_stale`], property [`P_TARGET_CHECKED_OUT`],
//!   bn-1fcox).
//! * Crash recovery ([`Action::Recover`]) stands for every entry point that
//!   runs it — `maw ws merge --recover` / `--abort` and the automatic
//!   recovery at the start of the next `maw ws merge` — all under the epoch
//!   lock. It is enabled whenever the lock is free, so the checker explores
//!   it before, between and after every other actor's steps.
//! * A crashed merge is recovered by the *next* invocation, modelled by
//!   [`Action::Recover`].
//! * Multi-commit replay is collapsed into a single cherry-pick of the
//!   `merge-base(base, HEAD)..HEAD` range ([`rebase_onto`]).
//! * Status/dirty checks immediately followed by a checkout are modelled as
//!   one atomic step (the real code runs the bn-154g hash detector directly
//!   before the checkout). So is the fast-forward of a workspace without
//!   commits (`checkout_detach`: files and HEAD). The judgement → update
//!   window is NOT atomic in the real code and is not atomic here.
//! * Content conflicts do not exist in the set semantics; maw's
//!   conflict-as-data path commits markers and never drops content, so
//!   ignoring it is sound for the loss properties.

#![allow(
    clippy::missing_docs_in_private_items,
    clippy::module_name_repetitions,
    clippy::must_use_candidate,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::struct_excessive_bools,
    clippy::match_same_arms,
    clippy::fn_params_excessive_bools,
    // Model code: `s`/`p`/`w`/`i` are the conventional state/proc/workspace
    // names; property fns must be plain `fn` pointers for Stateright.
    clippy::many_single_char_names,
    clippy::missing_const_for_fn
)]

use maw_core::merge_state::{
    CasObservation, JournalRecovery, MergePhase, classify_cas_landing, decide_journal_recovery,
};
use stateright::{Model, Property};

// ---------------------------------------------------------------------------
// Content primitives
// ---------------------------------------------------------------------------

/// Number of paths in the modelled repository.
pub const NPATHS: usize = 2;

/// A tree: per path, the set of atoms (bitmask) present in that file.
pub type Tree = [u16; NPATHS];

/// Commit id: index into [`State::commits`].
pub type Oid = u8;

/// Process id: index into [`State::procs`].
pub type Pid = u8;

/// Maximum number of commits (ancestor sets are `u64` bitmasks).
const MAX_COMMITS: usize = 64;

/// Per-path 3-way set merge: `ours ∪ (theirs − base) − (base − theirs)`.
///
/// This is diff3 on atom sets: whatever `theirs` added relative to `base` is
/// added, whatever `theirs` removed relative to `base` is removed.
pub fn merge3(base: &Tree, ours: &Tree, theirs: &Tree) -> Tree {
    let mut out = [0u16; NPATHS];
    for p in 0..NPATHS {
        let added = theirs[p] & !base[p];
        let removed = base[p] & !theirs[p];
        out[p] = (ours[p] | added) & !removed;
    }
    out
}

/// Bitmask of paths whose content differs between `a` and `b`.
pub fn diff_paths(a: &Tree, b: &Tree) -> u8 {
    let mut m = 0u8;
    for p in 0..NPATHS {
        if a[p] != b[p] {
            m |= 1 << p;
        }
    }
    m
}

/// `a ⊆ b` per path.
pub fn tree_subset(a: &Tree, b: &Tree) -> bool {
    (0..NPATHS).all(|p| a[p] & !b[p] == 0)
}

/// All atoms in a tree regardless of path.
pub fn tree_atoms(t: &Tree) -> u16 {
    t.iter().fold(0, |acc, x| acc | x)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// A commit object.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Commit {
    /// The commit's tree.
    pub tree: Tree,
    /// Up to two parents.
    pub parents: [Option<Oid>; 2],
    /// Ancestor bitset, including the commit itself.
    pub ancestors: u64,
}

/// One agent workspace (a git worktree under `.maw/workspaces/<name>`).
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Workspace {
    /// Whether the workspace still exists on disk.
    pub exists: bool,
    /// Worktree `HEAD`.
    pub head: Oid,
    /// Per-workspace epoch ref (`refs/manifold/epoch/ws/<name>`): the base
    /// every merge/destroy diff of this workspace is computed against.
    pub base: Oid,
    /// Working-tree content (committed + uncommitted).
    pub wt: Tree,
}

/// Phase recorded in `merge-state.json`.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum JPhase {
    Prepare,
    Build,
    Validate,
    Commit,
    Cleanup,
}

impl JPhase {
    /// The production enum this phase mirrors.
    pub const fn to_core(self) -> MergePhase {
        match self {
            Self::Prepare => MergePhase::Prepare,
            Self::Build => MergePhase::Build,
            Self::Validate => MergePhase::Validate,
            Self::Commit => MergePhase::Commit,
            Self::Cleanup => MergePhase::Cleanup,
        }
    }
}

/// `merge-state.json` (maw-core `MergeStateFile`).
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct MergeJournal {
    pub phase: JPhase,
    pub epoch_before: Oid,
    pub branch_before: Oid,
    /// `epoch_candidate`, written in BUILD.
    pub candidate: Option<Oid>,
    /// `epoch_after`, written in COMMIT (bn-38vw: before the CAS).
    pub epoch_after: Option<Oid>,
    /// `--into <change>`: branch-only commit, epoch untouched.
    pub into_branch_only: bool,
}

/// `commit-state.json` (`src/merge/commit.rs` `CommitStateFile`).
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct CommitJournal {
    pub committed: bool,
    pub candidate: Oid,
}

/// Program counter of a process. Merge, sync, destroy and auto-sync steps
/// share one enum so the state stays a flat, hashable struct.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Pc {
    /// Not yet started (blocked on its first lock, if it takes one).
    Start,
    /// Finished (success, refusal, or abort).
    Done,
    /// Killed; locks released, in-memory state lost.
    Crashed,

    // --- the update of a workspace (`move_to_replay`) -----------------------
    /// Re-check HEAD and the fresh dirty set (bn-302v), then write the files.
    /// Without commits to replay HEAD moves in the same step.
    UFiles,
    /// `set_head_detached_cas(judged HEAD -> replayed tip)`.
    UHead,
    /// Write the per-workspace epoch ref (bn-302v: LAST), then release the
    /// workspace lock.
    URef,

    // --- ws merge ---------------------------------------------------------
    /// `plan_absorb` + `judge_sources` (atomic: reads refs + worktree status,
    /// takes the lock of a source that is behind).
    MReconcile,
    /// `write_epoch_current(branch)` — plain write under the epoch lock.
    MWriteEpoch,
    /// PREPARE: write merge-state + freeze inputs.
    MPrepare,
    /// BUILD: candidate commit.
    MBuild,
    /// VALIDATE.
    MValidate,
    /// `enter_commit_phase`: phase = Commit AND `epoch_after` in one atomic
    /// journal write (bn-3w2b).
    MCommitPhase,
    /// MUTATION ONLY ([`Mutation::SplitCommitJournal`]): the pre-bn-3w2b
    /// separate `record_epoch_after` write (still before the CAS).
    MEpochAfter,
    /// Branch pre-flight + write commit-state.json (`Commit`).
    MCommitState,
    /// The ref CAS.
    MCas,
    /// MUTATION ONLY ([`Mutation::SplitCommitCas`]): second half of a split CAS.
    MCasBranch,
    /// commit-state.json (`Committed`).
    MCommitDone,
    /// MUTATION ONLY ([`Mutation::EpochAfterAfterCas`]).
    MLateEpochAfter,
    /// `advance_merge_state(Cleanup)`.
    MCleanup,
    /// CLEANUP: `update_default_workspace` — check the merge target's
    /// worktree out at the merged commit (the `FP_CLEANUP_BEFORE_DEFAULT_CHECKOUT`
    /// crash window sits between [`Pc::MCleanup`] and this step).
    MTargetCheckout,
    /// Remove merge-state, release the epoch lock.
    MFinish,

    // --- ws sync ------------------------------------------------------------
    /// MUTATION ONLY ([`Mutation::ReversedLockOrder`]): holding the ws lock,
    /// wait for the epoch lock.
    SEpochLock,
    /// Decide (holding epoch lock, takes ws lock).
    SDecide,

    // --- ws destroy ---------------------------------------------------------
    /// Status + refuse / capture.
    DStatus,
    /// Remove the worktree.
    DRemove,

    // --- auto_sync_if_stale -------------------------------------------------
    /// Try-lock, ahead/dirty checks, capture expected HEAD, release lock.
    AGate,
    /// `replay_before_command`: try-lock the epoch, then the workspace, and
    /// check everything again.
    AReplay,

    // --- doctor --repair --------------------------------------------------
    /// `classify_drift` + FF safety predicate, under the epoch lock (bn-32g8);
    /// records the classified epoch and branch OIDs.
    XClassify,
    /// `advance_epoch` CAS from the classified epoch to the classified branch
    /// (a no-op on mismatch). Under [`Mutation::DoctorRepairUnlocked`]: the
    /// pre-bn-32g8 plain `write_epoch_current(branch_reread)`.
    XWrite,

    // --- maw merge promote --------------------------------------------------
    /// Re-validate (always green here) + the ref CAS. Faithful: one atomic
    /// 2-ref CAS under the epoch lock. Mutation: the epoch CAS only.
    QCas,
    /// MUTATION ONLY ([`Mutation::QuarantinePromoteUnlockedSplitCas`]): the
    /// separate branch CAS.
    QCasBranch,
    /// Quarantine cleanup after a successful promote (the CLI pins the
    /// worktree, then calls `abandon_quarantine` with the proof — bn-jfj2).
    QCleanup,
}

/// Process runtime state (program counter + locals).
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Proc {
    pub pc: Pc,
    /// The epoch the workspace is brought up to: the one a merge builds on (the
    /// branch, if it absorbs) / the one sync & auto-sync read.
    pub target: Oid,
    /// The workspace's commits replayed onto `target`.
    pub tip: Oid,
    /// Global FF path set `epoch..branch` (merge only).
    pub ff_paths: u8,
    /// Frozen source worktree / base / head at PREPARE (merge only).
    pub frozen_wt: Tree,
    pub frozen_base: Oid,
    pub frozen_head: Oid,
    /// Epoch/branch before the COMMIT (merge only). Doctor: the epoch its
    /// classification judged (the CAS expected value).
    pub epoch_before: Oid,
    pub branch_before: Oid,
    /// Build candidate (merge only).
    pub candidate: Oid,
    /// The HEAD `tip` was computed from, captured under the ws lock.
    pub head_read: Oid,
}

impl Proc {
    fn new() -> Self {
        Self {
            pc: Pc::Start,
            target: 0,
            tip: 0,
            ff_paths: 0,
            frozen_wt: [0; NPATHS],
            frozen_base: 0,
            frozen_head: 0,
            epoch_before: 0,
            branch_before: 0,
            candidate: 0,
            head_read: 0,
        }
    }
}

/// Ghost events used by `sometimes` (non-vacuity) properties.
pub mod ev {
    pub const MERGE_COMMITTED: u16 = 1 << 0;
    pub const FF_ABSORBED: u16 = 1 << 1;
    pub const SOURCE_FF: u16 = 1 << 2;
    pub const SOURCE_REPLAYED: u16 = 1 << 3;
    pub const DIRTY_SOURCE_REFUSED: u16 = 1 << 4;
    pub const AUTO_REPLAYED: u16 = 1 << 5;
    pub const SYNCED: u16 = 1 << 6;
    pub const DESTROYED: u16 = 1 << 7;
    pub const AUTO_SYNCED: u16 = 1 << 8;
    pub const RECOVERED_POST_CAS: u16 = 1 << 9;
    pub const RECOVERED_PRE_CAS: u16 = 1 << 10;
    pub const AGENT_COMMIT: u16 = 1 << 11;
    pub const DESTROYED_DIRTY: u16 = 1 << 12;
    pub const DOCTOR_ADVANCED: u16 = 1 << 13;
    pub const QUARANTINE_PROMOTED: u16 = 1 << 14;
}

/// The full model state.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct State {
    pub commits: Vec<Commit>,
    pub epoch: Oid,
    pub branch: Oid,
    pub ws: Vec<Workspace>,
    /// Pinned recovery refs (sorted, deduplicated).
    pub recovery: Vec<Oid>,
    pub epoch_lock: Option<Pid>,
    pub ws_lock: Vec<Option<Pid>>,
    pub merge_state: Option<MergeJournal>,
    pub commit_state: Option<CommitJournal>,
    pub procs: Vec<Proc>,
    /// Ghost: every atom ever created.
    pub created: u16,
    pub next_atom: u8,
    pub edits_left: u8,
    pub commits_left: u8,
    pub trunk_left: u8,
    pub crashes_left: u8,
    /// Ghost: a crashed merge left a journal recovery could not clear.
    pub stuck: bool,
    /// Ghost (bn-1fcox): a `ws merge` CAS moved the target branch but the
    /// merge's CLEANUP has not yet checked the target worktree out at the
    /// merged commit. The worktree itself is not modelled (fidelity notes);
    /// this bit records the owed checkout.
    pub target_stale: bool,
    /// Ghost (bn-1gy5s): a process wrote to a workspace that is not its own.
    pub others_touched: bool,
    /// Ghost: bitset of [`ev`] events that happened.
    pub events: u16,
    /// Ghost: every value `refs/manifold/epoch/current` has ever held.
    pub epochs_seen: u64,
    /// A live quarantine workspace's candidate commit (`maw merge promote`
    /// configurations only). Its worktree keeps the candidate reachable until
    /// a successful promote abandons it.
    pub quarantine: Option<Oid>,
}

impl State {
    fn tree(&self, c: Oid) -> &Tree {
        &self.commits[c as usize].tree
    }

    fn is_ancestor_or_eq(&self, a: Oid, b: Oid) -> bool {
        self.commits[b as usize].ancestors & (1u64 << a) != 0
    }

    fn is_strict_ancestor(&self, a: Oid, b: Oid) -> bool {
        a != b && self.is_ancestor_or_eq(a, b)
    }

    /// A best common ancestor (max index in the common-ancestor set is never
    /// an ancestor of another common ancestor, since parents have smaller
    /// indices).
    fn merge_base(&self, a: Oid, b: Oid) -> Oid {
        let common = self.commits[a as usize].ancestors & self.commits[b as usize].ancestors;
        debug_assert!(common != 0, "all commits descend from the root");
        common.ilog2() as Oid
    }

    /// Create (or reuse an identical) commit.
    fn mk_commit(&mut self, tree: Tree, p1: Oid, p2: Option<Oid>) -> Oid {
        let p2 = p2.filter(|&x| x != p1);
        let parents = [Some(p1), p2];
        if let Some(i) = self
            .commits
            .iter()
            .position(|c| c.tree == tree && c.parents == parents)
        {
            return i as Oid;
        }
        let id = self.commits.len();
        assert!(id < MAX_COMMITS, "model commit table overflow");
        let mut anc = self.commits[p1 as usize].ancestors | (1u64 << id);
        if let Some(p) = p2 {
            anc |= self.commits[p as usize].ancestors;
        }
        self.commits.push(Commit {
            tree,
            parents,
            ancestors: anc,
        });
        id as Oid
    }

    /// Whether `epoch` has something workspace `w` does not have
    /// (`preview::is_behind`).
    fn is_behind(&self, w: usize, epoch: Oid) -> bool {
        !self.is_ancestor_or_eq(epoch, self.ws[w].base)
            && !self.is_ancestor_or_eq(epoch, self.ws[w].head)
    }

    /// `backend.status()` repairs an epoch ref that lags behind a HEAD which
    /// already has the epoch (bn-1qtj).
    fn heal_base(&mut self, w: usize) {
        if self.is_ancestor_or_eq(self.epoch, self.ws[w].head) {
            self.ws[w].base = self.epoch;
        }
    }

    fn dirty_mask(&self, w: usize) -> u8 {
        diff_paths(self.tree(self.ws[w].head), &self.ws[w].wt)
    }

    /// Guarded rebase: cherry-pick `merge_base(base, head)..head` onto `onto`.
    fn rebase_onto(&mut self, w: usize, onto: Oid) -> Oid {
        let head = self.ws[w].head;
        let fork = self.merge_base(self.ws[w].base, head);
        if self.is_ancestor_or_eq(head, onto) {
            return onto;
        }
        let tree = merge3(self.tree(fork), self.tree(onto), self.tree(head));
        self.mk_commit(tree, onto, None)
    }

    fn release_all(&mut self, pid: Pid) {
        if self.epoch_lock == Some(pid) {
            self.epoch_lock = None;
        }
        for l in &mut self.ws_lock {
            if *l == Some(pid) {
                *l = None;
            }
        }
    }

    fn release_ws(&mut self, w: usize, pid: Pid) {
        if self.ws_lock[w] == Some(pid) {
            self.ws_lock[w] = None;
        }
    }

    fn finish(&mut self, pid: Pid) {
        self.release_all(pid);
        self.procs[pid as usize].pc = Pc::Done;
    }

    fn ws_lock_free_for(&self, w: usize, pid: Pid) -> bool {
        self.ws_lock[w].is_none_or(|h| h == pid)
    }
}

/// `rebase_onto` as a free function (documentation anchor).
pub fn rebase_onto(state: &mut State, w: usize, onto: Oid) -> Oid {
    state.rebase_onto(w, onto)
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// A maw process in the configuration.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum ProcSpec {
    /// `maw ws merge <src>` (`into_branch_only` = `--into <change>`).
    Merge { src: u8, into_branch_only: bool },
    /// `maw ws sync <ws>`.
    Sync { ws: u8 },
    /// `maw ws destroy <ws> [--force]`.
    Destroy { ws: u8, force: bool },
    /// `auto_sync_if_stale(<ws>)` (runs before `maw exec <ws>`).
    AutoSync { ws: u8 },
    /// `maw doctor --repair` → `epoch_drift::auto_advance_if_safe`: take the
    /// epoch lock, classify FF-absorbable drift, CAS the epoch from the
    /// classified epoch to the classified branch tip (bn-32g8). The pre-fix
    /// shape (no lock, plain write) is [`Mutation::DoctorRepairUnlocked`].
    DoctorRepair,
    /// `maw merge promote <id>` of a quarantine created (at init) from a
    /// candidate built on the initial epoch. Faithful = bn-3w2b (epoch lock +
    /// one atomic epoch+branch CAS).
    QuarantinePromote,
}

/// Initial repository shape.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum InitShape {
    /// One empty root commit; epoch = branch = root; every workspace clean at
    /// the root.
    Fresh,
    /// Root `c0`, one epoch `c1` (adds atom 0 on path 0). Epoch = branch =
    /// `c1`. Workspace 0 is current (at `c1`); every other workspace is one
    /// epoch behind (at `c0`) — the "more than one epoch behind after the next
    /// trunk commit" shape behind bn-p3m9 / bn-mq3b.
    SiblingBehind,
}

/// When agents may act on a workspace.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct AgentPolicy {
    /// Agents may edit files while a maw process is mid-way through writing
    /// that workspace (between a decision and the write it guards).
    pub edit_anytime: bool,
    /// Agents may `git commit` while a maw process is mid-way through writing
    /// that workspace.
    pub commit_anytime: bool,
}

impl AgentPolicy {
    /// Agents never race a maw write to *their own* workspace (they may still
    /// act concurrently with every other step and every other workspace).
    pub const QUIESCENT: Self = Self {
        edit_anytime: false,
        commit_anytime: false,
    };
    /// Agents act at any time.
    pub const ANYTIME: Self = Self {
        edit_anytime: true,
        commit_anytime: true,
    };
}

/// Deliberate model breakages used to prove each property is non-vacuous.
/// Each mirrors a real historical bug or a protocol decision.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Mutation {
    /// Faithful model.
    None,
    /// Destroy `--force` removes the workspace without capturing a snapshot
    /// (G4).
    DestroyWithoutCapture,
    /// bn-mq3b regression: a workspace with uncommitted work is moved too, and
    /// keeps its dirty paths as they are.
    NoStaleDirtyGuard,
    /// bn-rah2 regression: a workspace with commits is raw-moved to the epoch
    /// instead of replayed.
    RawMoveInsteadOfReplay,
    /// bn-p3m9 regression: after an absorb, write only the global
    /// `epoch..branch` paths.
    GlobalFfPathsOnly,
    /// Pre-bn-1gy5s sibling auto-rebase: a merge moves every other clean
    /// workspace onto the new epoch.
    MergeRebasesOthers,
    /// Epoch ref and branch ref moved by two separate CAS steps (the model's
    /// old shape; real code uses one atomic 2-ref transaction).
    SplitCommitCas,
    /// Pre-bn-38vw: `epoch_after` journaled only AFTER the CAS.
    EpochAfterAfterCas,
    /// Lock-order violation: `ws sync` takes the ws lock (blocking) before
    /// the epoch lock, and merge waits (blocking) for its source's ws lock.
    ReversedLockOrder,
    /// Pre-bn-29z8: auto-sync without the HEAD CAS / ancestor refusal.
    AutoSyncNoHeadCas,
    /// `ws sync` without the dirty-worktree refusal.
    SyncIgnoresDirty,
    /// Pre-bn-32g8 `doctor --repair`: no epoch lock, re-read the branch after
    /// classification, plain (non-CAS) `write_epoch_current`.
    DoctorRepairUnlocked,
    /// Pre-bn-3w2b COMMIT journal: `advance_merge_state(Commit)` and
    /// `record_epoch_after` as two separate journal writes.
    SplitCommitJournal,
    /// Pre-bn-3w2b `maw merge promote`: no epoch lock, epoch CAS then a
    /// separate branch CAS.
    QuarantinePromoteUnlockedSplitCas,
    /// Pre-bn-302v order: the per-workspace epoch ref is written FIRST, then
    /// the files, then HEAD.
    UpdateRefFirst,
    /// Pre-bn-1gy5s rebase order: HEAD first, then the files.
    UpdateHeadFirst,
    /// Pre-bn-302v update: no re-check of HEAD and the dirty set, and an
    /// unconditional `set_head`.
    UpdateNoRecheck,
    /// Pre-bn-302v `doctor --repair`: advances the epoch even while an
    /// unfinished (crashed) `ws merge` journal exists.
    DoctorIgnoresMergeJournal,
    /// Pre-bn-302v `ws merge` FF-absorb: absorbs trunk commits into the epoch
    /// even while a crashed merge's COMMIT/CLEANUP journal exists.
    FfAbsorbIgnoresMergeJournal,
    /// Pre-bn-1fcox: `recover_from_merge_state` had no production caller;
    /// the only user-invocable recovery was `ws merge --abort`, which refuses
    /// a journal whose CAS landed — the journal is stuck.
    PostCasAbortOnly,
    /// Pre-bn-1fcox PREPARE `stale_completed` takeover: a landed journal is
    /// overwritten without running the rest of CLEANUP (the target worktree
    /// is never checked out at the merged commit).
    PostCasClearWithoutCleanup,
}

/// The protocol model.
#[derive(Clone, Debug)]
pub struct ProtocolModel {
    pub n_ws: u8,
    pub init: InitShape,
    pub procs: Vec<ProcSpec>,
    pub agent_edits: u8,
    pub agent_commits: u8,
    pub trunk_commits: u8,
    pub crashes: u8,
    /// VALIDATE may fail.
    pub validate_can_fail: bool,
    pub agents: AgentPolicy,
    pub mutation: Mutation,
    /// Also check Oracle B's strict journal shape ([`P_ORACLE_B_JOURNAL`]).
    pub strict_oracle_b: bool,
    /// Events that must be reachable (`sometimes` properties).
    pub expect: u16,
}

impl ProtocolModel {
    /// A small default configuration: 2 workspaces, fresh repo, no processes.
    pub const fn new(n_ws: u8) -> Self {
        Self {
            n_ws,
            init: InitShape::Fresh,
            procs: Vec::new(),
            agent_edits: 1,
            agent_commits: 1,
            trunk_commits: 0,
            crashes: 0,
            validate_can_fail: false,
            agents: AgentPolicy::QUIESCENT,
            mutation: Mutation::None,
            strict_oracle_b: false,
            expect: 0,
        }
    }

    fn initial_state(&self) -> State {
        let n = self.n_ws as usize;
        let root = Commit {
            tree: [0; NPATHS],
            parents: [None, None],
            ancestors: 1,
        };
        let mut s = State {
            commits: vec![root],
            epoch: 0,
            branch: 0,
            ws: vec![
                Workspace {
                    exists: true,
                    head: 0,
                    base: 0,
                    wt: [0; NPATHS],
                };
                n
            ],
            recovery: Vec::new(),
            epoch_lock: None,
            ws_lock: vec![None; n],
            merge_state: None,
            commit_state: None,
            procs: self.procs.iter().map(|_| Proc::new()).collect(),
            created: 0,
            next_atom: 0,
            edits_left: self.agent_edits,
            commits_left: self.agent_commits,
            trunk_left: self.trunk_commits,
            crashes_left: self.crashes,
            stuck: false,
            target_stale: false,
            others_touched: false,
            events: 0,
            epochs_seen: 0,
            quarantine: None,
        };
        if self.init == InitShape::SiblingBehind {
            let mut t = [0; NPATHS];
            t[0] = 1;
            s.created = 1;
            s.next_atom = 1;
            let c1 = s.mk_commit(t, 0, None);
            s.epoch = c1;
            s.branch = c1;
            s.epochs_seen = 0;
            s.ws[0] = Workspace {
                exists: true,
                head: c1,
                base: c1,
                wt: t,
            };
        }
        // A quarantine left by an earlier `ws merge` whose validation failed:
        // candidate = initial epoch + one new atom on the last path.
        if let Some(pid) = self
            .procs
            .iter()
            .position(|p| *p == ProcSpec::QuarantinePromote)
        {
            let bit = 1u16 << s.next_atom;
            s.next_atom += 1;
            s.created |= bit;
            let mut t = *s.tree(s.epoch);
            t[NPATHS - 1] |= bit;
            let e = s.epoch;
            let q = s.mk_commit(t, e, None);
            s.quarantine = Some(q);
            s.procs[pid].epoch_before = e;
            s.procs[pid].candidate = q;
        }
        s
    }

    // -- agent policy --------------------------------------------------------

    /// The workspace a process may write to.
    fn own_ws(&self, pid: Pid) -> Option<usize> {
        match self.procs[pid as usize] {
            ProcSpec::Merge { src: w, .. }
            | ProcSpec::Sync { ws: w }
            | ProcSpec::Destroy { ws: w, .. }
            | ProcSpec::AutoSync { ws: w } => Some(w as usize),
            ProcSpec::DoctorRepair | ProcSpec::QuarantinePromote => None,
        }
    }

    /// Is some running process mid-way through writing workspace `w`?
    fn touching(&self, s: &State, w: usize) -> bool {
        s.procs.iter().enumerate().any(|(pid, p)| {
            matches!(p.pc, Pc::UFiles | Pc::UHead | Pc::URef | Pc::DRemove)
                && self.own_ws(pid as Pid) == Some(w)
        })
    }

    // -- process steps -------------------------------------------------------

    fn step(&self, s: &mut State, pid: Pid) -> bool {
        if matches!(s.procs[pid as usize].pc, Pc::UFiles | Pc::UHead | Pc::URef) {
            self.step_update(s, pid);
            return true;
        }
        match self.procs[pid as usize] {
            ProcSpec::Merge {
                src,
                into_branch_only,
            } => self.step_merge(s, pid, src as usize, into_branch_only),
            ProcSpec::Sync { ws } => self.step_sync(s, pid, ws as usize),
            ProcSpec::Destroy { ws, force } => self.step_destroy(s, pid, ws as usize, force),
            ProcSpec::AutoSync { ws } => self.step_autosync(s, pid, ws as usize),
            ProcSpec::DoctorRepair => self.step_doctor(s, pid),
            ProcSpec::QuarantinePromote => self.step_promote(s, pid),
        }
    }

    /// Replay workspace `w` onto `target` without moving it.
    fn judge(&self, s: &mut State, pid: Pid, w: usize, target: Oid) {
        let tip = if self.mutation == Mutation::RawMoveInsteadOfReplay {
            target
        } else {
            s.rebase_onto(w, target)
        };
        let head = s.ws[w].head;
        let p = &mut s.procs[pid as usize];
        p.target = target;
        p.tip = tip;
        p.head_read = head;
    }

    /// The steps of an update in order. Without commits to replay, the files
    /// and HEAD are one step (`checkout_detach`).
    fn update_order(&self, p: &Proc) -> Vec<Pc> {
        let mut order = match self.mutation {
            Mutation::UpdateRefFirst => vec![Pc::URef, Pc::UFiles, Pc::UHead],
            Mutation::UpdateHeadFirst => vec![Pc::UHead, Pc::UFiles, Pc::URef],
            _ => vec![Pc::UFiles, Pc::UHead, Pc::URef],
        };
        if p.tip == p.target {
            order.retain(|pc| *pc != Pc::UHead);
        }
        order
    }

    fn begin_update(&self, s: &mut State, pid: Pid) {
        let p = &mut s.procs[pid as usize];
        p.pc = self.update_order(p)[0];
    }

    /// `move_to_replay`: one step of bringing the process's workspace to `tip`.
    fn step_update(&self, s: &mut State, pid: Pid) {
        let w = self.own_ws(pid).expect("only these update a workspace");
        let spec = self.procs[pid as usize];
        let p = s.procs[pid as usize].clone();
        let order = self.update_order(&p);
        let at = order
            .iter()
            .position(|pc| *pc == p.pc)
            .expect("an update step");
        let recheck = self.mutation != Mutation::UpdateNoRecheck;
        let head_moved = s.ws[w].head != p.head_read;
        let dirty = s.dirty_mask(w);
        if at == 0 {
            // bn-302v: fresh facts, not those of the judgement.
            let ignores_dirty = !recheck
                || self.mutation == Mutation::NoStaleDirtyGuard
                || (self.mutation == Mutation::SyncIgnoresDirty
                    && matches!(spec, ProcSpec::Sync { .. }));
            let ignores_head = !recheck
                || (self.mutation == Mutation::AutoSyncNoHeadCas
                    && matches!(spec, ProcSpec::AutoSync { .. }));
            // sync_worktree_to_epoch_inner: a fast-forward to an epoch read
            // without the epoch lock must not go back behind HEAD (a merge or
            // a sync may have moved the workspace since).
            let goes_back = matches!(spec, ProcSpec::AutoSync { .. })
                && p.tip == p.target
                && !s.is_ancestor_or_eq(s.ws[w].head, p.target);
            if !s.ws[w].exists
                || (dirty != 0 && !ignores_dirty)
                || ((head_moved || goes_back) && !ignores_head)
            {
                s.finish(pid); // refused, nothing written
                return;
            }
        }
        match p.pc {
            Pc::UFiles => {
                let tree = *s.tree(p.tip);
                for (path, atoms) in tree.iter().enumerate() {
                    let bit = 1 << path;
                    let left_out = (self.mutation == Mutation::NoStaleDirtyGuard
                        && dirty & bit != 0)
                        || (self.mutation == Mutation::GlobalFfPathsOnly
                            && p.ff_paths != 0
                            && p.ff_paths & bit == 0);
                    if !left_out {
                        s.ws[w].wt[path] = *atoms;
                    }
                }
                if p.tip == p.target {
                    s.ws[w].head = p.tip;
                }
            }
            Pc::UHead => {
                if head_moved && recheck {
                    // The HEAD CAS failed: a commit landed after the re-check.
                    // HEAD and the epoch ref stay put.
                    s.finish(pid);
                    return;
                }
                s.ws[w].head = p.tip;
            }
            Pc::URef => s.ws[w].base = p.target,
            pc => unreachable!("update pc {pc:?}"),
        }
        if let Some(next) = order.get(at + 1) {
            s.procs[pid as usize].pc = *next;
            return;
        }
        s.release_ws(w, pid);
        let replayed = p.tip != p.target;
        match spec {
            ProcSpec::Merge { .. } => {
                s.events |= if replayed {
                    ev::SOURCE_REPLAYED
                } else {
                    ev::SOURCE_FF
                };
                s.procs[pid as usize].pc = Pc::MPrepare;
            }
            ProcSpec::Sync { .. } => {
                s.events |= ev::SYNCED;
                s.finish(pid);
            }
            _ => {
                s.events |= if replayed {
                    ev::AUTO_REPLAYED
                } else {
                    ev::AUTO_SYNCED
                };
                s.finish(pid);
            }
        }
    }

    fn merge_abort(s: &mut State, pid: Pid) {
        s.merge_state = None;
        s.finish(pid);
    }

    fn step_merge(&self, s: &mut State, pid: Pid, src: usize, into_branch_only: bool) -> bool {
        let i = pid as usize;
        let pc = s.procs[i].pc;
        match pc {
            Pc::Start => {
                if s.epoch_lock.is_some() {
                    return false; // blocked on the epoch flock
                }
                s.epoch_lock = Some(pid);
                s.procs[i].pc = Pc::MReconcile;
            }
            Pc::MReconcile => {
                // branch_before_oid is read at merge start; FF-absorb targets it.
                let branch = s.branch;
                s.procs[i].branch_before = branch;
                let absorb = !into_branch_only && s.epoch != branch;
                if absorb && !s.is_strict_ancestor(s.epoch, branch) {
                    s.finish(pid); // fork divergence
                    return true;
                }
                // bn-302v: a crashed merge's COMMIT/CLEANUP journal pins
                // `epoch_before` for its recovery; absorbing now would strand
                // it. Refuse (PREPARE would refuse this journal anyway).
                let unfinished = self.mutation != Mutation::FfAbsorbIgnoresMergeJournal
                    && s.merge_state
                        .as_ref()
                        .is_some_and(|j| matches!(j.phase, JPhase::Commit | JPhase::Cleanup));
                if absorb && unfinished {
                    s.finish(pid);
                    return true;
                }
                // judge_sources: against the epoch the merge will build on.
                let build_on = if absorb { branch } else { s.epoch };
                if !s.ws[src].exists {
                    s.finish(pid);
                    return true;
                }
                if s.is_behind(src, build_on) {
                    if !s.ws_lock_free_for(src, pid) {
                        if self.mutation == Mutation::ReversedLockOrder {
                            return false; // blocking wait (mutation)
                        }
                        s.finish(pid); // "Another rebase is in progress"
                        return true;
                    }
                    if s.dirty_mask(src) != 0 && self.mutation != Mutation::NoStaleDirtyGuard {
                        s.events |= ev::DIRTY_SOURCE_REFUSED;
                        s.finish(pid); // "commit them"
                        return true;
                    }
                    if unfinished {
                        s.finish(pid); // do not move the source first
                        return true;
                    }
                    s.ws_lock[src] = Some(pid);
                    self.judge(s, pid, src, build_on);
                }
                s.procs[i].target = build_on;
                if absorb {
                    s.procs[i].ff_paths = diff_paths(s.tree(s.epoch), s.tree(branch));
                    s.procs[i].pc = Pc::MWriteEpoch;
                } else {
                    self.after_absorb(s, pid, src);
                }
            }
            Pc::MWriteEpoch => {
                s.epoch = s.procs[i].target;
                s.events |= ev::FF_ABSORBED;
                self.after_absorb(s, pid, src);
            }
            Pc::MPrepare => {
                // run_prepare_phase.
                if !s.ws[src].exists || s.merge_state.is_some() {
                    s.finish(pid);
                    return true;
                }
                s.heal_base(src);
                if s.ws[src].base != s.epoch {
                    s.finish(pid);
                    return true;
                }
                let epoch_before = s.epoch;
                let branch_before = s.procs[i].branch_before;
                s.merge_state = Some(MergeJournal {
                    phase: JPhase::Prepare,
                    epoch_before,
                    branch_before,
                    candidate: None,
                    epoch_after: None,
                    into_branch_only,
                });
                let wt = s.ws[src].wt;
                let (b, h) = (s.ws[src].base, s.ws[src].head);
                let p = &mut s.procs[i];
                p.epoch_before = epoch_before;
                p.frozen_wt = wt;
                p.frozen_base = b;
                p.frozen_head = h;
                p.pc = Pc::MBuild;
            }
            Pc::MBuild => {
                let p = s.procs[i].clone();
                let ours = if into_branch_only {
                    p.branch_before
                } else {
                    p.epoch_before
                };
                let tree = merge3(s.tree(p.frozen_base), s.tree(ours), &p.frozen_wt);
                let cand = s.mk_commit(tree, ours, Some(p.frozen_head));
                if let Some(j) = s.merge_state.as_mut() {
                    j.phase = JPhase::Build;
                    j.candidate = Some(cand);
                }
                s.procs[i].candidate = cand;
                s.procs[i].pc = Pc::MValidate;
            }
            Pc::MValidate => {
                if let Some(j) = s.merge_state.as_mut() {
                    j.phase = JPhase::Validate;
                }
                s.procs[i].pc = Pc::MCommitPhase;
            }
            Pc::MCommitPhase => {
                // bn-3w2b `enter_commit_phase`: phase + epoch_after in ONE
                // atomic journal write. The two mutations reproduce the
                // historical shapes (pre-bn-38vw: epoch_after after the CAS;
                // pre-bn-3w2b: a second write before the CAS).
                let together = !matches!(
                    self.mutation,
                    Mutation::EpochAfterAfterCas | Mutation::SplitCommitJournal
                );
                let cand = s.procs[i].candidate;
                if let Some(j) = s.merge_state.as_mut() {
                    j.phase = JPhase::Commit;
                    if together {
                        j.epoch_after = Some(cand);
                    }
                }
                s.procs[i].pc = if self.mutation == Mutation::SplitCommitJournal {
                    Pc::MEpochAfter
                } else {
                    Pc::MCommitState
                };
            }
            Pc::MEpochAfter | Pc::MLateEpochAfter => {
                let cand = s.procs[i].candidate;
                if let Some(j) = s.merge_state.as_mut() {
                    j.epoch_after = Some(cand);
                }
                s.procs[i].pc = if pc == Pc::MEpochAfter {
                    Pc::MCommitState
                } else {
                    Pc::MCleanup
                };
            }
            Pc::MCommitState => {
                // Pre-flight: branch moved since merge start → abort cleanly.
                if s.branch != s.procs[i].branch_before {
                    Self::merge_abort(s, pid);
                    return true;
                }
                if !into_branch_only {
                    s.commit_state = Some(CommitJournal {
                        committed: false,
                        candidate: s.procs[i].candidate,
                    });
                }
                s.procs[i].pc = Pc::MCas;
            }
            Pc::MCas => {
                let p = s.procs[i].clone();
                if into_branch_only {
                    // write_ref_cas(branch, branch_before → candidate)
                    if s.branch != p.branch_before {
                        Self::merge_abort(s, pid);
                        return true;
                    }
                    s.branch = p.candidate;
                } else if self.mutation == Mutation::SplitCommitCas {
                    if s.epoch != p.epoch_before {
                        Self::merge_abort(s, pid);
                        return true;
                    }
                    s.epoch = p.candidate;
                    s.procs[i].pc = Pc::MCasBranch;
                    return true;
                } else {
                    // refs::update_refs_atomic([(epoch, before, cand), (branch, before, cand)])
                    if s.epoch != p.epoch_before || s.branch != p.branch_before {
                        Self::merge_abort(s, pid);
                        return true;
                    }
                    s.epoch = p.candidate;
                    s.branch = p.candidate;
                }
                s.target_stale = true;
                s.events |= ev::MERGE_COMMITTED;
                s.procs[i].pc = Pc::MCommitDone;
            }
            Pc::MCasBranch => {
                let p = s.procs[i].clone();
                if s.branch == p.branch_before {
                    s.branch = p.candidate;
                }
                s.target_stale = true;
                s.events |= ev::MERGE_COMMITTED;
                s.procs[i].pc = Pc::MCommitDone;
            }
            Pc::MCommitDone => {
                if let Some(c) = s.commit_state.as_mut() {
                    c.committed = true;
                }
                if self.mutation == Mutation::MergeRebasesOthers {
                    Self::rebase_others(s, src, s.epoch);
                }
                s.procs[i].pc = if self.mutation == Mutation::EpochAfterAfterCas {
                    Pc::MLateEpochAfter
                } else {
                    Pc::MCleanup
                };
            }
            Pc::MCleanup => {
                if let Some(j) = s.merge_state.as_mut() {
                    j.phase = JPhase::Cleanup;
                }
                s.procs[i].pc = Pc::MTargetCheckout;
            }
            Pc::MTargetCheckout => {
                s.target_stale = false;
                s.procs[i].pc = Pc::MFinish;
            }
            Pc::MFinish => {
                s.merge_state = None;
                s.finish(pid);
            }
            _ => unreachable!("merge pc {pc:?}"),
        }
        true
    }

    /// The next step once the epoch is the one to build on: a source that is
    /// behind was judged and locked.
    fn after_absorb(&self, s: &mut State, pid: Pid, src: usize) {
        if s.ws_lock[src] == Some(pid) {
            self.begin_update(s, pid);
        } else {
            s.procs[pid as usize].pc = Pc::MPrepare;
        }
    }

    /// MUTATION ONLY ([`Mutation::MergeRebasesOthers`]).
    fn rebase_others(s: &mut State, src: usize, epoch: Oid) {
        for w in 0..s.ws.len() {
            if w != src && s.ws[w].exists && s.dirty_mask(w) == 0 && s.is_behind(w, epoch) {
                s.ws[w].head = s.rebase_onto(w, epoch);
                s.ws[w].wt = *s.tree(s.ws[w].head);
                s.ws[w].base = epoch;
            }
        }
    }

    fn step_sync(&self, s: &mut State, pid: Pid, w: usize) -> bool {
        let i = pid as usize;
        let reversed = self.mutation == Mutation::ReversedLockOrder;
        match s.procs[i].pc {
            Pc::Start => {
                if reversed {
                    // MUTATION: ws lock first (blocking), then the epoch lock.
                    if s.ws_lock[w].is_some() {
                        return false;
                    }
                    s.ws_lock[w] = Some(pid);
                    s.procs[i].pc = Pc::SEpochLock;
                } else {
                    if s.epoch_lock.is_some() {
                        return false;
                    }
                    s.epoch_lock = Some(pid);
                    s.procs[i].pc = Pc::SDecide;
                }
            }
            Pc::SEpochLock => {
                if s.epoch_lock.is_some() {
                    return false;
                }
                s.epoch_lock = Some(pid);
                s.procs[i].pc = Pc::SDecide;
            }
            Pc::SDecide => {
                if !s.ws_lock_free_for(w, pid) {
                    s.finish(pid); // "Another rebase is in progress"
                    return true;
                }
                if s.ws[w].exists {
                    s.heal_base(w);
                }
                if !s.ws[w].exists || s.ws[w].base == s.epoch {
                    s.finish(pid);
                    return true;
                }
                s.ws_lock[w] = Some(pid);
                self.judge(s, pid, w, s.epoch);
                self.begin_update(s, pid); // refuses uncommitted changes
            }
            pc => unreachable!("sync pc {pc:?}"),
        }
        true
    }

    fn step_destroy(&self, s: &mut State, pid: Pid, w: usize, force: bool) -> bool {
        let i = pid as usize;
        match s.procs[i].pc {
            Pc::Start => {
                if s.epoch_lock.is_some() {
                    return false;
                }
                s.epoch_lock = Some(pid);
                s.procs[i].pc = Pc::DStatus;
            }
            Pc::DStatus => {
                if !s.ws[w].exists {
                    s.finish(pid);
                    return true;
                }
                let ws = &s.ws[w];
                let touched = diff_paths(s.tree(ws.base), &ws.wt) != 0 || s.dirty_mask(w) != 0;
                if touched && !force {
                    s.finish(pid); // DestroyRefusal
                    return true;
                }
                if force && self.mutation != Mutation::DestroyWithoutCapture {
                    // capture_before_destroy: snapshot commit pinned under
                    // refs/manifold/recovery/<ws>/…
                    let (wt, head) = (s.ws[w].wt, s.ws[w].head);
                    let snap = s.mk_commit(wt, head, None);
                    if let Err(pos) = s.recovery.binary_search(&snap) {
                        s.recovery.insert(pos, snap);
                    }
                }
                if s.dirty_mask(w) != 0 {
                    s.events |= ev::DESTROYED_DIRTY;
                }
                s.procs[i].pc = Pc::DRemove;
            }
            Pc::DRemove => {
                s.ws[w].exists = false;
                s.events |= ev::DESTROYED;
                s.finish(pid);
            }
            pc => unreachable!("destroy pc {pc:?}"),
        }
        true
    }

    fn step_autosync(&self, s: &mut State, pid: Pid, w: usize) -> bool {
        let i = pid as usize;
        match s.procs[i].pc {
            Pc::Start => {
                // backend.status(): not stale → nothing to do. Reads the
                // current epoch WITHOUT the epoch lock.
                if s.ws[w].exists {
                    s.heal_base(w);
                }
                if !s.ws[w].exists || s.ws[w].base == s.epoch {
                    s.finish(pid);
                    return true;
                }
                s.procs[i].target = s.epoch;
                s.procs[i].pc = Pc::AGate;
            }
            Pc::AGate => {
                // try-lock; dirty → skip; capture HEAD; release the lock before
                // the checkout.
                if s.ws_lock[w].is_some() || !s.ws[w].exists || s.dirty_mask(w) != 0 {
                    s.finish(pid);
                    return true;
                }
                if s.ws[w].head != s.ws[w].base {
                    s.procs[i].pc = Pc::AReplay;
                    return true;
                }
                // sync_worktree_to_epoch_inner: dirty refusal, HEAD CAS,
                // ancestor refusal, then checkout_detach(epoch_read).
                let p = &mut s.procs[i];
                p.head_read = s.ws[w].head;
                p.tip = p.target;
                self.begin_update(s, pid);
            }
            Pc::AReplay => {
                if s.epoch_lock.is_some() || s.ws_lock[w].is_some() {
                    s.finish(pid); // the next git command tries again
                    return true;
                }
                if !s.ws[w].exists || !s.is_behind(w, s.epoch) || s.dirty_mask(w) != 0 {
                    s.finish(pid);
                    return true;
                }
                s.epoch_lock = Some(pid);
                s.ws_lock[w] = Some(pid);
                self.judge(s, pid, w, s.epoch);
                self.begin_update(s, pid);
            }
            pc => unreachable!("autosync pc {pc:?}"),
        }
        true
    }

    fn step_doctor(&self, s: &mut State, pid: Pid) -> bool {
        let i = pid as usize;
        let unlocked = self.mutation == Mutation::DoctorRepairUnlocked;
        match s.procs[i].pc {
            Pc::Start => {
                if !unlocked {
                    if s.epoch_lock.is_some() {
                        return false;
                    }
                    s.epoch_lock = Some(pid);
                }
                s.procs[i].pc = Pc::XClassify;
            }
            Pc::XClassify => {
                // bn-302v: refuse while a (crashed) `ws merge` journal exists
                // (mirrors bn-3w2b's promote refusal) — advancing the epoch
                // under it would make its recovery refuse ("epoch advanced
                // since this merge started").
                if s.merge_state.is_some() && self.mutation != Mutation::DoctorIgnoresMergeJournal {
                    s.finish(pid); // AutoAdvanceSkip::MergeInProgress
                    return true;
                }
                let branch = s.branch;
                if !s.is_strict_ancestor(s.epoch, branch) {
                    s.finish(pid); // InSync / Diverged: no-op
                    return true;
                }
                // FfBlocked depends on the target's uncommitted edits only
                // (bn-1gy5s), and the target is assumed clean.
                // Faithful: the classified OIDs. Mutation: "re-read the OIDs
                // fresh" — same value at this step, the damage is the missing
                // lock + plain write below.
                s.procs[i].epoch_before = s.epoch;
                s.procs[i].target = branch;
                s.procs[i].pc = Pc::XWrite;
            }
            Pc::XWrite => {
                if unlocked {
                    s.epoch = s.procs[i].target;
                    s.events |= ev::DOCTOR_ADVANCED;
                } else if s.epoch == s.procs[i].epoch_before {
                    // `advance_epoch` CAS succeeded.
                    s.epoch = s.procs[i].target;
                    s.events |= ev::DOCTOR_ADVANCED;
                }
                // else: CasMismatch → error, nothing written.
                s.finish(pid);
            }
            pc => unreachable!("doctor pc {pc:?}"),
        }
        true
    }

    fn step_promote(&self, s: &mut State, pid: Pid) -> bool {
        let i = pid as usize;
        let legacy = self.mutation == Mutation::QuarantinePromoteUnlockedSplitCas;
        match s.procs[i].pc {
            Pc::Start => {
                if !legacy {
                    // bn-3w2b: `maw merge promote` holds the epoch lock for
                    // the whole promote.
                    if s.epoch_lock.is_some() {
                        return false;
                    }
                    s.epoch_lock = Some(pid);
                }
                s.procs[i].pc = Pc::QCas;
            }
            Pc::QCas => {
                let (eb, q) = (s.procs[i].epoch_before, s.procs[i].candidate);
                // bn-3w2b: refuse while a (crashed) `ws merge` journal
                // exists — moving the epoch under it would make its recovery
                // refuse ("epoch advanced since this merge started").
                if !legacy && s.merge_state.is_some() {
                    s.finish(pid); // QuarantineError::MergeInProgress
                    return true;
                }
                if legacy {
                    // refs::advance_epoch (CAS on the epoch only).
                    if s.epoch != eb {
                        s.finish(pid); // CasMismatch → error, quarantine kept
                        return true;
                    }
                    s.epoch = q;
                    s.procs[i].pc = Pc::QCasBranch;
                    return true;
                }
                // refs::update_refs_atomic([(epoch, eb, q), (branch, eb, q)])
                if s.epoch != eb || s.branch != eb {
                    s.finish(pid); // CasMismatch → error, quarantine kept
                    return true;
                }
                s.epoch = q;
                s.branch = q;
                s.events |= ev::QUARANTINE_PROMOTED;
                s.procs[i].pc = Pc::QCleanup;
            }
            Pc::QCasBranch => {
                let (eb, q) = (s.procs[i].epoch_before, s.procs[i].candidate);
                if s.branch != eb {
                    s.finish(pid); // branch CAS failed; epoch already moved
                    return true;
                }
                s.branch = q;
                s.events |= ev::QUARANTINE_PROMOTED;
                s.procs[i].pc = Pc::QCleanup;
            }
            Pc::QCleanup => {
                s.quarantine = None;
                s.finish(pid);
            }
            pc => unreachable!("promote pc {pc:?}"),
        }
        true
    }

    /// Crash recovery of a killed merge (bn-1fcox): `maw ws merge --recover`
    /// / `--abort`, or the automatic recovery at the start of the next
    /// `maw ws merge` (all run under the epoch lock — see `actions`). The
    /// decision goes through the production
    /// [`maw_core::merge_state::decide_journal_recovery`] (phase dispatch via
    /// `recovery_outcome_for_phase`) over the production
    /// [`maw_core::merge_state::classify_cas_landing`] of the live refs.
    fn recover(&self, s: &mut State) {
        let Some(j) = s.merge_state.clone() else {
            return;
        };
        if self.mutation == Mutation::PostCasAbortOnly {
            Self::recover_pre_bn_1fcox_abort(s, &j);
            return;
        }
        let landing = j
            .candidate
            .map_or(maw_core::merge_state::CasLanding::Unknown, |c| {
                classify_cas_landing(CasObservation {
                    updates_epoch: !j.into_branch_only,
                    epoch_at_candidate: s.epoch == c,
                    epoch_at_before: s.epoch == j.epoch_before,
                    candidate_in_branch: s.is_ancestor_or_eq(c, s.branch),
                })
            });
        match decide_journal_recovery(&j.phase.to_core(), landing) {
            JournalRecovery::ClearTerminal { .. } => s.merge_state = None,
            JournalRecovery::ClearPreCommit { .. } | JournalRecovery::AbortNotLanded => {
                // No ref moved: the journal owns nothing; the sources were
                // never destroyed.
                s.merge_state = None;
                s.events |= ev::RECOVERED_PRE_CAS;
            }
            JournalRecovery::FinalizeCommitted { .. } => {
                // Converge forward: finish CLEANUP (target checkout), then
                // clear. The pre-bn-1fcox PREPARE `stale_completed` takeover
                // cleared the journal WITHOUT the checkout.
                if self.mutation != Mutation::PostCasClearWithoutCleanup {
                    s.target_stale = false;
                }
                s.merge_state = None;
                s.events |= ev::RECOVERED_POST_CAS;
            }
            JournalRecovery::Refuse { .. } => s.stuck = true,
        }
    }

    /// Pre-bn-1fcox: no production caller ran `CheckCommit` /
    /// `RetryCleanup`; the only recovery a user could invoke without starting
    /// a new merge was `maw ws merge --abort` (`abort_merge_state`, removed in
    /// bn-28s78), which
    /// refuses a COMMIT/CLEANUP journal once the refs reached the candidate
    /// and any journal once the epoch left `epoch_before`.
    fn recover_pre_bn_1fcox_abort(s: &mut State, j: &MergeJournal) {
        let post = matches!(j.phase, JPhase::Commit | JPhase::Cleanup);
        let at_candidate = j.candidate.is_some_and(|c| s.epoch == c || s.branch == c);
        // Deliberately the journal's `epoch_before` (not its candidate): the
        // old abort refused once the live epoch had LEFT the pre-merge epoch.
        let epoch_moved = s.epoch != j.epoch_before;
        if (post && at_candidate) || epoch_moved {
            s.stuck = true;
        } else {
            s.merge_state = None;
            s.events |= ev::RECOVERED_PRE_CAS;
        }
    }

    /// Which process `pid` is blocked waiting on (wait-for graph edge).
    fn waits_on(&self, s: &State, pid: usize) -> Option<Pid> {
        let p = &s.procs[pid];
        let other = |h: Option<Pid>| h.filter(|&h| h as usize != pid);
        let reversed = self.mutation == Mutation::ReversedLockOrder;
        match (self.procs[pid], p.pc) {
            (ProcSpec::Sync { ws }, Pc::Start) if reversed => other(s.ws_lock[ws as usize]),
            (ProcSpec::Sync { .. }, Pc::SEpochLock) => other(s.epoch_lock),
            (ProcSpec::AutoSync { .. }, _) => None,
            (ProcSpec::DoctorRepair, _) if self.mutation == Mutation::DoctorRepairUnlocked => None,
            (ProcSpec::QuarantinePromote, _)
                if self.mutation == Mutation::QuarantinePromoteUnlockedSplitCas =>
            {
                None
            }
            (_, Pc::Start) => other(s.epoch_lock),
            (ProcSpec::Merge { src, .. }, Pc::MReconcile)
                if reversed && s.is_behind(src as usize, s.epoch) =>
            {
                other(s.ws_lock[src as usize])
            }
            _ => None,
        }
    }
}

/// Actions: one step of a process, a crash, a recovery, or an agent action.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum Action {
    /// Advance process `pid` by one step.
    Step(Pid),
    /// VALIDATE fails for merge `pid` (abort).
    ValidateFail(Pid),
    /// Kill process `pid`.
    Crash(Pid),
    /// The next invocation recovers crashed merge `pid`'s journal.
    Recover(Pid),
    /// Agent edits `path` in workspace `ws` (adds a fresh atom).
    Edit { ws: u8, path: u8 },
    /// Agent `git commit -a` in workspace `ws`.
    AgentCommit(u8),
    /// Direct commit on the target branch touching `path`.
    TrunkCommit(u8),
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// G1 + G4: every atom ever created is in a live tip (epoch, branch, an
/// existing workspace's HEAD, a recovery ref) or an existing worktree.
pub const P_NO_LOST_WORK: &str = "no lost work (G1+G4)";
/// No commit drops an atom one of its parents had (silent revert).
pub const P_NO_SILENT_REVERT: &str = "no silent revert";
/// A quiescent existing workspace: epoch ref ⊑ HEAD and HEAD's content ⊆
/// worktree.
pub const P_WS_COHERENT: &str = "workspace coherence";
/// bn-1gy5s: a process writes to its own workspace only. The doctor and a
/// promote have none, a merge has its source.
pub const P_OTHERS_ALONE: &str = "other workspaces are left alone";
/// G3: the epoch and branch refs are never observed split around a merge
/// candidate (epoch at candidate ⇒ branch contains it, and vice versa).
pub const P_COMMIT_ATOMIC: &str = "commit atomicity (G3)";
/// bn-38vw: if the refs moved to the journaled candidate, `epoch_after` is
/// recorded.
pub const P_JOURNAL_COHERENT: &str = "journal: refs moved => epoch_after recorded";
/// Oracle B's strict shape: phase commit/cleanup ⇒ `epoch_after` recorded.
pub const P_ORACLE_B_JOURNAL: &str = "journal: phase>=commit => epoch_after recorded (Oracle B)";
/// No cycle in the lock wait-for graph.
pub const P_NO_DEADLOCK: &str = "no deadlock (wait-for acyclic)";
/// The epoch only ever moves forward: every value it has held is an ancestor
/// of its current value (no regression by a stale plain write).
pub const P_EPOCH_MONOTONE: &str = "epoch monotone";
/// Crash recovery always clears the journal.
pub const P_RECOVERY_CONVERGES: &str = "crash recovery converges";
/// bn-1fcox: once no merge journal remains, every committed merge's CLEANUP
/// target checkout has run (recovery finishes CLEANUP, it does not just drop
/// the journal).
pub const P_TARGET_CHECKED_OUT: &str = "no journal => merge target checked out";

fn covered(s: &State) -> u16 {
    let mut c = tree_atoms(s.tree(s.epoch)) | tree_atoms(s.tree(s.branch));
    for w in &s.ws {
        if w.exists {
            c |= tree_atoms(s.tree(w.head)) | tree_atoms(&w.wt);
        }
    }
    for &r in &s.recovery {
        c |= tree_atoms(s.tree(r));
    }
    if let Some(q) = s.quarantine {
        c |= tree_atoms(s.tree(q));
    }
    c
}

fn prop_no_lost_work(_: &ProtocolModel, s: &State) -> bool {
    s.created & !covered(s) == 0
}

fn prop_no_silent_revert(_: &ProtocolModel, s: &State) -> bool {
    s.commits.iter().all(|c| {
        c.parents
            .iter()
            .flatten()
            .all(|&p| tree_subset(s.tree(p), &c.tree))
    })
}

fn prop_ws_coherent(m: &ProtocolModel, s: &State) -> bool {
    s.ws.iter().enumerate().all(|(w, ws)| {
        !ws.exists
            || m.touching(s, w)
            || (s.is_ancestor_or_eq(ws.base, ws.head) && tree_subset(s.tree(ws.head), &ws.wt))
    })
}

fn prop_others_alone(_: &ProtocolModel, s: &State) -> bool {
    !s.others_touched
}

fn prop_commit_atomic(m: &ProtocolModel, s: &State) -> bool {
    // `maw merge promote`: the quarantine candidate is never on one of
    // epoch/branch without the other.
    let promote_ok = m.procs.iter().zip(&s.procs).all(|(spec, p)| {
        *spec != ProcSpec::QuarantinePromote
            || s.is_ancestor_or_eq(p.candidate, s.epoch)
                == s.is_ancestor_or_eq(p.candidate, s.branch)
    });
    if !promote_ok {
        return false;
    }
    let Some(j) = &s.merge_state else {
        return true;
    };
    let Some(c) = j.candidate else {
        return true;
    };
    if j.into_branch_only {
        return true;
    }
    let e_at = s.is_ancestor_or_eq(c, s.epoch);
    let b_at = s.is_ancestor_or_eq(c, s.branch);
    e_at == b_at
}

fn prop_journal_coherent(_: &ProtocolModel, s: &State) -> bool {
    let Some(j) = &s.merge_state else {
        return true;
    };
    let Some(c) = j.candidate else {
        return true;
    };
    let moved = (!j.into_branch_only && s.epoch == c) || s.branch == c;
    !moved || j.epoch_after == Some(c)
}

fn prop_oracle_b_journal(_: &ProtocolModel, s: &State) -> bool {
    s.merge_state.as_ref().is_none_or(|j| {
        !matches!(j.phase, JPhase::Commit | JPhase::Cleanup) || j.epoch_after.is_some()
    })
}

fn prop_no_deadlock(m: &ProtocolModel, s: &State) -> bool {
    let n = s.procs.len();
    (0..n).all(|start| {
        let mut cur = start;
        for _ in 0..n {
            match m.waits_on(s, cur) {
                Some(next) => {
                    cur = next as usize;
                    if cur == start {
                        return false;
                    }
                }
                None => return true,
            }
        }
        true
    })
}

fn prop_epoch_monotone(_: &ProtocolModel, s: &State) -> bool {
    let anc = s.commits[s.epoch as usize].ancestors;
    s.epochs_seen & !anc == 0
}

fn prop_recovery_converges(_: &ProtocolModel, s: &State) -> bool {
    !s.stuck
}

fn prop_target_checked_out(_: &ProtocolModel, s: &State) -> bool {
    s.merge_state.is_some() || !s.target_stale
}

macro_rules! event_prop {
    ($name:ident, $bit:expr) => {
        fn $name(_: &ProtocolModel, s: &State) -> bool {
            s.events & $bit != 0
        }
    };
}
event_prop!(ev_merge_committed, ev::MERGE_COMMITTED);
event_prop!(ev_ff_absorbed, ev::FF_ABSORBED);
event_prop!(ev_source_ff, ev::SOURCE_FF);
event_prop!(ev_source_replayed, ev::SOURCE_REPLAYED);
event_prop!(ev_dirty_source_refused, ev::DIRTY_SOURCE_REFUSED);
event_prop!(ev_auto_replayed, ev::AUTO_REPLAYED);
event_prop!(ev_synced, ev::SYNCED);
event_prop!(ev_destroyed, ev::DESTROYED);
event_prop!(ev_auto_synced, ev::AUTO_SYNCED);
event_prop!(ev_recovered_post_cas, ev::RECOVERED_POST_CAS);
event_prop!(ev_recovered_pre_cas, ev::RECOVERED_PRE_CAS);
event_prop!(ev_agent_commit, ev::AGENT_COMMIT);
event_prop!(ev_destroyed_dirty, ev::DESTROYED_DIRTY);
event_prop!(ev_doctor_advanced, ev::DOCTOR_ADVANCED);
event_prop!(ev_quarantine_promoted, ev::QUARANTINE_PROMOTED);

type PropFn = fn(&ProtocolModel, &State) -> bool;

const EVENT_PROPS: &[(u16, &str, PropFn)] = &[
    (
        ev::MERGE_COMMITTED,
        "sometimes: merge committed",
        ev_merge_committed,
    ),
    (
        ev::FF_ABSORBED,
        "sometimes: FF-absorb advanced epoch",
        ev_ff_absorbed,
    ),
    (
        ev::SOURCE_FF,
        "sometimes: merge source fast-forwarded",
        ev_source_ff,
    ),
    (
        ev::SOURCE_REPLAYED,
        "sometimes: merge source replayed",
        ev_source_replayed,
    ),
    (
        ev::DIRTY_SOURCE_REFUSED,
        "sometimes: dirty source that is behind refused",
        ev_dirty_source_refused,
    ),
    (
        ev::AUTO_REPLAYED,
        "sometimes: ws replayed before a git command",
        ev_auto_replayed,
    ),
    (ev::SYNCED, "sometimes: ws synced", ev_synced),
    (ev::DESTROYED, "sometimes: ws destroyed", ev_destroyed),
    (ev::AUTO_SYNCED, "sometimes: ws auto-synced", ev_auto_synced),
    (
        ev::RECOVERED_POST_CAS,
        "sometimes: crash recovered post-CAS",
        ev_recovered_post_cas,
    ),
    (
        ev::RECOVERED_PRE_CAS,
        "sometimes: crash recovered pre-CAS",
        ev_recovered_pre_cas,
    ),
    (
        ev::AGENT_COMMIT,
        "sometimes: agent committed",
        ev_agent_commit,
    ),
    (
        ev::DESTROYED_DIRTY,
        "sometimes: dirty ws destroyed",
        ev_destroyed_dirty,
    ),
    (
        ev::DOCTOR_ADVANCED,
        "sometimes: doctor --repair advanced epoch",
        ev_doctor_advanced,
    ),
    (
        ev::QUARANTINE_PROMOTED,
        "sometimes: quarantine promoted",
        ev_quarantine_promoted,
    ),
];

impl Model for ProtocolModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        let mut s = self.initial_state();
        s.epochs_seen = 1u64 << s.epoch;
        vec![s]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        for (pid, p) in s.procs.iter().enumerate() {
            let pid = pid as Pid;
            match p.pc {
                Pc::Done => {}
                Pc::Crashed => {
                    // Recovery runs under the epoch lock (bn-1fcox): it waits
                    // for any live epoch mutator to finish.
                    if matches!(self.procs[pid as usize], ProcSpec::Merge { .. })
                        && s.merge_state.is_some()
                        && s.epoch_lock.is_none()
                    {
                        actions.push(Action::Recover(pid));
                    }
                }
                pc => {
                    actions.push(Action::Step(pid));
                    if pc == Pc::MValidate && self.validate_can_fail {
                        actions.push(Action::ValidateFail(pid));
                    }
                    if s.crashes_left > 0 && pc != Pc::Start {
                        actions.push(Action::Crash(pid));
                    }
                }
            }
        }
        for w in 0..s.ws.len() {
            if !s.ws[w].exists {
                continue;
            }
            let busy = self.touching(s, w);
            if s.edits_left > 0 && (self.agents.edit_anytime || !busy) {
                for path in 0..NPATHS {
                    actions.push(Action::Edit {
                        ws: w as u8,
                        path: path as u8,
                    });
                }
            }
            if s.commits_left > 0 && s.dirty_mask(w) != 0 && (self.agents.commit_anytime || !busy) {
                actions.push(Action::AgentCommit(w as u8));
            }
        }
        if s.trunk_left > 0 {
            for path in 0..NPATHS {
                actions.push(Action::TrunkCommit(path as u8));
            }
        }
    }

    fn next_state(&self, s: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = s.clone();
        match action {
            Action::Step(pid) => {
                let before = s.ws.clone();
                if !self.step(&mut s, pid) {
                    return None; // blocked on a lock
                }
                let own = self.own_ws(pid);
                s.others_touched |= (0..s.ws.len()).any(|w| Some(w) != own && s.ws[w] != before[w]);
            }
            Action::ValidateFail(pid) => {
                Self::merge_abort(&mut s, pid);
            }
            Action::Crash(pid) => {
                s.release_all(pid);
                s.procs[pid as usize].pc = Pc::Crashed;
                s.crashes_left -= 1;
            }
            Action::Recover(_) => {
                self.recover(&mut s);
            }
            Action::Edit { ws, path } => {
                let bit = 1u16 << s.next_atom;
                s.next_atom += 1;
                s.created |= bit;
                s.ws[ws as usize].wt[path as usize] |= bit;
                s.edits_left -= 1;
            }
            Action::AgentCommit(ws) => {
                let w = ws as usize;
                let (wt, head) = (s.ws[w].wt, s.ws[w].head);
                s.ws[w].head = s.mk_commit(wt, head, None);
                s.commits_left -= 1;
                s.events |= ev::AGENT_COMMIT;
            }
            Action::TrunkCommit(path) => {
                let bit = 1u16 << s.next_atom;
                s.next_atom += 1;
                s.created |= bit;
                let mut t = *s.tree(s.branch);
                t[path as usize] |= bit;
                let b = s.branch;
                s.branch = s.mk_commit(t, b, None);
                s.trunk_left -= 1;
            }
        }
        s.epochs_seen |= 1u64 << s.epoch;
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut props = vec![
            Property::<Self>::always(P_NO_LOST_WORK, prop_no_lost_work),
            Property::<Self>::always(P_NO_SILENT_REVERT, prop_no_silent_revert),
            Property::<Self>::always(P_WS_COHERENT, prop_ws_coherent),
            Property::<Self>::always(P_OTHERS_ALONE, prop_others_alone),
            Property::<Self>::always(P_COMMIT_ATOMIC, prop_commit_atomic),
            Property::<Self>::always(P_JOURNAL_COHERENT, prop_journal_coherent),
            Property::<Self>::always(P_NO_DEADLOCK, prop_no_deadlock),
            Property::<Self>::always(P_EPOCH_MONOTONE, prop_epoch_monotone),
            Property::<Self>::always(P_RECOVERY_CONVERGES, prop_recovery_converges),
            Property::<Self>::always(P_TARGET_CHECKED_OUT, prop_target_checked_out),
        ];
        if self.strict_oracle_b {
            props.push(Property::<Self>::always(
                P_ORACLE_B_JOURNAL,
                prop_oracle_b_journal,
            ));
        }
        for &(bit, name, f) in EVENT_PROPS {
            if self.expect & bit != 0 {
                props.push(Property::<Self>::sometimes(name, f));
            }
        }
        props
    }
}

// ---------------------------------------------------------------------------
// Canonical configurations (shared by unit tests and tests/formal_model.rs)
// ---------------------------------------------------------------------------

/// Named configurations. The `fast_*` set is small enough for the gate; the
/// `deep_*` set is for `just formal-check` / nightly.
pub mod configs {
    use super::{AgentPolicy, InitShape, Mutation, ProcSpec, ProtocolModel, ev};

    const fn merge(src: u8) -> ProcSpec {
        ProcSpec::Merge {
            src,
            into_branch_only: false,
        }
    }

    /// Step 1: one merge actor + agents that edit/commit (dirty workspaces)
    /// + crashes + validation failure + `destroy --force`.
    pub fn fast_merge_crash_destroy() -> ProtocolModel {
        ProtocolModel {
            procs: vec![merge(0), ProcSpec::Destroy { ws: 1, force: true }],
            agent_edits: 2,
            agent_commits: 2,
            crashes: 1,
            validate_can_fail: true,
            expect: ev::MERGE_COMMITTED
                | ev::DESTROYED
                | ev::DESTROYED_DIRTY
                | ev::RECOVERED_POST_CAS
                | ev::RECOVERED_PRE_CAS
                | ev::AGENT_COMMIT,
            ..ProtocolModel::new(2)
        }
    }

    /// Step 1b: branch-only `--into <change>` CAS path with trunk commits
    /// racing the pre-flight and the CAS.
    pub fn fast_merge_into_branch() -> ProtocolModel {
        ProtocolModel {
            procs: vec![ProcSpec::Merge {
                src: 0,
                into_branch_only: true,
            }],
            agent_edits: 1,
            agent_commits: 1,
            trunk_commits: 1,
            crashes: 1,
            expect: ev::MERGE_COMMITTED | ev::RECOVERED_POST_CAS,
            ..ProtocolModel::new(1)
        }
    }

    /// Step 2: concurrent merge + sync + auto-sync of ONE workspace that is
    /// behind: each brings it up to date, sharing the epoch lock and its lock.
    pub fn fast_concurrent_actors() -> ProtocolModel {
        ProtocolModel {
            init: InitShape::SiblingBehind,
            procs: vec![
                merge(1),
                ProcSpec::Sync { ws: 1 },
                ProcSpec::AutoSync { ws: 1 },
            ],
            agent_edits: 2,
            agent_commits: 1,
            crashes: 1,
            expect: ev::MERGE_COMMITTED
                | ev::SYNCED
                | ev::AUTO_SYNCED
                | ev::AUTO_REPLAYED
                | ev::SOURCE_FF
                | ev::SOURCE_REPLAYED
                | ev::DIRTY_SOURCE_REFUSED,
            ..ProtocolModel::new(2)
        }
    }

    /// Step 2, agents unrestricted: edits and commits may land between any
    /// two steps of sync / auto-sync / merge on the same workspace.
    pub fn fast_concurrent_actors_agents_anytime() -> ProtocolModel {
        ProtocolModel {
            agents: AgentPolicy::ANYTIME,
            agent_edits: 2,
            expect: ev::MERGE_COMMITTED | ev::SYNCED | ev::AUTO_SYNCED,
            ..fast_concurrent_actors()
        }
    }

    /// Step 2b: destroy + sync + merge racing on the epoch lock.
    pub fn fast_destroy_vs_sync() -> ProtocolModel {
        ProtocolModel {
            init: InitShape::SiblingBehind,
            procs: vec![
                merge(0),
                ProcSpec::Destroy {
                    ws: 1,
                    force: false,
                },
                ProcSpec::Sync { ws: 1 },
            ],
            agent_edits: 1,
            agent_commits: 1,
            crashes: 1,
            expect: ev::MERGE_COMMITTED | ev::SYNCED | ev::DESTROYED,
            ..ProtocolModel::new(2)
        }
    }

    /// Step 3: FF-absorb (trunk commit ahead of the epoch) by a merge.
    ///
    /// Its source is more than one epoch behind, with agents editing/committing
    /// it and a concurrent auto-sync of it (no epoch lock). Another workspace
    /// that is behind has its own sync.
    pub fn fast_ff_absorb() -> ProtocolModel {
        ProtocolModel {
            init: InitShape::SiblingBehind,
            procs: vec![
                merge(1),
                ProcSpec::AutoSync { ws: 1 },
                ProcSpec::Sync { ws: 2 },
            ],
            agent_edits: 1,
            agent_commits: 1,
            trunk_commits: 1,
            crashes: 1,
            expect: ev::MERGE_COMMITTED
                | ev::FF_ABSORBED
                | ev::SOURCE_FF
                | ev::SOURCE_REPLAYED
                | ev::DIRTY_SOURCE_REFUSED
                | ev::AUTO_SYNCED
                | ev::SYNCED,
            ..ProtocolModel::new(3)
        }
    }

    /// Deep: three workspaces, every actor, more agent budget.
    pub fn deep_everything() -> ProtocolModel {
        ProtocolModel {
            init: InitShape::SiblingBehind,
            procs: vec![
                merge(1),
                ProcSpec::Sync { ws: 1 },
                ProcSpec::AutoSync { ws: 2 },
                ProcSpec::Destroy { ws: 2, force: true },
            ],
            agent_edits: 2,
            agent_commits: 1,
            trunk_commits: 1,
            crashes: 1,
            validate_can_fail: true,
            expect: ev::MERGE_COMMITTED | ev::FF_ABSORBED,
            ..ProtocolModel::new(3)
        }
    }

    /// `maw doctor --repair` racing `ws merge` and a direct trunk commit.
    ///
    /// Faithful = the bn-32g8 fix (epoch lock + CAS); the pre-fix shape is
    /// [`Mutation::DoctorRepairUnlocked`].
    pub fn doctor_vs_merge() -> ProtocolModel {
        ProtocolModel {
            procs: vec![merge(0), ProcSpec::DoctorRepair],
            agent_edits: 1,
            agent_commits: 0,
            trunk_commits: 1,
            crashes: 0,
            expect: ev::MERGE_COMMITTED | ev::FF_ABSORBED | ev::DOCTOR_ADVANCED,
            ..ProtocolModel::new(1)
        }
    }

    /// `maw doctor --repair` after a crashed `ws merge` and a trunk commit.
    ///
    /// The crash leaves the merge journal behind. Faithful = bn-302v (doctor refuses
    /// while the journal exists); the pre-fix shape is
    /// [`Mutation::DoctorIgnoresMergeJournal`].
    pub fn doctor_vs_crashed_merge() -> ProtocolModel {
        ProtocolModel {
            crashes: 1,
            expect: ev::MERGE_COMMITTED
                | ev::DOCTOR_ADVANCED
                | ev::RECOVERED_PRE_CAS
                | ev::RECOVERED_POST_CAS,
            ..doctor_vs_merge()
        }
    }

    /// FF-absorb with agents acting at ANY time, racing the source's update.
    ///
    /// Was a residual before bn-302v (lock + re-check + HEAD CAS); the pre-fix
    /// shape is [`Mutation::UpdateNoRecheck`].
    pub fn fast_ff_absorb_agents_anytime() -> ProtocolModel {
        ProtocolModel {
            agents: AgentPolicy::ANYTIME,
            crashes: 0,
            expect: ev::FF_ABSORBED
                | ev::SOURCE_FF
                | ev::SOURCE_REPLAYED
                | ev::AGENT_COMMIT
                | ev::MERGE_COMMITTED,
            ..fast_ff_absorb()
        }
    }

    /// FF-absorb by one merge, with crashes, also inside the source's update.
    ///
    /// Was a residual before bn-302v (epoch ref written last); the pre-fix
    /// shape is [`Mutation::UpdateRefFirst`].
    pub fn fast_ff_absorb_crash_in_update() -> ProtocolModel {
        ProtocolModel {
            procs: vec![merge(1)],
            expect: ev::FF_ABSORBED | ev::SOURCE_FF | ev::SOURCE_REPLAYED | ev::MERGE_COMMITTED,
            ..fast_ff_absorb()
        }
    }

    /// As [`fast_ff_absorb_crash_in_update`], plus a second `ws merge` of the
    /// same workspace.
    ///
    /// With the epoch ref or HEAD written before the files, it silently
    /// reverted the absorbed range.
    pub fn fast_ff_absorb_crash_then_merge_again() -> ProtocolModel {
        ProtocolModel {
            procs: vec![merge(1), merge(1)],
            ..fast_ff_absorb_crash_in_update()
        }
    }

    /// Faithful single-merge model checked against Oracle B's strict journal
    /// shape. Green since bn-3w2b (phase + `epoch_after` in one journal
    /// write); the pre-fix shape is [`Mutation::SplitCommitJournal`].
    pub fn fast_oracle_b_strict() -> ProtocolModel {
        ProtocolModel {
            strict_oracle_b: true,
            procs: vec![merge(0)],
            agent_edits: 1,
            agent_commits: 0,
            crashes: 1,
            expect: ev::MERGE_COMMITTED | ev::RECOVERED_PRE_CAS | ev::RECOVERED_POST_CAS,
            ..ProtocolModel::new(1)
        }
    }

    /// `maw merge promote` of a quarantine racing `ws merge`.
    ///
    /// The merge FF-absorbs a direct trunk commit. Faithful = bn-3w2b (epoch lock + one
    /// atomic 2-ref CAS); the pre-fix shape is
    /// [`Mutation::QuarantinePromoteUnlockedSplitCas`].
    pub fn fast_quarantine_promote_vs_merge() -> ProtocolModel {
        ProtocolModel {
            procs: vec![merge(0), ProcSpec::QuarantinePromote],
            agent_edits: 1,
            agent_commits: 0,
            trunk_commits: 1,
            crashes: 1,
            expect: ev::MERGE_COMMITTED | ev::FF_ABSORBED | ev::QUARANTINE_PROMOTED,
            ..ProtocolModel::new(1)
        }
    }

    /// bn-1fcox: a crashing merge racing trunk commits and a sibling sync.
    ///
    /// The merge may crash anywhere (including after the CAS, before the
    /// target checkout), direct trunk commits race the crash and the
    /// recovery, and the sibling syncs. Recovery must converge on both sides
    /// of the CAS.
    pub fn fast_merge_crash_recover_racing_trunk() -> ProtocolModel {
        ProtocolModel {
            procs: vec![merge(0), ProcSpec::Sync { ws: 1 }],
            agent_edits: 1,
            agent_commits: 1,
            trunk_commits: 1,
            crashes: 1,
            expect: ev::MERGE_COMMITTED | ev::RECOVERED_POST_CAS | ev::RECOVERED_PRE_CAS,
            ..ProtocolModel::new(2)
        }
    }

    /// [`fast_merge_crash_recover_racing_trunk`] for `--into <change>`.
    pub fn fast_merge_crash_recover_racing_trunk_into_branch() -> ProtocolModel {
        ProtocolModel {
            procs: vec![ProcSpec::Merge {
                src: 0,
                into_branch_only: true,
            }],
            ..fast_merge_crash_recover_racing_trunk()
        }
    }

    /// Apply a mutation to a configuration.
    pub fn mutated(mut m: ProtocolModel, mutation: Mutation) -> ProtocolModel {
        m.mutation = mutation;
        m.expect = 0;
        m
    }
}

#[cfg(test)]
#[allow(clippy::all, clippy::pedantic, clippy::nursery)]
mod tests {
    use super::*;

    #[test]
    fn merge3_propagates_theirs_deletions() {
        let base = [0b011, 0];
        let ours = [0b111, 0b1];
        let theirs = [0b001, 0];
        assert_eq!(merge3(&base, &ours, &theirs), [0b101, 0b1]);
    }

    #[test]
    fn merge_base_is_fork_point() {
        let m = ProtocolModel::new(1);
        let mut s = m.initial_state();
        let a = s.mk_commit([1, 0], 0, None);
        let b = s.mk_commit([1, 2], a, None);
        let c = s.mk_commit([5, 0], a, None);
        assert_eq!(s.merge_base(b, c), a);
        assert!(s.is_strict_ancestor(a, b));
        assert!(!s.is_ancestor_or_eq(b, c));
    }

    #[test]
    fn ff_absorb_happy_path_updates_the_source_and_leaves_the_other_alone() {
        // SiblingBehind: ws1 and ws2 at c0, epoch c1; trunk commit on path 1;
        // merge ws1, which has a commit.
        let m = ProtocolModel {
            init: InitShape::SiblingBehind,
            procs: vec![ProcSpec::Merge {
                src: 1,
                into_branch_only: false,
            }],
            trunk_commits: 1,
            ..ProtocolModel::new(3)
        };
        let mut s = m.initial_state();
        let other = s.ws[2].clone();
        for action in [
            Action::TrunkCommit(1),
            Action::Edit { ws: 1, path: 0 },
            Action::AgentCommit(1),
        ] {
            s = m.next_state(&s, action).unwrap();
        }
        let branch = s.branch;
        let work = s.ws[1].wt;
        for _ in 0..3 {
            s = m.next_state(&s, Action::Step(0)).unwrap(); // lock, judge, write epoch
        }
        assert_eq!(s.epoch, branch);
        assert_eq!(s.ws_lock[1], Some(0));
        for _ in 0..3 {
            s = m.next_state(&s, Action::Step(0)).unwrap(); // files, HEAD, epoch ref
        }
        assert_eq!(s.procs[0].pc, Pc::MPrepare);
        assert_eq!(s.ws_lock[1], None);
        assert_eq!(s.ws[1].base, branch);
        assert_eq!(s.commits[s.ws[1].head as usize].parents[0], Some(branch));
        assert!(tree_subset(&work, &s.ws[1].wt));
        assert!(tree_subset(s.tree(branch), &s.ws[1].wt));
        assert_eq!(s.ws[2], other);
        assert!(!s.others_touched);
    }
}
