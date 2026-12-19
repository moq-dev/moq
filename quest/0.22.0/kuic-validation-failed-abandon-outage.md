# [M] Fix kuic ValidationFailed abandon races and restore failover Outage fuzzing

## Goal

Fix `kuic` multipath `ValidationFailed` abandon so abandoned unvalidated paths never falsely promote to `PeerValidation::Validated` and never strand `PATH_ABANDON`/stream data on a dead link, restore `Op::Outage { ticks }` and deterministic fuzz CID seeding from input, and check in all 7 reproducing `kuic-failover` regression seeds in one quest.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12547](https://github.com/moq-dev/moq/issues/12547)):

- ✅ Bundle the `ValidationFailed` protocol fix with `Op::Outage { ticks }`, deterministic fuzz CID seeding, and the 7 reproducing `kuic-failover` regression seeds in one quest (rejected: splitting the protocol fix from the fuzz harness; deferring).

Root causes verified on `main` (`rs/kuic/src/connection/multipath.rs`, `rs/kuic/src/connection/mod.rs`):

1. **False `PeerValidation::Validated` -> `NO_VIABLE_PATH`**: after `path_validation_failed` (`multipath.rs:1468`) abandons a path with `Reason::ValidationFailed`, `process_payload` (`connection/mod.rs:4615`) still records later incoming packets on that abandoned path and `populate_abandoned_acks` (`multipath.rs:1671-1705`) emits `PATH_ACK` for a late packet carrying the peer's `PATH_RESPONSE` before `PATH_ABANDON` arrives. The peer's `responses_acked` (`multipath.rs:824-835`) then promotes the path to `PeerValidation::Validated` and abandons its last other open path, closing with `NO_VIABLE_PATH`.
   - Fix per RFC 10069 §3.4: stop recording/sending `PATH_ACK` for paths abandoned with `Reason::ValidationFailed` so the peer can never observe an ACK of its `PATH_RESPONSE` on a path this end abandoned for validation failure.
2. **Stranded `PATH_ABANDON` and stream stall on a dead link**: when a path fails validation during an outage/cut while the only other open path sits on a cut link, `PATH_ABANDON`, `PATH_ACK`, and stream data ride only the dead link and never reach the peer, who keeps treating the abandoned path as live.
   - Fix per RFC 10069 §3.4: settle whether a path actively receiving packets from the peer should avoid `ValidationFailed` abandon or whether `PATH_ABANDON` is sent on that path's own 4-tuple when no other open path is answering, so the peer learns of the abandon instead of stranding the connection.

Fuzz harness deliverables carried over from [moq-dev/moq#12505](https://github.com/moq-dev/moq/pull/12505):

- Restore `Op::Outage { ticks }` in `rs/kuic/src/fuzz/connection/failover.rs` and `paths::path_addrs()` (matching commit `5d249b3cb3`), rewriting the existing `kuic-failover` regressions under `rs/kuic/fuzz/regressions/connection/` (or giving the op a new prefix) so existing regressions keep their decoded ops.
- Seed CID generation in `kuic::fuzz::connection` from each side's fuzz `rng_seed` instead of `entropy::rng()` so `keep_alive::Jitter::new(&init_cid)` replays deterministically across processes.
- Check in all 7 reproducing inputs as regression tests under `rs/kuic/fuzz/regressions/connection/`: `failover::tests::runs_deliver` (seed 1, limit 2, 5th input), seed 25 input 8563, seed 26 input 3471, and the four 4,096-byte inputs (seed 91381 limit 0 input 0; seed 93562 limit 1 input 0; seed 94447 limit 0 input 2; seed 95737 limit 2 input 0).
- Verify `failover::tests::runs_deliver`, 60,000 `kuic-failover` inputs over seeds 21–26 (10,000/seed, 3,072 bytes), and 72,000 inputs of 4,096 bytes over fresh seeds, and update `rs/kuic/README.md` carried changes if applicable.

Public API: none. Wire: none (RFC 10069 §3.4 path-abandon bug fix; no wire format change).

## Closes

- [#12547](https://github.com/moq-dev/moq/issues/12547)
