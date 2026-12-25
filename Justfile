# -----------------------------------------------------------------------------
# CI lane-wiring convention (bn-1n2b).
#
# GOAL: it must be impossible for a defined CI *gate* recipe to silently stop
# running. bn-1nmh: the `--features bench` build rotted for a full release
# cycle because no workflow compiled it. The SAME day we found
# `sg1-assurance-clippy` had the identical defect — defined, commented as
# "a dedicated gate", wired into NO workflow.
#
# CONVENTION: any Justfile recipe whose name matches `*-clippy` or `*-check`
# (a hyphenated suffix — bare `clippy`/`check` don't count, see below) is a
# "gate recipe" and MUST be either:
#   (a) referenced by `just <recipe-name>` from at least one file under
#       `.github/workflows/*.yml` ("wired"), OR
#   (b) opted out with a `# ci: local-only` marker comment directly above
#       the recipe, with a one-line reason ("local-only-marked").
#
# tests/ci_lane_wiring.rs enforces this via textual grep — it fails and
# NAMES the offending recipe if a `*-clippy`/`*-check` recipe is neither
# wired nor marked ("orphan").
#
# Why the narrow `*-clippy`/`*-check` suffix (not bare `clippy`/`check`/
# `test`/`build`/...): this repo intentionally has NO general build+test+
# lint CI workflow (see dst.yml/dst-faithful.yml/publish.yml — only DST,
# faithful-binary clippy, and crates.io publish are automated; `just check`
# is a LOCAL pre-merge convention run by developers/workers, not a CI job).
# The convention targets the class of bug bn-1nmh found: a feature-gated
# lint pass that LOOKS like a CI gate (dedicated recipe, "gate" language in
# its own comment) but was never actually wired in.
default:
  just --list

build:
  cargo build --release

fmt:
  cargo fmt --all

# ci: local-only — no general CI workflow runs `cargo fmt --check` today (see
# the lane-wiring convention note above); formatting is enforced by local
# `just check` / worker discipline, not automation. bn-1n2b audit found this
# gap; wiring a real fmt-check workflow step is a reasonable follow-up but is
# out of scope for the lane-wiring bones (which target the bn-1nmh-shaped
# "defined gate, never runs" defect, not "add new CI").
fmt-check:
  cargo fmt --all -- --check

clippy:
  cargo clippy --workspace --all-targets -- -D warnings

# build-bin: build the maw-cli DEBUG binary that maw_bin()-based integration
# tests exec (target/debug/maw). MUST run before `cargo test`: `cargo clippy`
# (run earlier in `check`) updates cargo's fingerprint for maw-cli WITHOUT
# relinking the binary, so a bare `cargo test` can exec a STALE target/debug/maw
# and silently MASK behavior regressions (bn-8nm6). `cargo build -p maw-cli`
# reliably relinks it.
build-bin:
  cargo build -p maw-cli

# bn-1q7x: `cargo test` above only runs the root `maw-workspaces` package —
# crates/maw-cli/tests/ (undo_cli.rs from bn-117s, epoch_lock_cli.rs from
# bn-13rc) and the maw-cli lib unit tests never ran in `just check` or CI.
# Extending the recipe (vs. relocating the two integration files to the root
# tests/ dir) covers every FUTURE maw-cli test automatically, not just these
# two — same silent-rot class as bn-1nmh/bn-1n2b.
#
# History: wiring this in surfaced a ~20-30% flaky-under-parallel failure in the
# flock unit tests (epoch_lock.rs, workspace/sync/lock.rs), so the recipe used
# `--test-threads=1` as a crutch. bn-1d22 found the root cause: it is NOT a lock
# bug and NOT env/timing — it is fd inheritance across fork(). A sibling test's
# `Command::spawn` dup()s every open fd (including a lock test's flock'd
# lockfile) across fork; BSD `flock` locks live on the shared open file
# description, so a just-released lock reads as still-held until the child execs
# (O_CLOEXEC) microseconds later. The perturbation is one-directional (a stray
# fork can only make a free lock momentarily look held), so the tests now let
# their post-release "should be free / should re-acquire" observations settle
# while keeping the "must fail while held" assertions immediate. With that fix
# the suite is clean at default parallelism (55+ consecutive green runs, incl.
# --test-threads=32 stress), so the crutch is gone and parallel testing restored.
test: build-bin
  cargo test
  cargo test -p maw-cli
  # bn-36chi: the op-stream digest pins (soak/production/default profiles)
  # live here and no gate ran them.
  cargo test -p maw-scenario

install:
  cargo install --locked --path crates/maw-cli

# Assurance CI gates

# dst-fast: 256 seeded DST traces per PR (<60s), and random histories of a
# workspace that merges main by itself, judged by the replay oracle (bn-1f3ga;
# knobs: REPLAY_SEEDS, REPLAY_FIRST_SEED)
dst-fast: build-bin
  cargo test --features assurance --test replay_oracle_bn_1f3ga -- random_replays
  cargo test --features assurance --test dst_harness -- --ignored dst_g1 dst_g2 dst_g3 dst_g4 dst_determinism

# formal-check: Stateright model checking — every config, including the
# #[ignore]d deep ones (release build; ~40M states, ~7s). Wired into
# .github/workflows/verify.yml (bn-86hd) and `just verify`; still part of the
# pre-release checklist (notes/assurance/completion-summary.md).
formal-check:
  cargo test --release -p maw-assurance --features stateright --lib --test formal_model -- --include-ignored

# formal-fast: gate-sized Stateright protocol model check (bn-3ppf). Runs the
# fast green configs, every mutation test (each property must still catch its
# bug class) and the pinned residual races. ~30s CPU total, <2s wall on a
# many-core box. Intended for the `verify` gate; not part of `check`.
formal-fast:
  cargo test -p maw-assurance --features stateright --lib --test formal_model

# contract-drift: doc/code consistency checks
contract-drift:
  cargo test --test contract_drift

# dst-nightly: 10k+ traces (nightly, ~15-30 min)
dst-nightly:
  cargo test --features assurance --test dst_harness -- --ignored dst_nightly --nocapture

# incident-replay: replay failing traces from corpus
incident-replay:
  cargo test --features assurance --test dst_harness -- --ignored incident_replay

# kani-fast: every Kani harness except the kani-slow resolve_entries proofs
# (root crate ~1 min; maw-core ~2 min as of bn-2l63). Root crate: classify_shared_path merge-algebra proofs (needs
# --no-default-features: tree-sitter/otel C deps do not build under Kani).
# maw-core / maw-lfs: path-predicate and codec harnesses (bn-2ws4 children).
# A crate with zero #[kani::proof] harnesses exits 0 ("No proof harnesses"),
# so the per-crate lines are safe before those harnesses land. When adding
# Kani harnesses to another crate, add a `cargo kani -p <crate>` line here
# AND to kani-full.
# Wired into .github/workflows/verify.yml (bn-86hd).
kani-fast:
  cargo kani --no-default-features
  cargo kani -p maw-core
  cargo kani -p maw-lfs

# kani-full: all Kani proofs including resolve_entries (~49 min)
kani-full:
  cargo kani --no-default-features --features kani-slow
  cargo kani -p maw-core
  cargo kani -p maw-lfs

# nodefault-check: the root crate must build + lint cleanly with
# --no-default-features (no ast-merge, no otel). kani-fast depends on this
# build; it rotted silently once (bn-86hd: 13 errors in build_phase.rs), so
# it is part of `just check` and wired into verify.yml.
nodefault-check:
  cargo clippy --no-default-features --all-targets -- -D warnings

# failpoint-tests: the `#[cfg(feature = "failpoints")]` integration tests in
# crates/maw-cli/tests (crash/recovery/fallback: bn-1eg2u, bn-1dlkd, bn-3jqfk,
# bn-2ds48, bn-15fzo, recover_front_door_bn_2nhl's verbatim restore, ...) and
# maw-core's failpoint registry tests. `just test` builds without the feature,
# so nothing ran them and they rotted (bn-36chi). Own target dir: the feature
# changes the `maw` binary, and sharing target/ would make the plain suite
# rebuild (and, until rebuilt, test a failpoints binary). ~40 s warm.
failpoint-tests:
  CARGO_TARGET_DIR=target/failpoints-lane cargo test -p maw-cli --features failpoints
  CARGO_TARGET_DIR=target/failpoints-lane cargo test -p maw-core --features failpoints

# proptests: merge determinism + pushout property tests (src/merge/
# determinism_tests.rs, pushout_tests.rs), gated behind the `proptests`
# feature so the default `cargo test` stays fast. Part of `just check`
# (bn-86hd: previously nothing enabled the feature, so they never ran).
proptests:
  cargo test --lib --features proptests -- merge::determinism_tests merge::pushout_tests merge::resolution_choice_tests

# verify: formal/property gates — proptests + Kani (fast tier) + Stateright.
# Needs `cargo kani` installed (cargo install --locked kani-verifier &&
# cargo kani setup). CI runs the same set in .github/workflows/verify.yml.
verify: proptests kani-fast formal-check

# All assurance gates combined
# bn-2zubk: sg1-assurance-clippy is part of check so the local gate lints the
# same feature builds as CI (dst-faithful.yml) — pre.17 went RED on main from
# model.rs lints no local gate ran.
check: fmt-check clippy sg1-assurance-clippy nodefault-check test failpoint-tests proptests dst-fast formal-fast contract-drift

coverage:
  cargo llvm-cov

# Repo-local deterministic simulation workflows
sim-run harness='all' seeds='12' steps='14':
  python3 scripts/dst.py run --harness {{harness}} --seeds {{seeds}} --steps {{steps}}

sim-run-print harness='all' seeds='12' steps='14':
  python3 scripts/dst.py run --harness {{harness}} --seeds {{seeds}} --steps {{steps}} --print-only

sim-replay-workflow seed:
  python3 scripts/dst.py replay --harness workflow --seed {{seed}} --print-only

sim-replay-action seed steps:
  python3 scripts/dst.py replay --harness action --seed {{seed}} --steps {{steps}} --print-only

sim-replay-bundle bundle:
  python3 scripts/dst.py replay --bundle {{bundle}} --print-only

sim-shrink seed max_steps:
  python3 scripts/dst.py shrink --seed {{seed}} --max-steps {{max_steps}} --print-only

sim-shrink-bundle bundle:
  python3 scripts/dst.py shrink --bundle {{bundle}} --print-only

sim-inspect bundle:
  python3 scripts/dst.py inspect {{bundle}}

sim-inspect-latest:
  python3 scripts/dst.py inspect --latest

sim-inspect-latest-harness harness:
  python3 scripts/dst.py inspect --latest --harness {{harness}}

sim-open-latest:
  python3 scripts/dst.py open-latest

sim-open-latest-harness harness:
  python3 scripts/dst.py open-latest --harness {{harness}}

# -----------------------------------------------------------------------------
# SG1 DST gates (bn-1gp4, T1.7) — wire the assurance crate's in-proc +
# shrinker + scenario substrate into CI on top of the legacy `sim-*`
# recipes above. The legacy recipes stay (they still exercise the
# pre-ScenarioPlan harness families in tests/workflow_dst.rs +
# tests/action_workflow_dst.rs); the recipes below are the NEW
# release-gate path per `notes/sg1-dst-architecture.md` §7.
#
# Recipes are prefixed `sg1-` to avoid colliding with the pre-existing
# `dst-fast`/`dst-nightly`/`incident-replay` recipes that belong to the
# legacy `tests/dst_harness.rs` harness.

# sg1-production-tier: production-code DST tier (bn-2byw step 2, incr 1).
# Drives the REAL `maw` binary over a seed-generated op stream and runs the
# SG1 oracles (Oracle A no-work-lost + Oracle B state-coherence) after every
# op — statistical coverage of PRODUCTION code, complementing the in-proc soak.
# Knobs: DST_TRACES (seeds, default 16), DST_STEPS (steps/seed, default 12).
sg1-production-tier:
  cargo test --features assurance --test dst_production_tier -- --nocapture

# sg1-production-tier-faults: the FAULTED production-code DST tier (bn-2byw).
# Same seed-generated op streams as sg1-production-tier, but every step the
# generator marks with a `FaultSpec::Failpoint` is executed via a
# `--features failpoints` `maw` binary with `MAW_FP=<name>=abort`, crashing the
# op mid-flight (the realistic "mid-op kill"). After EVERY op the SG1 oracles
# judge the post-crash repo: maw's merge-state recovery must keep it coherent
# and lose no committed work. A violation here is a candidate REAL maw bug.
#
# The faulted test is `#[ignore]`d so the default gate (`just check`) never pays
# its cold failpoints-binary build / per-op crashing processes; it runs only
# here via `--ignored`. The test builds + locates its own failpoints-enabled
# `maw` (separate target dir), so the recipe needs no `--features failpoints`.
# Knobs: DST_TRACES (seeds, default 16), DST_STEPS (steps/seed, default 24 —
# the same green window as sg1-production-tier, so any violation is fault-induced).
# bn-1jfui: the tier runs on BOTH layouts (consolidated = the `maw init`
# default, plus legacy v2); odd seeds configure a passing [merge.validation]
# so VALIDATE-phase sites are live; DST_DIRTY_TRUNK_CRASH_PCT (default 80)
# biases dirty-trunk merges towards a crash in the target update (faults only,
# ops unchanged). bn_1jfui_* proves SubprocFault's real SIGKILL lands AT the
# commit- and prepare-phase sites.
# bn-1sbjf: handled error-style sites (FP_UPDATE_DEFAULT_BEFORE_SNAPSHOT) are
# armed with `=error` instead of `=abort`; the targeted bn_1sbjf_* plans prove
# the harness reaches both target-update windows and judges their recovery.
sg1-production-tier-faults:
  cargo test --features assurance --test dst_production_tier \
    dst_production_tier_survives_faults -- --ignored --nocapture
  cargo test --features assurance --test dst_production_tier \
    bn_1sbjf_ -- --ignored --nocapture
  cargo test --features assurance --test dst_production_tier \
    bn_2zubk_ -- --ignored --nocapture
  cargo test --features assurance --test dst_production_tier \
    bn_1jfui_ -- --ignored --nocapture
  cargo test --features assurance --test dst_production_tier \
    bn_1ldwy_ -- --ignored --nocapture

# sg1-per-commit: bounded SG1 sweep — corpus replay + small random
# budget (default 64 seeds × 32 steps). Hard wall-clock cap 8 min.
# Hard-fails on ANY oracle violation (release-blocking).
# Invoked by `.github/workflows/dst.yml` per-commit job.
sg1-per-commit:
  cargo test -p maw-assurance --features oracles --test sg1_dst -- --nocapture

# sg1-per-commit-smoke: the planted-violation sanity check — must RED.
# CI runs this once per workflow as a self-test to prove "the gate
# actually turns red when something is wrong". If this ever passes
# silently, the gate is broken and v1.0 cannot ship.
# bn-25pac: 8 seeds x 24 steps (was 4 x 12). Once in-proc destroys really
# destroy (with recovery pins), most short plans leave no surviving
# unpinned work for the WorkLoss plant to lose; 8 x 24 trips 3 of 8 seeds.
# bn-1h9ue: the dirty-trunk soak profile spends steps on trunk edits, so
# 8 x 24 tripped only 1 of 8; 16 x 32 trips 3 of 16 (~17 s).
# Only ORACLE verdicts satisfy the smoke — a HarnessError fails it.
sg1-per-commit-smoke:
  #!/usr/bin/env bash
  set -u
  SG1_PLANT_VIOLATION=1 SG1_PER_COMMIT_SEEDS=16 SG1_PER_COMMIT_STEPS=32 \
    cargo test -p maw-assurance --features oracles --test sg1_dst \
    sg1_per_commit_random_budget -- --exact --nocapture
  rc=$?
  if [ $rc -ne 0 ]; then
    echo ""
    echo "ERROR: SG1 planted-violation smoke exited non-zero (rc=$rc)."
    echo "       Either the harness itself is broken OR the plant tripped"
    echo "       AND the test assertion fired — read the output above."
    exit $rc
  fi
  echo ""
  echo "SG1 planted-violation smoke OK (gate tripped on the planted defect)."

# sg1-nightly: long soak — large seed budget (default 100k × 64 steps).
# Failing seeds auto-shrink; bundle.json under DST_ARTIFACT_DIR.
# Invoked by `.github/workflows/dst-soak.yml` cron job.
sg1-nightly:
  cargo test -p maw-assurance --features oracles --test sg1_dst \
    sg1_nightly_soak -- --ignored --nocapture

# sg1-soak-pilot: small-N validation of the soak harness end-to-end
# (T1.9 / bn-6308). Uses the SAME `sg1_nightly_soak` test as the
# full nightly + the published soak campaign, only with `SG1_NIGHTLY_SEEDS`
# turned down to a few-minute local-run budget. The canonical bn-cm63
# seed is exercised on every run (the harness pushes it onto `seeds`
# regardless of N). Use this to verify a green pilot before kicking off
# the multi-day published soak.
#
# Default: 2k seeds × 32 steps ≈ 64k op-steps ≈ few minutes wall in
# release. Override SG1_NIGHTLY_SEEDS / SG1_NIGHTLY_STEPS to retune.
# See notes/sg1-soak-campaign.md for the campaign target + cadence.
sg1-soak-pilot:
  SG1_NIGHTLY_SEEDS=${SG1_NIGHTLY_SEEDS:-2000} \
  SG1_NIGHTLY_STEPS=${SG1_NIGHTLY_STEPS:-32} \
  cargo test --release -p maw-assurance --features oracles --test sg1_dst \
    sg1_nightly_soak -- --ignored --nocapture

# sg1-nightly-faithful: curated faithful (subprocess+SIGKILL) tier —
# replays the bn-cm63 + 2026-02-05 chaos patterns through the real
# `maw` binary built with `--features failpoints`. Today this delegates
# to the existing crash_recovery + destroy_vs_merge_head_ref sweeps;
# T1.5 (bn-263u) will broaden this once the MAW_FP env bridge lands its
# CI seed set. Invoked by `.github/workflows/dst-soak.yml` after sg1-nightly.
sg1-nightly-faithful:
  cargo test --features assurance --test crash_recovery -- --nocapture
  cargo test --features assurance --test destroy_vs_merge_head_ref -- --nocapture

# sg1-faithful-clippy: builds the failpoints variant and runs clippy on
# it so the faithful tier stays buildable. Per bn-2ors, BOTH the default
# (no failpoints) AND the failpoints clippy passes must be -D warnings
# clean. Invoked by `.github/workflows/dst-faithful.yml`.
sg1-faithful-clippy:
  cargo clippy --workspace --all-targets -- -D warnings
  cargo clippy -p maw-cli --features failpoints --all-targets -- -D warnings

# sg1-assurance-clippy: the default `just clippy` only covers default
# features, so the maw-assurance feature build (oracles/stateright + the
# root `assurance` feature) can drift `-D warnings`-dirty unnoticed. The
# bn-2byw production-code DST tier (`tests/dst_production_tier.rs`) runs
# under `--features assurance`, so this recipe keeps BOTH feature-clippy
# passes clean going forward (bn-1r1y).
# bn-2zubk: maw-assurance is linted with `--all-features`, not
# `--features oracles`: `oracles` does not imply `stateright`, so the
# Stateright protocol model (src/model.rs) was never linted here and went
# `-D warnings`-dirty unnoticed. tests/ci_lane_wiring.rs pins this.
sg1-assurance-clippy:
  cargo clippy -p maw-assurance --all-features --all-targets -- -D warnings
  cargo clippy --features assurance --all-targets -- -D warnings

# sg2-bench-clippy: the default `just clippy` only covers default features,
# so the SG2 benchmark-harness crates (maw-bench, maw-bench-sweep,
# maw-bench-metrics, maw-bench-adapters — all gated behind their own
# `bench` feature so the default zero-feature build stays lean) can drift
# `-D warnings`-dirty unnoticed. bn-1nmh: this rotted silently for a whole
# release cycle (a non-exhaustive `Op` match went unnoticed because no CI
# job ever compiled `--features bench`). Invoked by
# `.github/workflows/dst-faithful.yml` so a future missing match arm (or
# any other feature-gated lint regression) fails CI instead of rotting.
sg2-bench-clippy:
  cargo clippy --workspace --all-targets --features bench -- -D warnings

# sg1-faithful-build: produces the failpoints-enabled binary so the
# nightly soak (and any out-of-band chaos campaign) can spawn the real
# maw with `fp!()` call sites live. Default release stays clean &
# zero-overhead — `fp!()` compiles to nothing without the feature.
sg1-faithful-build:
  cargo build -p maw-cli --features failpoints --release

# sg1-faithful-test: run the deterministic-interleaving tests that need the
# `failpoints` feature live — e.g. the FP_REBASE_BEFORE_SETHEAD never-abandon
# CAS guard test (bn-2byw / bn-20sa). These exercise production HEAD-movement
# code with a callback failpoint injecting a concurrent mutation at a precise
# point (spike outcome C). The default `just test` build compiles the FP sites
# out, so these tests only run here.
sg1-faithful-test:
  cargo test -p maw-cli --features failpoints --test '*' -- --nocapture
  cargo test -p maw-cli --features failpoints --lib -- --nocapture

# sg1-materialize-check: the bn-3gba fault-injection acceptance gate for the
# post-materialization `worktree == HEAD` verify + auto-repair (defense for the
# bn-p3m9 corruption class: fresh workspaces materialized with correct
# HEAD/index but stale working-tree blobs).
#
# `MAW_FP=FP_CREATE_AFTER_MATERIALIZE=corrupt:<abs-path>` overwrites one file in
# a fresh workspace AFTER the checkout and BEFORE the verify. The test asserts
# the verify detects it, pins the pre-repair bytes to a recovery ref, repairs
# the file byte-for-byte from HEAD, prints the WARNING, and records the oplog +
# artifact event — plus the two negative controls (a clean create stays silent;
# untracked scratch is never "repaired", i.e. never deleted).
#
# The `corrupt:` failpoint action only exists in the `--features failpoints`
# build, so the default `just check` cannot run this — hence a dedicated gate
# recipe wired into `.github/workflows/dst-faithful.yml` (the workflow that
# already builds the failpoints binary), per the bn-1n2b lane-wiring convention.
# The PURE parts of the same defense (divergence scoping, artifact schema,
# `Corrupt` action semantics) are plain unit tests and DO run in `just check`.
sg1-materialize-check:
  cargo test -p maw-cli --features failpoints --test materialize_verify_bn_3gba -- --nocapture

# sg1-flock-test: the REAL two-`maw`-process flock mutual-exclusion test
# (bn-2byw step 3). Spawns two real `maw ws sync --rebase` processes on the
# same workspace; process 1 holds the per-workspace rebase flock open with
# `MAW_FP=FP_REBASE_BEFORE_SETHEAD=sleep:<ms>` and process 2 must be REFUSED
# with "Another rebase is in progress" — the one cross-process OS-level mutual
# exclusion guarantee the single-process DST model and in-proc soak can't cover.
#
# The test is `#[ignore]`d so the default gate (`just check`) does NOT pay its
# ~3min cold failpoints-binary build; it runs only here via `--ignored`. The
# test builds + locates its own failpoints-enabled `maw` (separate target dir)
# internally, so the recipe does not need `--features failpoints`.
sg1-flock-test:
  cargo test --test flock_mutual_exclusion_bn_2byw -- --ignored --nocapture

# ----------------------------------------------------------------------------
# SG2 — agent-ergonomics benchmark recipes (bn-2jwi). T2.4 / bn-oko4.
# ----------------------------------------------------------------------------

# sg2-report: render the per-arm dominance table over a directory of
# BenchRun JSONs (one .json file per run, produced by maw-bench).
# By the bone (bn-oko4) + the pre-reg §4 the table NEVER contains a
# composite score; correctness and efficiency are printed as separate
# axes and the reader composes their own dominance verdict.
#
#   just sg2-report <artifact-dir>           # per-run table only
#   just sg2-report <artifact-dir> --median  # add per-arm median rows
sg2-report dir *flags:
  cargo run --quiet -p maw-bench-metrics --features bench --bin sg2-report -- {{dir}} {{flags}}

# sg2-sweep-pilot: drive the condition-spectrum sweep harness end-to-end
# under MockAgent + NoopSubstrate (no spend, no network). 2 cells x 3
# substrates x 3 seeds = 18 BenchRuns; aggregates them; prints the
# spectrum table + crossover doc scaffold. T2.6 / bn-3l1f.
#
# Per pre-reg §3.1 Pilot rule: this is HARNESS-ONLY data. Output MUST
# NOT be used to set bars or support publication claims; the recipe
# exists to confirm the pipeline writes/aggregates/renders end-to-end.
# The real condition-spectrum campaign is a downstream calendar
# artifact (real-LLM, ~$100s of tokens) — invoked by the lead, not by
# this recipe.
#
#   just sg2-sweep-pilot              # tempdir under /tmp
#   just sg2-sweep-pilot <dir>        # explicit artifact dir
sg2-sweep-pilot dir='':
  cargo run --quiet -p maw-bench-sweep --features bench --bin sg2-sweep-pilot -- {{dir}}

# sg2-sweep-real: real-LLM variant of the sweep pilot (bn-1h4b).
# Drives ONE arm (default: maw, current v2 ws/ layout) with
# `--real-llm` + ClaudeBackend. Cheap by default (`n=3` seeds per cell).
#
# REQUIRES:
#   - cargo features `bench,claude-backend` (this recipe passes them).
#   - MAW_BENCH_ALLOW_REAL_LLM=1 in env (bn-3kxq runtime guard;
#     the binary refuses real dispatch without it).
#   - `claude` on $PATH with valid auth (OAuth keychain or
#     ANTHROPIC_API_KEY).
#
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-real                          # n=3, maw arm, sonnet
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-real n=5                      # bigger N
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-real n=3 arm=jj               # different arm
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-real n=3 arm=maw model=haiku  # cross-model spot-check (bn-3w0c)
#
# `model=` is a bn-3w0c spot-check tool; the SP3 default stays sonnet.
# Each invocation uses ONE model — cross-model comparison runs as
# SEPARATE side-by-side campaigns (NOT a sweep axis; see
# notes/sg2-benchmark-preregistration.md §8.6).
sg2-sweep-real n='3' arm='maw' model='' dir='':
  cargo run --quiet -p maw-bench-sweep --features bench,claude-backend --bin sg2-sweep-pilot -- \
    --real-llm --substrate={{arm}} --n={{n}} {{ if model == '' { '' } else { '--model=' + model } }} {{dir}}

# sg2-sweep-spectrum: full §5.1 10-cell spectrum sweep (bn-205s).
# Drives the spectrum_grid (5 T0 cells across C0..C4 + 5 T1..T5 chaos
# overlays at C2) via the real-LLM path. Defaults: n=10 seeds/cell
# (pre-reg §6.1 headline N), arm=maw. Use this for the calendar
# eval-blast after bn-205s lands.
#
# REQUIRES:
#   - cargo features `bench,claude-backend` (this recipe passes them).
#   - MAW_BENCH_ALLOW_REAL_LLM=1 in env (bn-3kxq runtime guard).
#   - `claude` on $PATH with valid auth.
#
# Cost note: spectrum has 5× the cells of pilot; at default n=10 this
# is ~50× the spend of `just sg2-sweep-real n=3`. Size your budget.
#
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-spectrum            # n=10, maw arm
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-spectrum n=3        # smoke
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg2-sweep-spectrum n=20 arm=jj
sg2-sweep-spectrum n='10' arm='maw' dir='':
  cargo run --quiet -p maw-bench-sweep --features bench,claude-backend --bin sg2-sweep-pilot -- \
    --grid=spectrum --real-llm --substrate={{arm}} --n={{n}} {{dir}}

# sg2-friction-list: reduce a directory of BenchRun JSONs into the
# prioritized maw friction list (SG4's input). T2.8 / bn-u9iy.
#
# Output: pretty-JSON FrictionList on stdout (the SG4 input format);
# Markdown preview on stderr (the human-readable peer).
#
# Per pre-reg §3.1 Pilot rule: pilot-run numbers are HARNESS-ONLY and
# the Markdown stamps an explicit TEMPLATE banner. The real friction
# list lands when the publication-grade campaign artifacts are reduced.
#
#   just sg2-friction-list <artifact-dir>
sg2-friction-list dir:
  cargo run --quiet -p maw-bench-metrics --features bench --bin sg2-friction-list -- {{dir}}

# sg2-friction-list-pilot: end-to-end pilot for T2.8. Runs the T2.6
# sweep pilot to produce BenchRun JSONs, then reduces them into a
# FrictionList + Markdown scaffold. Asserts the ranking is well-formed
# (sort DESC by total_cost), the unattributed bucket is surfaced, and
# the doc has the expected sections. T2.8 / bn-u9iy.
#
# Per pre-reg §3.1: harness-only data; the Markdown carries the
# TEMPLATE banner so a reader cannot mistake it for publication.
sg2-friction-list-pilot:
  #!/usr/bin/env bash
  set -euo pipefail
  PILOT_DIR="${TMPDIR:-/tmp}/sg2-friction-list-pilot-$$"
  rm -rf "$PILOT_DIR"
  mkdir -p "$PILOT_DIR"
  echo "sg2-friction-list-pilot: artifact dir = $PILOT_DIR"
  # Stage 1: real T2.6 sweep pilot (MockAgent → clean transcripts).
  # Exercises the read-recursive BenchRun path; expected outcome is
  # an empty friction list (the MockAgent doesn't plant friction).
  cargo run --quiet -p maw-bench-sweep --features bench --bin sg2-sweep-pilot -- "$PILOT_DIR" >/dev/null
  RUN_COUNT=$(find "$PILOT_DIR" -name '*.json' | wc -l)
  echo "sg2-friction-list-pilot: BenchRun count = $RUN_COUNT"
  cargo run --quiet -p maw-bench-metrics --features bench --bin sg2-friction-list -- \
    "$PILOT_DIR" \
    --out-json "$PILOT_DIR/friction-list-from-sweep.json" \
    --out-md "$PILOT_DIR/friction-list-from-sweep.md"
  # Stage 2: synthetic-demo with planted clusters so the doc scaffold
  # surfaces non-trivial rows (the publication path will replace this
  # with real-campaign data — the TEMPLATE banner makes the
  # provenance unambiguous).
  cargo run --quiet -p maw-bench-metrics --features bench --bin sg2-friction-list -- \
    --synthetic-demo \
    --out-json "$PILOT_DIR/friction-list.json" \
    --out-md "$PILOT_DIR/friction-list.md"
  echo ""
  echo "----- friction-list.md (synthetic-demo, head) -----"
  head -60 "$PILOT_DIR/friction-list.md"
  echo "----- end head -----"
  # Smoke assertions on the rendered doc.
  grep -q "TEMPLATE" "$PILOT_DIR/friction-list.md"
  grep -q "## Unattributed bucket" "$PILOT_DIR/friction-list.md"
  grep -q "## SG4 handoff" "$PILOT_DIR/friction-list.md"
  grep -q "## #1 — " "$PILOT_DIR/friction-list.md"
  # Ranking well-formed: rank 1 has the largest total_cost.
  python3 -c "import json; d=json.load(open('$PILOT_DIR/friction-list.json')); \
    assert d['schema_version']==1, d; \
    assert 'ranked_clusters' in d and len(d['ranked_clusters']) > 0; \
    costs=[c['total_cost_turns'] for c in d['ranked_clusters']]; \
    assert costs == sorted(costs, reverse=True), costs; \
    assert d['ranked_clusters'][0]['rank']==1; \
    assert 'total_unattributed_wasted_turns' in d and d['total_unattributed_wasted_turns'] >= 0"
  echo "sg2-friction-list-pilot: OK"
  echo "  sweep-derived:   $PILOT_DIR/friction-list-from-sweep.{json,md}"
  echo "  synthetic-demo:  $PILOT_DIR/friction-list.{json,md}"

# ----------------------------------------------------------------------------
# SG4 — re-bench + per-cluster delta report. T4.3 / bn-1qty.
# ----------------------------------------------------------------------------

# sg4-rebench: diff two FrictionList sources (JSON files OR sweep
# artifact directories of BenchRun JSONs) and emit the per-cluster
# delta report + iteration triggers. The two args are positional in
# the production path: baseline first, after second; optional out-dir
# defaults to the workspace root (writes sg4-fix-deltas.{json,md}).
#
# Per pre-reg §3.1: numbers stamped onto the rendered Markdown carry
# an explicit PILOT vs PRODUCTION banner. Pilot data MUST NOT set bars
# or feed publication; the real re-bench replaces the rows when the
# real-LLM after-run lands (calendar artifact, ~$100s of tokens, lead
# invokes — not this recipe).
#
#   just sg4-rebench <baseline> <after>          # writes to ./sg4-fix-deltas.{json,md}
#   just sg4-rebench <baseline> <after> <outdir> # writes <outdir>/sg4-fix-deltas.{json,md}
sg4-rebench baseline after outdir='.':
  cargo run --quiet -p maw-bench-metrics --features bench --bin sg4-rebench -- \
    --baseline {{baseline}} \
    --after {{after}} \
    --out-json {{outdir}}/sg4-fix-deltas.json \
    --out-md {{outdir}}/sg4-fix-deltas.md

# sg4-rebench-pilot: end-to-end pilot for T4.3. Builds a planted
# baseline+after FrictionList pair in-memory (MockAgent-shaped — no
# BenchRuns, no LLM spend, no network), diffs them, and emits the
# sg4-fix-deltas.md scaffold + JSON peer. Asserts:
#
#   - Diff JSON has the expected per-cluster rows for the T4.1 backlog.
#   - The Markdown carries the PILOT banner (per pre-reg §3.1).
#   - Pass-through case: every cluster meets target in the planted
#     after-run, so iteration_triggers is empty.
#   - Renderer emits the renegotiation-template section (TEMPLATE
#     only in pilot; real-run populates it when a target is missed).
sg4-rebench-pilot:
  #!/usr/bin/env bash
  set -euo pipefail
  PILOT_DIR="${TMPDIR:-/tmp}/sg4-rebench-pilot-$$"
  rm -rf "$PILOT_DIR"
  mkdir -p "$PILOT_DIR"
  echo "sg4-rebench-pilot: artifact dir = $PILOT_DIR"
  cargo run --quiet -p maw-bench-metrics --features bench --bin sg4-rebench -- \
    --pilot \
    --out-json "$PILOT_DIR/sg4-fix-deltas.json" \
    --out-md "$PILOT_DIR/sg4-fix-deltas.md"
  echo ""
  echo "----- sg4-fix-deltas.md (head) -----"
  head -80 "$PILOT_DIR/sg4-fix-deltas.md"
  echo "----- end head -----"
  # Smoke assertions on the rendered doc.
  grep -q "PILOT" "$PILOT_DIR/sg4-fix-deltas.md"
  grep -q "## Per-cluster delta table" "$PILOT_DIR/sg4-fix-deltas.md"
  grep -q "## Unattributed bucket delta" "$PILOT_DIR/sg4-fix-deltas.md"
  grep -q "## Iteration triggers" "$PILOT_DIR/sg4-fix-deltas.md"
  grep -q "## Renegotiated targets" "$PILOT_DIR/sg4-fix-deltas.md"
  # JSON pin: schema_version=1, rows is a 7-element list (the
  # T4.1 backlog), iteration_triggers is empty in the happy-path
  # pilot, unattributed delta is present.
  python3 -c "import json; d=json.load(open('$PILOT_DIR/sg4-fix-deltas.json')); \
    assert d['schema_version']==1, d; \
    assert d['is_pilot'] is True, d; \
    assert len(d['rows'])==7, ('expected 7 rows', len(d['rows'])); \
    assert d['iteration_triggers']==[], ('pilot happy-path must have no triggers', d['iteration_triggers']); \
    assert 'unattributed' in d and 'baseline_count' in d['unattributed']; \
    bones={r['fix_task_bone'] for r in d['rows']}; \
    assert bones=={'bn-yyx','bn-221b','bn-1ieb','bn-1t17','bn-29fi','bn-c6l3','bn-242l'}, bones; \
    verdicts={r['verdict'] for r in d['rows']}; \
    assert verdicts=={'target_met'}, ('pilot happy-path must have all rows TargetMet', verdicts)"
  echo "sg4-rebench-pilot: OK"
  echo "  pilot deltas:    $PILOT_DIR/sg4-fix-deltas.{json,md}"

# sp5-pilot: SP5 layout-ergonomics directional spike (bone bn-2kgu).
# Runs the structural-ergonomics comparison between the current `ws/`
# layout and the proposed consolidated `.maw/workspaces/` layout under
# MockAgent (no LLM spend, no network). Prints a directional verdict
# and optional Markdown report.
#
# Per pre-reg §3.1 Pilot rule: SP5 output is HARNESS-VALIDATION ONLY.
# It MUST NOT set bars and MUST NOT feed SG2/SG3/SG4 publication.
# The verdict gates T3.2 (bn-2sw3) implementation strategy only;
# T3.5 (bn-1uzn) is the binding real-LLM gate.
#
#   just sp5-pilot                     # prints verdict to stdout
#   just sp5-pilot <out.md>            # also writes Markdown to file
#   SP5_REPS=5 just sp5-pilot          # override wall-time replicate count (default 3)
sp5-pilot out='':
  cargo run --quiet -p maw-bench-adapters --features bench --bin sp5-layout-pilot -- {{out}}

# sg3-prereg-check: assert notes/sg3-subset-prereg.md exists AND its
# commit time strictly precedes any modification to
# crates/maw-cli/src/workspace/create.rs (the canonical SG3 layout-
# implementation file per notes/sg3-layout-design.md §2.1).
#
# This is the bn-iux4 CI gate that the SG3 subset pre-reg is
# "frozen-before-the-fact": if the layout work has NOT started, the
# check passes trivially (no modification to create.rs after the doc
# commit). If the layout work HAS started, the doc commit must
# strictly predate it, or the gate is RED — proving the bar was
# pre-registered, not back-fitted.
#
# Exit codes:
#   0 — gate green (doc exists; doc commit-time < create.rs latest
#       modification commit-time, OR create.rs has not been modified
#       since the doc commit).
#   1 — gate red (doc missing OR create.rs modified at or before the
#       doc commit — i.e. the layout work raced the pre-reg).
sg3-prereg-check:
  #!/usr/bin/env bash
  set -euo pipefail
  DOC="notes/sg3-subset-prereg.md"
  CANARY="crates/maw-cli/src/workspace/create.rs"
  if [ ! -f "$DOC" ]; then
    echo "sg3-prereg-check: FAIL — $DOC does not exist."
    echo "  The SG3 subset pre-registration (bn-iux4) is the bar T3.5"
    echo "  evaluates against. Its absence means SG3 has no formal"
    echo "  go/no-go criterion. Block."
    exit 1
  fi
  # git log -1 --format=%ct returns the committer timestamp of the
  # most recent commit that touched the path. If the file was never
  # committed, the output is empty and we treat that as "predates
  # everything" (the doc itself must have been committed before this
  # check runs in CI).
  DOC_CT=$(git log -1 --format=%ct -- "$DOC" || true)
  CANARY_CT=$(git log -1 --format=%ct -- "$CANARY" || true)
  if [ -z "$DOC_CT" ]; then
    echo "sg3-prereg-check: FAIL — $DOC is not committed yet."
    echo "  Commit the doc before running the gate."
    exit 1
  fi
  if [ -z "$CANARY_CT" ]; then
    # Canary file does not exist or has no commits — layout work has
    # not started, gate passes trivially.
    echo "sg3-prereg-check: OK — $CANARY has no commit history; layout"
    echo "  work has not started. Doc is pre-registered."
    echo "  doc commit-time: $DOC_CT ($(date -u -d @$DOC_CT +%Y-%m-%dT%H:%M:%SZ))"
    exit 0
  fi
  echo "sg3-prereg-check: doc commit-time   = $DOC_CT ($(date -u -d @$DOC_CT +%Y-%m-%dT%H:%M:%SZ))"
  echo "sg3-prereg-check: canary commit-time = $CANARY_CT ($(date -u -d @$CANARY_CT +%Y-%m-%dT%H:%M:%SZ))"
  if [ "$DOC_CT" -lt "$CANARY_CT" ]; then
    echo "sg3-prereg-check: OK — doc commit strictly precedes the"
    echo "  most recent modification to $CANARY."
    echo "  Pre-registration is frozen-before-the-fact."
    exit 0
  elif [ "$DOC_CT" -eq "$CANARY_CT" ]; then
    echo "sg3-prereg-check: FAIL — doc and canary share the same"
    echo "  commit timestamp (likely the same commit). Per bn-iux4,"
    echo "  the doc must STRICTLY predate any layout-implementation"
    echo "  commit. Split the commits."
    exit 1
  else
    # DOC_CT > CANARY_CT means create.rs was last modified BEFORE the
    # doc commit. That is the expected steady state once the doc is in
    # main and the layout work has not modified create.rs since.
    echo "sg3-prereg-check: OK — $CANARY was last modified BEFORE"
    echo "  the doc commit; the layout work has not modified the"
    echo "  canary since pre-registration was frozen."
    exit 0
  fi

# sg3-layout-eval: T3.5 / bn-1uzn layout-eval harness.
# Drives the bn-iux4 frozen subset (SUB-A C0×T0 + SUB-B C2×T0) for
# ONE or BOTH layout arms (maw@old-layout / maw@new-layout) and emits
# the §3.1 R1-R6 go/no-go verdict as JSON.
#
# Defaults follow bn-iux4 §1.3: SUB-A N=20, SUB-B N=10. This is the
# REAL-RUN config; budget per bn-iux4 §1.3 is ≈ $5-8 in real-LLM
# spend, so this recipe is for the production calendar artifact, NOT
# for ad-hoc dev work. Use `just sg3-layout-eval-pilot` for the
# harness-validation pilot (MockAgent + N=3, < 60s wall, $0 spend).
#
#   just sg3-layout-eval                          # both arms, frozen N
#   just sg3-layout-eval --layout=old             # one arm only
#   just sg3-layout-eval --decision-json=out.json # write verdict to file
#
# Exit codes:
#   0 — eval completed; verdict = GO.
#   1 — eval completed; verdict = NO-GO (acceptable per bn-iux4 §5;
#       v1.0 ships on ws/ layout per notes/sg3-go-no-go.md).
#   2 — invalid arguments.
#   3 — pipeline error.
sg3-layout-eval *args:
  cargo run --quiet -p maw-bench-sweep --features bench --bin sg3-layout-eval -- {{args}}

# sg3-layout-eval-real: real-LLM variant of the layout-eval harness (bn-1h4b).
# Runs both layout arms (old ws/ + new .maw/) under ClaudeBackend at
# small N for a cheap-first smoke. Defaults: n_a=3, n_b=3, ~$0.20-0.50.
#
# REQUIRES:
#   - cargo features `bench,claude-backend` (this recipe passes them).
#   - MAW_BENCH_ALLOW_REAL_LLM=1 in env (bn-3kxq runtime guard).
#   - `claude` and `maw` on $PATH (real-substrate adapter spawns maw).
#
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg3-layout-eval-real                                # n_a=3 n_b=3, sonnet
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg3-layout-eval-real n_a=1 n_b=1                    # cheapest
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg3-layout-eval-real n_a=20 n_b=10                  # bn-iux4 frozen N
#   MAW_BENCH_ALLOW_REAL_LLM=1 just sg3-layout-eval-real n_a=3 n_b=3 model=haiku        # cross-model spot-check (bn-3w0c)
#
# `model=` is a bn-3w0c spot-check tool; the SP3 default stays sonnet.
# Each invocation uses ONE model — cross-model comparison runs as
# SEPARATE side-by-side campaigns (NOT a sweep axis; see
# notes/sg2-benchmark-preregistration.md §8.6).
#
# Exit codes mirror sg3-layout-eval: 0=GO, 1=NO-GO, 2=invalid args, 3=pipeline error.
sg3-layout-eval-real n_a='3' n_b='3' model='' *extra='':
  cargo run --quiet -p maw-bench-sweep --features bench,claude-backend --bin sg3-layout-eval -- \
    --real-llm --layout=both --n-a={{n_a}} --n-b={{n_b}} {{ if model == '' { '' } else { '--model=' + model } }} {{extra}}

# sg3-layout-eval-pilot: harness-validation pilot for T3.5 / bn-1uzn.
# Runs the same SweepDriver pass with MockAgent + NoopSubstrate + N=3
# per cell. Asserts the decision logic returns GO on identical pilot
# substrates AND NO-GO on a planted R1 hard-bar regression.
#
# Per bn-iux4 §3.6 Pilot rule: pilot output is HARNESS-ONLY. It MUST
# NOT set publication bars and MUST NOT feed the real-run go/no-go
# writeup (notes/sg3-go-no-go.md "REAL-RUN RESULT" section is empty
# until a real-LLM campaign runs).
#
# Wall budget: < 60s (bone HARD RULE).
sg3-layout-eval-pilot:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "sg3-layout-eval-pilot: running end-to-end pilot tests..."
  cargo test --quiet -p maw-bench-sweep --features bench --test sg3_layout_eval_pilot
  echo ""
  echo "sg3-layout-eval-pilot: running binary in identical-substrate mode (expect GO)..."
  cargo run --quiet -p maw-bench-sweep --features bench --bin sg3-layout-eval -- \
    --pilot --layout=both > /tmp/sg3-pilot-go.json
  GO_VERDICT=$(python3 -c 'import json,sys; print(json.load(open("/tmp/sg3-pilot-go.json"))["verdict"])')
  if [ "$GO_VERDICT" != "go" ]; then
    echo "FAIL: identical pilot substrates returned verdict=$GO_VERDICT (expected go)"
    exit 1
  fi
  echo "  GO verdict on identical substrates: OK"
  echo ""
  echo "sg3-layout-eval-pilot: running binary with planted R1 regression (expect NO-GO)..."
  set +e
  cargo run --quiet -p maw-bench-sweep --features bench --bin sg3-layout-eval -- \
    --pilot --layout=both --plant-r1 > /tmp/sg3-pilot-nogo.json
  NOGO_EXIT=$?
  set -e
  NOGO_VERDICT=$(python3 -c 'import json,sys; print(json.load(open("/tmp/sg3-pilot-nogo.json"))["verdict"])')
  NOGO_RULE=$(python3 -c 'import json,sys; print(json.load(open("/tmp/sg3-pilot-nogo.json"))["regression_rule"])')
  if [ "$NOGO_VERDICT" != "no_go" ] || [ "$NOGO_RULE" != "R1" ] || [ "$NOGO_EXIT" != "1" ]; then
    echo "FAIL: planted R1 returned verdict=$NOGO_VERDICT rule=$NOGO_RULE exit=$NOGO_EXIT"
    echo "  expected: verdict=no_go rule=R1 exit=1"
    exit 1
  fi
  echo "  NO-GO verdict with R1 named on planted regression: OK"
  echo ""
  echo "sg3-layout-eval-pilot: ALL CHECKS PASSED"
  echo "  decision-logic JSONs at /tmp/sg3-pilot-go.json /tmp/sg3-pilot-nogo.json"
  echo "  see notes/sg3-go-no-go.md for the go/no-go writeup template"

# --- Release automation (bn-1obp) -------------------------------------------

# Release-readiness gate: version consistency (workspace + internal path-deps +
# Cargo.lock), CHANGELOG section, clean tree. Read-only; does NOT run the test
# suite. Referenced by .github/workflows/publish-dryrun.yml.
# ci: referenced by publish-dryrun.yml
release-preflight *args:
    cargo run --quiet -p maw-cli -- release preflight {{args}}

# Publish dry-run over the SAME crate chain as publish.yml, with --no-verify
# (siblings aren't on crates.io at a not-yet-released version, so the --verify
# build can't resolve them). Catches manifest rot and up-skew before tag day.
#
# bn-2s4x: `cargo publish --dry-run` still resolves each crate's path+version
# deps against the live crates.io index when packaging, even with --no-verify.
# In a lockstep version bump no sibling's new version is live yet (the real
# publish.yml chain only works because it publishes sequentially, making each
# sibling live before the next one packages). Patch every in-repo sibling to
# resolve from its local path instead of the index, so the dry-run validates
# manifests/version-req syntax without needing an actual publish. A crate not
# in another crate's dependency graph draws a harmless "patch ... was not
# used" warning — expected, not a failure.
#
# Referenced by .github/workflows/publish-dryrun.yml.
# ci: referenced by publish-dryrun.yml
release-publish-dryrun:
    #!/usr/bin/env bash
    set -euo pipefail
    patch_args=()
    for crate in maw-lfs maw-git maw-core maw-scenario maw-assurance; do
      patch_args+=(--config "patch.crates-io.$crate.path=\"crates/$crate\"")
    done
    for crate in maw-lfs maw-git maw-core maw-scenario maw-assurance maw-workspaces; do
      echo "::group::cargo publish --dry-run -p $crate"
      cargo "${patch_args[@]}" publish --dry-run --no-verify -p "$crate"
      echo "::endgroup::"
    done
