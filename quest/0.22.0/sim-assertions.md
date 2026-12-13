# [S] Add sim_always!, sim_sometimes!, and sim_reachable! assertions to kio::clock::sim

## Goal

Provide lightweight, test/sim-gated Antithesis-style assertion and reachability macros (`sim_always!`, `sim_sometimes!`, `sim_reachable!`) and a sweep-end verifier (`SimAssertions::verify()` or equivalent) in `rs/kio` (`kio::clock::sim`) so deterministic simulation sweeps fail if any invariant fails or any declared edge-case/recovery site stops firing across a multi-seed run, with zero overhead in release builds.

Non-goals: altering production wire or runtime behavior, adding persistent `.patch` mutation scripts for sim suites, or building the `moq-net` cache oracle itself (kept in [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md)).

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification):
- ✅ Split `sim_always!`, `sim_sometimes!`, and `sim_reachable!` out of [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) into a standalone `[S]` prerequisite quest in `0.22.0` so [sim-adversarial-sweep](/quest/0.22.0/sim-adversarial-sweep.md), [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md), and [cluster-fault-schedules](/quest/0.22.0/cluster-fault-schedules.md) can adopt reachability checks immediately without waiting on the full cache oracle (rejected: keeping the macros bundled inside `sim-metamorphic-cache.md`).

Implementation steps:
- Add `sim_always!`, `sim_sometimes!`, and `sim_reachable!` macros in `rs/kio`, gated behind `cfg(test)` or the `sim` feature so non-sim / release builds compile them out with zero runtime or binary-size cost.
- Track per-site pass/fail and hit counts inside the active `kio::clock::sim` harness and expose a sweep-end check (`SimAssertions::verify()` or equivalent) that fails a multi-seed run if any `sim_always!` failed or any declared `sim_sometimes!` / `sim_reachable!` site recorded zero hits across the sweep, printing the site name and location on failure.
- Ensure site registration handles declared-but-unexecuted branches cleanly (for example, via a small registry or explicit expected-site list per sweep so a refactored dead branch is still flagged as unhit).
- Add unit tests in `rs/kio` including negative controls proving that a violated `sim_always!` and an unhit `sim_sometimes!` both fail `SimAssertions::verify()`, and verify a plain release build of `kio` compiles them out cleanly.

Public API: additive test/sim-only macros and verifier in `kio` (behind `test` or `sim` feature); no production API change. Wire: none.

## Related

- [moq's sim suites run under adversarial schedules](/quest/0.22.0/sim-adversarial-sweep.md) - wires `sim_sometimes!` reachability into existing sim sweeps
- [Metamorphic cache-transparency oracle](/quest/0.22.0/sim-metamorphic-cache.md) - instruments `moq-net`/`moq-relay`/`kuic` recovery branches and checks cache transparency
- [Random fault schedules run against a simulated relay cluster](/quest/0.22.0/cluster-fault-schedules.md) - uses `sim_sometimes!` to verify fault and recovery paths fire across schedules
