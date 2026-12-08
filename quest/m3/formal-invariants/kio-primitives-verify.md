# [M] Prove kio primitive wakeup and safety invariants with kla::live and Verus

## Goal

Concrete lost-wakeup freedom and `unsafe` safety invariants across `rs/kio` primitives outside `src/log.rs` (`channel.rs`, `queue.rs`, `watch.rs`, `waiter.rs`, `shared.rs`, `lock.rs`, `producer.rs`, `consumer.rs`) are proved via `kla::live` (in `cargo nextest`) and attribute-syntax Verus proofs in `rs/kio/verify/` (under Nightly `just rs verify`, preserving zero Verus build cost on plain builds).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `rs/kio` proofs out of monolithic `kio-uring-tokio.md` into its own crate-scoped quest.

Scope:
- **`kla::live` (`cargo nextest`):** lost-wakeup freedom (once a value change or producer closure is published, no registered waiter remains parked without notification) and cancel/drop close-before-drop ordering for `channel`, `queue`, `watch`, `waiter`, and `producer`/`consumer`.
- **Verus (`rs/kio/verify/`, Nightly `just rs verify`, Linux only):** prove safety invariants of remaining `unsafe` blocks outside `log.rs` (or eliminate `unsafe` where safe Rust matches measured performance).

Public API: none. Wire: none.

## Related

- [moq's sim suites run under adversarial schedules](/quest/m3/sim-adversarial-sweep.md) - complementary randomized schedule sweeps
- [Miri's GenMC mode explores every schedule of kio's lock-free code](/quest/m5/miri-genmc.md) - weak-memory ordering check
