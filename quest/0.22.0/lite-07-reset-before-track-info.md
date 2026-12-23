# [S] Record lost group when a parked lite-07 stream resets before TRACK_INFO

## Goal

In `rs/moq-net`, a lite-07 group stream that resets or is evicted while parked waiting for `TRACK_INFO` is still opened and immediately aborted or evicted once the subscription accepts its copy (or fill), so ordered and unordered readers recover the group through the normal loss path instead of stalling or silently missing it, while bounding parked failed headers against reset floods. A JS test in `js/net` confirms `@moq/net` is unaffected.

Non-goals: per-reader group-reset retry limits (owned by [moq-dev/moq#13188](https://github.com/moq-dev/moq/pull/13188)), or wire/public API changes.

## Plan

Imported 2026-12-22 from [#13195](https://github.com/moq-dev/moq/issues/13195).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13195](https://github.com/moq-dev/moq/issues/13195)): ✅ keep the failed header (with a bound against reset floods since resets return stream credit) so `accept` opens and immediately aborts/evicts it reusing the normal loss path, check `accept_fill` too, and add a JS test confirming `@moq/net` is unaffected (rejected: closing [#13195](https://github.com/moq-dev/moq/issues/13195)).

Verified locations on `origin/main` (`792f1317d2`) and open prerequisite [#13188](https://github.com/moq-dev/moq/pull/13188):

- `rs/moq-net/src/lite/subscriber.rs`:
  - `Parked` (lines 336-344): stores `waiting: Vec<(u64, lite::Group, Reading)>`, `opened: HashMap<u64, Result<Open, Error>>`, and `next: u64`.
  - `TrackEntry::accept_fill` (lines 446-464): drains `state.waiting` into `Open::Fill(reading)` when a single-group fill target arrives.
  - `TrackEntry::park` (lines 491-504): opens a `Reading` in `self.tail` (accounting `hdr.key` in the tail) and pushes `(ticket, hdr.clone(), reading)` onto `state.waiting`.
  - `TrackEntry::accept` (lines 507-526): drains `state.waiting`, calls `self.open_with_reading(&hdr, reading, version, now)` for each, and inserts into `state.opened`.
  - `TrackEntry::withdraw` (lines 552-574): currently removes `ticket` from `state.waiting` (`state.waiting.retain(|(waiting, _, _)| *waiting != ticket)`), dropping both the header and `Reading` without recording a loss in the copy once `accept` runs, even though `Reading::open` already accounted `hdr.key` in the subscription's tail.
  - `GroupRecv::poll_serve` (lines 1786-1826): decodes `lite::Group`, calls `entry.park`, waits on `Accept` while polling `self.reader.poll_reset(waiter)`, and on reset calls `entry.withdraw(*ticket, err, self.reader.evicted())`.
- `js/net/src/lite/subscriber.ts:3748-3815` (`runGroup`): awaits `this.#pending.get(group.subscribe)` before calling `tail.open(group.key)` or reading frames, so a stream reset while awaiting `TRACK_INFO` still enters the normal post-accept open-and-abort path once `TRACK_INFO` arrives.
- [#13188](https://github.com/moq-dev/moq/pull/13188) (still open) adds `MockSession::cut_group` in `rs/moq-net/tests/integration/support/mock.rs` and `rs/moq-net/tests/integration/group_reset.rs`, plus matching tests in `js/net/src/lite/subscriber.test.ts`.

Implementation steps:

1. **Retain failed parked headers with a flood bound in `rs/moq-net/src/lite/subscriber.rs`**:
   - When `TrackEntry::withdraw` runs while the ticket is still in `waiting` (before `accept` or `accept_fill`), do not silently drop the header: record the failed entry (its `lite::Group`, `Reading`, `err`, and `evicted` flag) so `accept` can open it in the copy and immediately call `opened.group.evict()` (when `evicted`) or `opened.group.abort(err)` (otherwise), reusing the exact same loss path as a stream that reset after `accept`.
   - Bound the retained failed-parked entries per pending subscription (since resetting a uni stream returns QUIC stream credit, a hostile peer could otherwise send unbounded reset-before-`TRACK_INFO` streams and grow memory without bound): past the bound, fail the subscription with a typed error so every reader sees it; never drop a failed header silently, since that is the loss this quest fixes. Document the bound and why resets escape stream-credit backpressure.
   - Check `TrackEntry::accept_fill` too: if a parked stream for a single-group fill target failed before `accept_fill` ran, ensure the fill is aborted/notified rather than hanging waiting for a stream that already reset (or confirm whether `accept_fill` can observe a failed parked stream and handle it cleanly).
   - Check `TrackEntry::Drop` and `Parked` cleanup so no leaked groups or stale entries remain when the subscription closes before `TRACK_INFO`.
2. **Add Rust integration tests (reusing `cut_group` from [#13188](https://github.com/moq-dev/moq/pull/13188))**:
   - Reproduce the issue steps in `rs/moq-net/tests/integration/group_reset.rs` (5 ms one-way latency, simulated time, publisher holding groups `0`, `1000`, `2000`, `pair.server_transport.cut_group(1000, 1)` before the viewer subscribes with `Range::ALL`):
     - Ordered reader receives `0`, recovers `1000`, and receives `2000` (no stall, no silent gap).
     - Unordered reader receives `0`, `1000`, and `2000` (no silent miss).
   - Add a reset-flood test sending many reset-before-`TRACK_INFO` group streams on one pending subscription to prove memory stays bounded and does not grow with flood count.
   - Add a test covering a parked stream resetting before `accept_fill` if reachable.
3. **Add a JS regression test in `js/net/src/lite/subscriber.test.ts`**:
   - Deliver a `GROUP` stream reset before answering `TRACK_INFO` on lite-07 and confirm `@moq/net` recovers the group for ordered and unordered readers without stalling or silently dropping it.

Verification:

- Confirm the new ordered and unordered Rust tests fail before the fix (reader stalls after group `0` / misses `1000`) and pass after it.
- Run `moq-net` integration tests (including `group_reset`) and `js/net` tests (`subscriber.test.ts`).
- Run `just check`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13188](https://github.com/moq-dev/moq/pull/13188) to merge (adds `MockSession::cut_group`, `rs/moq-net/tests/integration/group_reset.rs`, and per-reader group-reset retry limits)

## Closes

- [#13195](https://github.com/moq-dev/moq/issues/13195)
