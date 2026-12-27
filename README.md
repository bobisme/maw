# maw: Multi-Agent Workspaces

`maw` is a coordination layer for teams running many coding agents in parallel on one repo.
It gives each agent an isolated workspace, tracks agent lifecycle in Manifold metadata, and merges work back deterministically.

![maw](images/maw-embed.jpg)

## Why maw is awesome

- **Agent-native UX**: agents get directories, files, and JSON output -- not VCS ceremony.
- **Parallel by default**: each agent works in `ws/<name>/` without stepping on others.
- **Deterministic merge flow**: merge outcomes are based on epoch + workspace patch sets, with predictable conflict surfaces.
- **Operational safety**: repairable repo state, health checks (`maw doctor`), and explicit recovery paths.
- **Git-compatible mainline**: normal `git log`, `git bisect`, and remote workflows still work.
- **Zero-loss merge**: snapshot-rebase-replay preserves uncommitted work in the default workspace during merge -- no silent data loss.
- **Formal verification**: merge algebra proven correct with Kani bounded model checking; protocol state machine verified with Stateright.
- **Deterministic simulation testing**: seeded DST harness replays multi-agent merge scenarios with invariant oracles checking all guarantees every trace.
- **AST-aware conflict detection**: tree-sitter powered semantic analysis for Rust, Python, TypeScript, JavaScript, and Go reduces false-positive conflicts.
- **Crash-resilient recovery**: `maw ws recover --search` finds and restores snapshots, dangling refs, and destroyed workspaces. Every destructive operation leaves a recovery anchor.
- **Persistent workspaces**: long-lived agent workspaces survive epoch advances via `maw ws advance`, merging uncommitted work onto the new epoch file by file and reporting what conflicts.
- **Machine-readable everything**: `--format json` on every command. Agents parse structured output, humans get pretty tables -- same data, different rendering.

## Why better than raw git worktrees

Git worktrees are a strong primitive; `maw` adds the missing orchestration layer:

- **Workspace lifecycle**: create/list/status/merge/destroy/restore/undo with consistent semantics.
- **Staleness and sync model**: a merge never touches the workspaces that are not part of it. Each takes main's changes when its agent wants them, and is told on every command if it conflicts with main.
- **Structured merge diagnostics**: conflict reporting and machine-readable merge/status output.
- **Policy and guardrails**: safer defaults around merge/destroy/push/release workflows.
- **Automation hooks**: `maw exec`, AGENTS scaffolding, and workflow commands designed for agent toolchains.

## Why better than jj workspaces (for this use-case)

`maw` moved to Manifold + git worktrees because agent concurrency needs isolation more than shared global state:

- **No shared op-log contention**: one agent's status/metadata update does not fork global workspace state.
- **Reduced opfork/divergence failure modes**: far fewer global consistency edge cases under high parallelism.
- **Simpler mental model for agents**: workspace directories with git semantics, no jj-specific recovery knowledge required.
- **Migration and repair tooling**: idempotent `maw init` plus `maw doctor` checks for broken/stale workspace registration states.

## The math and algorithms behind Manifold

Manifold's design (see `notes/manifold-v2.md`) treats workspace state as algebraic data, not ad-hoc shell state:

- **Workspace state model**: `WorkspaceState = base_epoch + PatchSet`.
- **PatchSet join semantics**: patch sets over a shared epoch form a deterministic merge reduction by path.
- **Epoch advancement transaction**: merge computes a candidate result, validates it, then advances `refs/manifold/epoch/current` atomically.
- **Per-workspace operation logs**: single-writer causal histories instead of a single shared mutable op DAG.
- **Structured conflicts**: conflict records are data (with optional AST/semantic metadata), not only text markers.

The practical effect: merge cost and conflict analysis scale with touched paths/conflict set, not the entire repo size or total workspace count.

### Verified properties

The merge algebra and protocol aren't just specified -- they're machine-checked:

- **Kani bounded proofs** (`src/merge/kani_proofs.rs`): 13 harnesses verify `classify_shared_path` correctness -- every pair of file operations produces the right merge action. An additional 11 harnesses verify `resolve_entries` algebra properties (commutativity, associativity, idempotence) behind the `kani-slow` feature gate.
- **Stateright model checking** (`crates/maw-assurance/tests/formal_model.rs`): a content-tracking model of the multi-process protocol — `ws merge` (FF-absorb, update of the sources, PREPARE → BUILD → VALIDATE → COMMIT → CLEANUP), `ws sync`, `ws destroy`, auto-sync, `doctor --repair`, concurrent agent edits/commits, crashes and the epoch/workspace locks — is explored exhaustively for no-lost-work, no-silent-revert, workspace coherence, other workspaces left alone, commit atomicity, journal coherence, epoch monotonicity and deadlock freedom. Every property has a mutation test proving it catches its bug class (`just formal-fast`; deep configs via `just formal-check`).
- **Deterministic simulation testing**: seeded DST harness replays multi-agent merge traces with invariant oracles checking guarantees G1-G6 (epoch monotonicity, rewrite no-loss, no phantom files, destructive gate, merge atomicity, recovery completeness) on every step.

### Running deterministic simulation

- Repo DST sweeps:
  - `just sim-run-print workflow 12 14`
  - `just sim-run-print action 12 14`
  - `just sim-run-print all 12 14`
- Single-seed replay:
  - `just sim-replay-workflow <seed>`
  - `just sim-replay-action <seed> <prefix>`
  - `just sim-replay-bundle /tmp/maw-dst-artifacts/<harness>/seed-.../bundle.json`
- Failing action-sequence minimization:
  - `just sim-shrink <seed> <prefix>`
  - `just sim-shrink-bundle /tmp/maw-dst-artifacts/action-workflow-dst/seed-.../bundle.json`
- Bundle inspection:
  - `just sim-inspect /tmp/maw-dst-artifacts/<harness>/seed-.../bundle.json`
  - `just sim-inspect-latest`
  - `just sim-inspect-latest-harness workflow-dst`
  - `just sim-open-latest`
  - `just sim-open-latest-harness action-workflow-dst`
- Advanced usage:
  - `python3 scripts/dst.py run --harness all --seeds 12 --steps 14 --format json --print-only`
  - `python3 scripts/dst.py inspect --latest --format json`
  - `python3 scripts/dst.py open-latest --harness workflow-dst`
- Bones-level protocol simulation stays separate:
  - `bn dev sim run --seeds 100 --format pretty`
  - `bn dev sim replay --seed <seed> --format pretty`

Both DST harnesses write replay artifacts under `/tmp/maw-dst-artifacts` by default, and CI uploads that directory as `maw-dst-artifacts` for seeded sweep jobs.

## Install

```bash
cargo install maw-workspaces
```

Or from source:

```bash
cargo install --git https://github.com/bobisme/maw
```

Requires Git 2.40+.

## Quick Start

```bash
# In your repo root
maw init
maw doctor

# Optional: scaffold AGENTS guidance
maw agents init

# Create one workspace per agent
maw ws create agent-1
maw ws create agent-2

# Run commands in each workspace
maw exec agent-1 -- cargo test
maw exec agent-2 -- git status

# Inspect and merge when ready
maw ws status
maw ws merge agent-1 agent-2 --destroy
maw push
```

## Typical multi-agent workflow

1. Lead initializes/validates repo with `maw init` + `maw doctor`.
2. Lead creates workspaces for each agent (`maw ws create <name>`).
3. Agents edit files only inside their workspace paths.
4. Agents run tools via `maw exec <name> -- <cmd>`.
5. Lead monitors progress with `maw ws status` / `maw status`.
6. Lead merges completed workspaces with `maw ws merge ... --destroy`. The other workspaces stay as they are; the output names those that conflict with main now.
7. Lead pushes with `maw push` (or `maw push --advance` when needed).
8. Lead tags release with `maw release vX.Y.Z`.

## Core commands

| Command                              | Description                                        |
| ------------------------------------ | -------------------------------------------------- |
| `maw ws create <name>`               | Create isolated workspace for an agent             |
| `maw ws list`                        | List all workspaces with staleness and commit info |
| `maw ws status`                      | Show workspace health, staleness, and conflicts    |
| `maw ws diff <name> [--against ...]` | Compare workspace changes (summary/patch/json)     |
| `maw exec <name> -- <cmd>`           | Run any command inside a workspace                 |
| `maw ws merge <a> <b> [--destroy]`   | Merge one or more workspaces into default          |
| `maw ws destroy <name>`              | Remove a workspace (leaves recovery anchor)        |
| `maw ws restore <name>`              | Restore a previously destroyed workspace           |
| `maw ws sync`                        | Sync stale workspace to current epoch              |
| `maw ws sync <name> --undo`          | Take a workspace back to before its last sync      |
| `maw ws advance <name>`              | Rebase persistent workspace onto new epoch         |
| `maw ws conflicts <name>`            | Inspect merge conflicts before resolving           |
| `maw ws overlap <a> <b>`             | Check file overlap between workspaces              |
| `maw ws history <name>`              | View workspace operation history                   |
| `maw ws undo <name>`                 | Undo local workspace changes                       |
| `maw ws recover [--search]`          | Find and restore lost snapshots and workspaces     |
| `maw init`                           | Initialize/repair Manifold repo state              |
| `maw doctor`                         | Validate repo/tool health and migration state      |
| `maw status`                         | Quick repo + workspace summary                     |
| `maw push [--advance]`               | Push configured branch to remote                   |
| `maw release <tag>`                  | Push and tag a release                             |
| `maw agents init`                    | Add maw instructions to AGENTS.md                  |

## Configuration

Create `.maw.toml` in repo root (or `ws/default/.maw.toml`) to customize behavior.

### Auto-resolve conflict-prone paths from main

```toml
[merge]
auto_resolve_from_main = [
  ".beads/**",
]
```

### AST-aware semantic conflict diagnostics (tree-sitter)

```toml
[merge.ast]
languages = ["rust", "python", "typescript", "javascript", "go"]
packs = ["core"]
semantic_false_positive_budget_pct = 5
semantic_min_confidence = 70
```

## Git LFS

maw is natively LFS-aware — no `git` or `git-lfs` subprocess is spawned in the LFS code path, and everything stays interoperable with `git-lfs` on disk.

**What maw does automatically:**
- **Checkout smudge**: `maw ws create/sync/advance/merge` leaves real binary content on disk for any path matching `filter=lfs` in `.gitattributes`. Missing objects leave the pointer with a warning — checkout never fails.
- **Commit clean**: `maw ws merge` writes a pointer blob to git and stores the real bytes in `.git/lfs/objects/` for LFS-tracked paths.
- **Push upload**: `maw push` uploads new LFS objects to the remote's batch endpoint before pushing refs.

**What you still use `git-lfs` for:**
- `git lfs pull` to populate `.git/lfs/objects/` from a remote before maw's smudge needs it.
- `git lfs prune`, `git lfs locks`, `git lfs ls-files`, `git lfs fsck` — all work normally.
- Configuring filters on fresh clones via `git lfs install`.

**Config keys:**
| Key | Default | Purpose |
|---|---|---|
| `lfs.push_before_git_push` | `true` | Upload LFS objects before `maw push`. Set to `false` if you rely on git-lfs's pre-push hook. |

**Credentials** for the batch API are resolved from:
1. `MAW_LFS_USERNAME` / `MAW_LFS_PASSWORD` environment variables (all hosts).
2. `~/.netrc` entries matching the LFS server host.

**Migration.** If you upgraded from an older maw and your workspaces contain LFS pointer stubs (files with `version https://git-lfs.github.com/spec/v1` as their content): run `maw doctor` to spot them, then `maw ws sync <name>` on each affected workspace to re-smudge. If an object isn't in the local store, `git lfs pull` once beforehand.
