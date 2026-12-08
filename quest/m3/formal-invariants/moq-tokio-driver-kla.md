# [M] Prove moq-tokio QUIC driver wakeup, work-limiter, and shutdown invariants with kla::live

## Goal

Concrete event-ordering, work-limiter fairness, and clean abort/shutdown invariants in `rs/moq-tokio` (`quic/driver/{events,forward,work_limiter}.rs`, `failover.rs`, `abort.rs`) are checked via `kla::live` in `cargo nextest`, proving streams and timers never starve under work limiting and shutdown/abort never strands futures or leaks driver tasks.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `rs/moq-tokio` driver proofs out of monolithic `kio-uring-tokio.md`.

Scope:
- Extract/drive pure `kla::live` state machines for `events.rs`, `forward.rs`, `work_limiter.rs`, and `abort.rs` checking:
  - Fair progress under `work_limiter` (no stream or timer starvation).
  - Clean shutdown/abort termination without stranding pending futures or leaking tasks.
- Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.
