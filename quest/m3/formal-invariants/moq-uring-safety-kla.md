# [M] Prove moq-uring SQE/CQE ownership and park/timer wakeup invariants with kla::live

## Goal

Concrete `io_uring` submission/completion buffer-lifetime invariants and park/unpark + timer wakeup liveness across `rs/moq-uring` (`worker.rs`, `udp.rs`, `timer.rs`, `park.rs`, `quic/driver/`) are checked via pure `kla::live` state machines in `cargo nextest`, ensuring submitted buffers and socket slots stay pinned until the target operation's own terminal CQE arrives (never released on a cancel request's CQE alone), slot indices never alias in-flight SQEs, and no wake is lost before `io_uring_enter`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split Linux-only `rs/moq-uring` proofs out of monolithic `kio-uring-tokio.md`.

Scope:
- Model SQE submission, CQE completion, cancellation, and shutdown teardown in `kla` asserting every submitted buffer and socket slot remains pinned until the target operation's own terminal CQE arrives (a cancel request's CQE never authorizes freeing the targeted operation's resources while the target is still in flight) and no ring/slot index aliases an in-flight operation.
- Model `park.rs` / `timer.rs` wakeups in `kla::live` proving no wakeup is lost between polling completions and sleeping in `io_uring_enter`.
- Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Hosts

- linux - `moq-uring` targets Linux `io_uring`
