# [M] Recover forgotten SUBSCRIBE_SKIP runs so ordered readers never wait for track end

## Goal

When a relay's received track copy forgets an expired `SUBSCRIBE_SKIP` run and a wider reader later asks back across that gap, the relay recovers the forgotten gap through bounded recovery (once per reader's demand) instead of stalling an ordered reader until the track ends, without introducing a re-ask spin or per-gap subscription fan-out, and with `js/net`'s `#forgetDrops` verified for the same bug class.

Non-goals: keeping skips forever (unbounded memory), polling timers, or wire protocol changes.

## Plan

Imported 2026-12-22 from [#13199](https://github.com/moq-dev/moq/issues/13199).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13199](https://github.com/moq-dev/moq/issues/13199)): ✅ write a standalone engine-independent two-relay test first (for [#13065](https://github.com/moq-dev/moq/pull/13065) independence), route forgotten `SUBSCRIBE_SKIP` runs through existing bounded recovery without triggering [#13078](https://github.com/moq-dev/moq/issues/13078)'s re-ask spin or [#13111](https://github.com/moq-dev/moq/issues/13111)'s per-gap subscription fan-out, check JS `#forgetDrops` (`js/net/src/track.ts`), and accept the rare nightly flake (1 in 24,576 on seed 1) rather than re-hiding it (rejected: closing [#13199](https://github.com/moq-dev/moq/issues/13199)).

Verified locations on `origin/main` (`792f1317d2`) and open prerequisite [#13189](https://github.com/moq-dev/moq/pull/13189):

- `rs/moq-net/src/model/track/state.rs`:
  - `TrackState::expire_drops` (lines 1269-1305) and `TrackState::pins_drops` (lines 1309-1318): on a received copy (`anchors.received()`), expired skips are not pinned ("A received copy can always ask upstream again") and are passed to `forget_drops`.
  - `TrackState::forget_drops` (lines 1385-1423) and `TrackState::account_given` (lines 1427+): clears the skip from the drop map, records it in `self.data.drops.forgotten`, and accounts it in `arrivals` so neither the tail nor the live feed waits on it again.
- `rs/moq-net/src/lite/subscriber/fills.rs`:
  - `RangeFills::poll` (lines 350-445): checks `tail.spent(run, now)` for fills in `self.held`, routing spent runs through `self.recover` while gating repeated recoveries with `self.recovered` and `self.refused`.
- `rs/moq-net/src/model/track/cursor.rs`:
  - `ask_kept_out` (lines 1905-1915): handles unproven kept-out ranges through fills when a track forgot a skip.
- `js/net/src/track.ts`:
  - `#expireDrops` (lines 2299-2332), `#forgetDrops` (lines 2336-2361), `#pinsDrops` (lines 2365-2369), and `#forgot` (lines 2385+): mirrors Rust `TrackState::forget_drops` on received copies.
- [#13189](https://github.com/moq-dev/moq/pull/13189) (still open, head `a4e061944d`) repoints the `"an ordered reader never waits for the track's end"` entry in `KNOWN` (`rs/moq-relay/tests/integration/fault_schedules.rs:109-113`) from `#13077` to `#13199`, matching the seed 1 case 19296 reproduction (`MOQ_FAULT_SEED=1 MOQ_FAULT_CASE=19296 MOQ_FAULT_CASES=1 just test fault-schedules`, 1 in 24,576 on seed 1).

Implementation steps:

1. **Write a standalone engine-independent two-relay regression test first**:
   - Add a deterministic integration test under `rs/moq-net/tests/integration/` (independent of `fault_schedules.rs` and `resume/reader.rs` internals so it remains valid if [#13065](https://github.com/moq-dev/moq/pull/13065) refactors the failover reader):
     1. Publisher -> relay 0 -> relay 1 -> ordered reader (no `max_delay`).
     2. Publisher emits groups with a skipped range (e.g. `11001..11500`) so relay 0 receives `SUBSCRIBE_SKIP`.
     3. Advance simulated time past the cache/drop expiry window so relay 0 forgets the expired skip via `TrackState::forget_drops`, while relay 0's live subscription stays open and its range still appears to cover the gap.
     4. A wider reader (or reconnecting relay 1) asks back across `11000..` while the publisher stays open (track NOT ended).
     5. Assert the ordered reader receives the groups past the forgotten skip promptly without waiting for the track to end.
   - Confirm the new test reproduces the stall before changing production code.
2. **Route forgotten `SUBSCRIBE_SKIP` runs through existing bounded recovery**:
   - Trace why relay 0 asks to recover forgotten groups (`11000`, `11500`, `12000`, `12500`) when a wide reader asks back, yet leaves the forgotten skip gap (`11001..11500`) unasked until track end.
   - Ensure a reader's demand spanning a forgotten skip gap triggers bounded recovery (at most once per reader's demand / route generation) so relay 0 asks upstream for the forgotten gap and forwards the resulting `SUBSCRIBE_SKIP` (or content) downstream without waiting for track end.
   - Guardrails:
     - Never spin re-asking upstream in a loop (verify against [#13078](https://github.com/moq-dev/moq/issues/13078) / [#13181](https://github.com/moq-dev/moq/pull/13181)).
     - Never fan out one recovery subscription per individual gap on bursts (verify against [#13111](https://github.com/moq-dev/moq/issues/13111) / [js-net-subscribe-drop-bound.md](/quest/0.22.0/js-net-subscribe-drop-bound.md); batch/bound recovery ranges).
     - Never invent skips, drops, content, or track ends locally (follow `AGENTS.md` caching rules).
   - If any function covered by `verify-resume` (`rs/moq-net/verify/resume/ResumeReader.tla`), `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`), or the Rust `klaw` models in `rs/moq-net/verify/README.md` changes, run those model checks and keep them green.
3. **Audit and align JS `js/net/src/track.ts` (`#forgetDrops` / `#forgot`) and `js/net/src/lite/`**:
   - Check whether `@moq/net` has the same stall when a received copy forgets an expired `SUBSCRIBE_SKIP` and a wider reader asks back across it.
   - Add a matching JS test (and fix if reproduced) while keeping recovery bounded.
4. **Remove the `#13199` `KNOWN` entry**:
   - Delete the `"an ordered reader never waits for the track's end"` (`#13199`) entry from `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs` along with the fix so future regressions of this stall fail `fault-schedules` immediately.

Verification:

- Confirm the standalone two-relay test fails before the fix and passes after it.
- Verify `MOQ_FAULT_SEED=1 MOQ_FAULT_CASE=19296 MOQ_FAULT_CASES=1 just test fault-schedules` passes once [#13189](https://github.com/moq-dev/moq/pull/13189) is merged and the `#13199` `KNOWN` entry is removed.
- Run `moq-net` integration tests, `js/net` track/subscriber tests, any affected `klaw` / TLA+ checks, and `just check`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13189](https://github.com/moq-dev/moq/pull/13189) to merge (repoints the `"an ordered reader never waits for the track's end"` `KNOWN` entry in `rs/moq-relay/tests/integration/fault_schedules.rs` to `#13199` and establishes the seed 1 case 19296 baseline)

## Closes

- [#13199](https://github.com/moq-dev/moq/issues/13199)

## Related

- [Fix warm-relay bounded time-range hang after route drain](/quest/0.22.0/warm-relay-bounded-time-range-hang.md) - related two-relay expired-state settlement hang
- [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) - draft one-logical-track-per-front redesign; keep the standalone two-relay regression test engine-independent
- [moq-dev/moq#13181](https://github.com/moq-dev/moq/pull/13181) - stops the relay backfill spin when a raised backfill is dropped in the same poll, the [#13078](https://github.com/moq-dev/moq/issues/13078) re-ask spin class to avoid
- [Bound CPU and recovery subscriptions on SUBSCRIBE_DROP bursts](/quest/0.22.0/js-net-subscribe-drop-bound.md) - [#13111](https://github.com/moq-dev/moq/issues/13111) per-gap recovery fan-out class to avoid
