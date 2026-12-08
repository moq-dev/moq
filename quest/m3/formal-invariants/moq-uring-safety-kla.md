# [M] Prove moq-uring SQE/CQE ownership and park/timer wakeup invariants with kla::live

## Goal

Concrete `io_uring` submission/completion buffer-lifetime invariants and park/unpark + timer wakeup liveness across `rs/moq-uring` (`worker.rs`, `udp.rs`, `timer.rs`, `park.rs`, `quic/driver/`) are checked via pure `kla::live` state machines in `cargo nextest`, ensuring submitted buffers stay pinned until CQE/cancellation completion, slot indices never alias in-flight SQEs, and no wake is lost before `io_uring_enter`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split Linux-only `rs/moq-uring` proofs out of monolithic `kio-uring-tokio.md`.

Scope:
- Model SQE submission, CQE completion, cancellation, and shutdown teardown in `kla` asserting every submitted buffer remains pinned until its completion or cancel CQE arrives and no ring/slot index aliases an in-flight operation.
- Model `park.rs` / `timer.rs` wakeups in `kla::live` proving no wakeup is lost between polling completions and sleeping in `io_uring_enter`.
- Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Hosts

- linux - `moq-uring` targets Linux `io_uring`
