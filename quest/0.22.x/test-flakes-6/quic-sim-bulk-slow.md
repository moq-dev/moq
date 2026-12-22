# [S] Keep moq-relay concurrent bulk QUIC simulations below nextest's slow threshold

## Goal

Profile and reduce redundant work in `moq-relay`'s three-track concurrent bulk QUIC simulation (`quic_sim::concurrent_groups_carry_bulk_transfers_losslessly`) and its seeded regression (`quic_sim::concurrent_groups_carry_bulk_transfers_losslessly_seeded`) so both finish comfortably below nextest's slow threshold (`30 s` `SLOW` / `60 s` terminate in `profile.default`, `60 s` `SLOW` in `profile.ci` per `.config/nextest.toml`) under both `random` and `pct` probe sweeps (`KIO_SIM_PROBE=1 just rs sweep`), while preserving `SESSIONS = 3`, lossless byte/ordering delivery assertions, and the seeded regression (`2427050527938544249`).

Non-goals: dropping `SESSIONS` below 3 (two tracks fit the older per-stream credit allocation and miss the paused-stream eviction regression), loosening group/length/payload assertions, removing or reseeding `concurrent_groups_carry_bulk_transfers_losslessly_seeded`, or raising `.config/nextest.toml`'s slow threshold / adding a per-test timeout override.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12784](https://github.com/moq-dev/moq/issues/12784)): ✅ profile the three-track QUIC simulation and its seeded regression in random and PCT probe sweeps and cut redundant simulation cost so both finish below nextest's slow threshold while preserving `SESSIONS = 3`, lossless byte/delivery assertions, and the seeded regression (rejected: tolerating slow-test warnings or raising nextest's slow threshold).

Placed in the open [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md) epic alongside other slow nextest tests.

Observed slowness: while validating [moq-dev/moq#12780](https://github.com/moq-dev/moq/pull/12780) (which cleared the workspace simulation sweep findings), `KIO_SIM_PROBE=1 quest gate just rs sweep` reported `SLOW` on both `quic_sim::concurrent_groups_carry_bulk_transfers_losslessly` and `quic_sim::concurrent_groups_carry_bulk_transfers_losslessly_seeded` in both phases on a shared Linux desktop (with a gated model check running):

- `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`: 31.143 s (unseeded) and 35.254 s (seeded); random seed 2 alone took 29.310 s for the unseeded test.
- `KIO_SIM_SCHEDULE=pct KIO_SIM_PROBE=1`: 30.875 s (unseeded) and 30.134 s (seeded).

Prior context:

- [moq-dev/moq#9608](https://github.com/moq-dev/moq/pull/9608) cut `SESSIONS` from 12 to 4 and reduced the per-track read target from 40 MiB to 1 MiB.
- [moq-dev/moq#10515](https://github.com/moq-dev/moq/pull/10515) (closing [#10403](https://github.com/moq-dev/moq/issues/10403)) cut `SESSIONS` from 4 to 3 after profiling a solo FIFO run (~2.7–3 s, 23.6 G instructions: ~31% debug `kuic` packet build/encrypt, ~19% receive/decode, ~25% `moq-net` session drivers, ~9% `Network::send`; each track sends ~8–10 MiB per hop before ingest pauses on the 32 MiB live tail) and verified that reverting paused-stream allowance (`Pacing::allowance`) to the full stream window still fails at `SESSIONS = 3`.
- Because a solo non-probe FIFO run takes ~3 s while `KIO_SIM_PROBE=1` + `random`/`pct` takes ~30–35 s on a single seed, there is an ~10x multiplier specific to probe/schedule sweeps that has not been profiled yet.

Approach:

1. **Measure and profile first** (before changing any code or workload constants):
   - Record baseline instructions retired and wall time on both tests across solo FIFO, `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`, and `KIO_SIM_SCHEDULE=pct KIO_SIM_PROBE=1` (`rs/moq-relay/tests/integration/quic_sim.rs:424-454,469-604`).
   - Profile with CPU sampling (`perf` / `samply`) plus counters for simulated datagrams, `kio::clock::sim::probe` invocations (`rs/kio/src/clock/sim.rs:704`), and task polls/yields to explain the ~10x gap between solo FIFO and probe sweeps.
   - Check the concrete suspects the profile points to:
     - `KIO_SIM_PROBE=1` wake-probe overhead in `rs/kio/src/clock/sim.rs:704` (re-polling every parked task on idle points / timer steps under `random` and `pct` schedules, without weakening lost-wakeup detection).
     - Redundant work in `quic_sim.rs`'s `bulk` transfer loop (`quic_sim.rs:491-604`: per-frame `yield_now` at line 538, per-chunk `sleep` at line 584, repeated `vec![index as u8; chunk]` allocations, or unnecessary simulated packet churn).
     - Any hot redundant work in `moq-relay`, `moq-net`, `moq-tokio`'s sim driver, or `kuic` amplified by `random`/`pct` scheduling.
2. **Eliminate the measured redundant cost** with the smallest structural fix justified by the profile (never raising nextest timeouts, never dropping `SESSIONS` below 3, and never weakening `KIO_SIM_PROBE=1`'s lost-wakeup detection or the test's assertions).
3. **Verify before/after numbers and mutation sensitivity**:
   - Confirm reverting paused-stream allowance to the full stream window still fails `concurrent_groups_carry_bulk_transfers_losslessly` at `SESSIONS = 3`, proving the original paused-stream regression remains caught.
   - Confirm both tests (and `concurrent_groups_carry_bulk_transfers_losslessly_seeded` with seed `2427050527938544249`) show a clear instruction-count and wall-time reduction and pass comfortably below `profile.default`'s `30 s` `SLOW` threshold under both `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` and `KIO_SIM_SCHEDULE=pct KIO_SIM_PROBE=1`, and run `just ci`.

Public API: none. Wire: none.

## Closes

- [#12784](https://github.com/moq-dev/moq/issues/12784)

## Related

- [Unsealed frames in flight should not exhaust the connection window](/quest/0.24/unsealed-frame-credit.md) - tracks the 100-session `MANY` companion test in `quic_sim.rs`
- [Sim MTU](/quest/0.24/quic-sim-mtu.md) - tracks the 1200-byte simulated datagram MTU in `quic_sim.rs`
