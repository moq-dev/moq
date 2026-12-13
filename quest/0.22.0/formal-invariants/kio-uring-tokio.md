# [L] Prove implicit concurrency, wakeup, and unsafe invariants in kio, moq-uring, and moq-tokio

## Goal

Every unverified implicit concurrency, wakeup, lifecycle, and `unsafe` invariant across `rs/kio` (outside `src/log.rs`, already Verus-proved), `rs/moq-uring`, and `rs/moq-tokio` is systematically extracted and either proved at code level (Verus and `kla`) or refuted with a concrete counterexample (fixed inline when small and non-breaking, or filed as a reproducible fix quest).

Boundaries and non-goals: `rs/kio/src/log.rs` already has a Verus proof in `rs/kio/verify/` (do not duplicate it); weak-memory thread-schedule checking via Miri GenMC stays in [miri-genmc](/quest/parked/miri-genmc.md); randomized `kio::clock::sim` sweeps stay in [sim-adversarial-sweep](/quest/0.22.0/sim-adversarial-sweep.md); no new TLA+ models.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Pillar 3 (`kio` + `moq-uring` + `moq-tokio`) runs in `m4` using Verus and `kio::model` (code-level proofs only, no new TLA+ models).
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](https://github.com/moq-dev/moq/pull/10047) lands, liveness (lost-wakeup freedom and park/unpark) with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Scope of implicit invariants to extract and check:
1. **`rs/kio` primitives outside `log.rs`** (`channel.rs`, `queue.rs`, `watch.rs`, `waiter.rs`, `shared.rs`, `task.rs`, `lock.rs`, `producer.rs`, `consumer.rs`, `clock/sim.rs`):
   - Lost-wakeup freedom (every parked waiter is woken before its producer drops or publishes state it waited on), checked via `kla` interleaving and liveness machines and Verus state invariants.
   - Cancellation/drop safety, close-before-drop ordering, and every `unsafe` block's safety invariant (extending `rs/kio/verify/` with attribute-syntax Verus proofs so plain builds compile no Verus crate, per `rs/kio/verify/README.md`).
2. **`rs/moq-uring` submission/completion and buffer ownership** (`worker.rs`, `udp.rs`, `timer.rs`, `park.rs`, `quic/driver/`):
   - Every `unsafe` SQE/CQE handoff: submitted buffers stay pinned and alive until their completion (or cancellation completion) arrives, ring/slot indices never alias in-flight operations, and drop/shutdown cancels before freeing.
   - Park/unpark and timer wakeup state machines never lose a wake between polling completions and sleeping in `io_uring_enter`, checked with `kla::live`.
3. **`rs/moq-tokio` QUIC driver and worker coordination** (`quic/driver/`, `worker/`, `connection.rs`, `failover.rs`, `abort.rs`):
   - Driver event/wakeup ordering (`events.rs`, `forward.rs`, `work_limiter.rs`), fair work limiting without starving streams or timers, and clean shutdown/abort without leaking tasks or stranding futures.

Guidance:
- Keep fast `kla` checks in `cargo nextest` (`just check`); place Verus proofs under Nightly `just rs verify` (`nix develop .#verus`, Linux only), preserving zero Verus build cost for plain builds.
- Assert witness reachability on each `kla` machine (under the 2026-12-12 tiered sensitivity rule) so checked invariants and liveness properties cannot pass vacuously.
- For any `unsafe` block whose invariant is simpler to eliminate by switching to safe Rust at equal measured performance, prefer removing the `unsafe` block (or file a follow-up if non-trivial).

Public API: none. Wire: none.

## Related

- [Miri's GenMC mode explores every schedule of kio's lock-free code](/quest/parked/miri-genmc.md) - weak-memory ordering check waiting on upstream Miri
- [moq's sim suites run under adversarial schedules](/quest/0.22.0/sim-adversarial-sweep.md) - complementary randomized schedule and lost-wakeup probe sweeps
