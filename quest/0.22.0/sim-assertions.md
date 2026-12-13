# [S] Add sim_always! and sim_sometimes! assertions with Replay aggregation to kio

## Goal

Provide lightweight Antithesis-style simulation assertion macros (`sim_always!` and `sim_sometimes!`) and a sweep-end reachability verifier (`SimAssertions::verify()` or equivalent) in `rs/kio` that aggregate hits across both in-process `kio::clock::sim` runs and fresh-process `kio::clock::sim::Replay` sweeps, so multi-seed simulation suites fail if any invariant breaks or any declared edge-case/recovery site stops firing, with zero runtime or binary-size overhead when `kio`'s `sim` feature is off.

Non-goals: altering production wire or runtime behavior, adding cross-`nextest`-process shell aggregation for `just rs sweep`, adding persistent `.patch` mutation scripts for sim suites, or building the `moq-net` cache oracle itself (kept in [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md)).

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification, refined after round-1 review):
- ✅ Split simulation assertion and reachability macros out of [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) into a standalone `[S]` prerequisite quest in `0.22.0` so [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) and [cluster-fault-schedules](/quest/0.22.0/cluster-fault-schedules.md) can adopt reachability checks immediately without waiting on the full cache oracle, while running in parallel with [sim-adversarial-sweep](/quest/0.22.0/sim-adversarial-sweep.md) (rejected: keeping the macros bundled inside `sim-metamorphic-cache.md`; gating `sim-adversarial-sweep` on this quest before `just rs sweep` has any sites).

Implementation steps:
- **Unconditional macro surface driven by `kio`'s `sim` feature**: export `sim_always!` and `sim_sometimes!` unconditionally from `rs/kio` (never gated on `cfg(test)`, which is false when downstream crates like `moq-net`, `moq-relay`, and `kuic` compile library code under their test suites). When `not(feature = "sim")`, both macros expand to zero-cost `{}` no-ops so library recovery branches can be instrumented without per-crate `#[cfg]` boilerplate and production builds pay zero cost. When `feature = "sim"` is unified in by `[dev-dependencies]` (as `moq-net`, `kuic`, and `moq-relay` already do), both macros are active:
  - `sim_always!(cond, "site", ...)` panics immediately on failure with the site name and source location so `kio::clock::sim::Replay` reports the failing seed and `proptest` shrinks it cleanly.
  - `sim_sometimes!(cond, "site")` (covering reachability too, via `sim_sometimes!(true, "site")` or a 1-arg arm `sim_sometimes!("site")`) records a hit for `"site"` when `cond` evaluates true inside the active `kio::clock::sim` runtime.
- **Cross-process `Replay` aggregation**: `kio::clock::sim::Replay::run` (`rs/kio/src/clock/sim/replay.rs`) executes each case in fresh child processes and cleans up the replica directory on pass. Extend `Replay` so each child persists its recorded per-site hit map alongside `output.json` in its replica directory (included in replica determinism checks, or verified identical across replicas), and `Replay::run` merges the passing case's hit counts into a parent-process `SimAssertions` accumulator (supporting both in-process `kio::clock::sim` loops and multi-seed `Replay` sweeps).
- **Sweep-end verification**: provide `SimAssertions::verify()` (taking or checking the suite's expected `sim_sometimes!` site list, or using explicit site registration) that fails a multi-seed sweep if any declared `sim_sometimes!` site recorded zero hits across the sweep, printing the unhit site names so refactored dead recovery branches cannot silently turn a fault test into a no-op.
- **Tests and zero-cost check**: add unit tests in `rs/kio` covering both in-process runs and multi-case `Replay` sweeps, including negative controls proving that a violated `sim_always!` panics with its site/seed and an unhit `sim_sometimes!` fails `SimAssertions::verify()`. Confirm a plain build without `kio/sim` compiles instrumented call sites to no-ops and passes `just api-diff --deny`.

Public API: additive macros in `kio` (`0.7.0`, off the shared minor; no-ops unless `sim` dev-dependency feature is enabled) and `sim`-gated `SimAssertions` / `Replay` aggregation hooks; zero API break. Wire: none.

## Related

- [moq's sim suites run under adversarial schedules](/quest/0.22.0/sim-adversarial-sweep.md) - runs in parallel on `just rs sweep` to clear live `KIO_SIM_PROBE=1` and random-schedule failures
- [Metamorphic cache-transparency oracle](/quest/0.22.0/sim-metamorphic-cache.md) - instruments `moq-net`/`moq-relay`/`kuic` recovery branches with `sim_sometimes!` and verifies them across `Replay` sweeps
- [Random fault schedules run against a simulated relay cluster](/quest/0.22.0/cluster-fault-schedules.md) - uses `sim_sometimes!` across `Replay` fault schedules to prove fault and recovery paths fire
