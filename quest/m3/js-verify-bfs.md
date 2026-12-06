# [M] Replace JS TLA+ flow models with a TypeScript BFS checker and widen JS/jitter property tests

## Goal

Eliminate hand-maintained TLA+ copies of TypeScript player/publisher/room state machines by running a tiny deterministic TypeScript BFS model checker directly over pure extracted reducers in `bun test` (`just ci`), expanding coverage beyond the current TLA+ models and retiring `js/{watch,publish,room}/verify/*.tla`. In the same pass, deepen `js/signals` property testing and add Rust-vs-JS differential property tests for jitter estimation and audio ring/stretch arithmetic.

Non-goals: replacing Rust `kla` models ([formal-invariants](/quest/m3/formal-invariants/README.md)), building a general-purpose third-party verification framework, or changing public JS package APIs.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Replace `js/{watch,publish,room}/verify/*.tla` with a tiny (~150-line) deterministic TypeScript BFS checker running on pure extracted reducers in `bun test` (`just ci`), and widen `js/signals` and Rust-vs-JS jitter/ring property tests (rejected: keeping JS `.tla` models on `everystate`, which preserves spec-vs-code drift and keeps a separate TLA+ toolchain alive after Rust models move to `kla`).

Implementation steps:

- **Tiny TypeScript BFS model checker**:
  - Add a small (~150-line), dependency-free BFS state-space explorer (canonical state serialization, visited set, action generator, safety invariants, terminal/liveness or deadlock checks, and shortest-path counterexample trace printing) as an internal test utility run by `bun test` in `just ci`.
- **Extract pure state reducers and port + expand JS models**:
  - **`js/watch`**: extract pure state transitions for connection/catalog/video/audio/rendition/visibility/failover lifecycle and check every invariant currently in `js/watch/verify/*.tla` plus rendition selection, audio track lifecycle, `visible` gating, mid-stream catalog errors, failover/reconnect, and UI truthfulness (`NeverFrozenSilently`).
  - **`js/publish`**: extract pure transitions for camera, screen, file, mute/hide, encoder restart, and relay refusal/disconnect and check every invariant in `js/publish/verify/*.tla` plus source switching and error recovery.
  - **`js/room`**: extract pure transitions for multi-participant join/leave churn, same-identity broadcast restart, and chat/metadata updates and check every invariant in `js/room/verify/*.tla` plus cleanup-on-disconnect and no ghost participants.
  - Once each package's BFS suite matches and exceeds its `.tla` model (verified against its coverage table), delete `js/{watch,publish,room}/verify/*.tla`, remove those tables from `sh/coverage-tables.py`, and remove any JS-only TLC/everystate plumbing (note [everystate](/quest/m4/everystate.md) can then be dropped or narrowed once Rust `.tla` models also migrate to `kla`).
- **Widen `js/signals` `fast-check` property tests**:
  - Extend `js/signals/src/properties.test.ts` to cover `Computed`/`Derived` diamond topologies (glitch freedom and minimal recomputation), `Once`, `race`, nested batching, and async `Effect` teardown/re-entrancy/disposal races.
  - Keep a fast deterministic seed count in `just ci` and add a fresh-seed Nightly run so new schedules are explored continuously.
- **Rust-vs-JS differential jitter & audio ring property tests**:
  - Add cross-language property tests feeding identical adversarial timestamp/gap sequences (clock jumps, bursts, stalls, wraparound, negative/zero deltas) into `rs/moq-audio` and `js/hang` jitter estimation and ring/stretch logic, asserting `f64` bit-identity (or documented exact equivalence) on jitter estimates and wraparound invariants on ring/stretch buffers.

Public API: none (pure reducers are internal modules). Wire: none.

## Related

- [Formal invariants](/quest/m3/formal-invariants/README.md) - Rust `kla` migration retiring `rs/moq-net/verify/*.tla`
- [Everystate](/quest/m4/everystate.md) - alternative TLA+ runner made obsolete once Rust (`kla`) and JS (TS BFS) retire all `.tla` files
- [Deterministic A/V, ABR, and failover UX replay gate in just ci](/quest/m3/watch-av-replay-gate.md) - complements exhaustive finite-state checks with trace-driven A/V and ABR replays
- [Static agent guardrails](/quest/m3/agent-guardrails.md) - guards JS coverage tables until this quest retires the `.tla` files
