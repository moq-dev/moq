# [S] Stop unbounded moq-lite-06 recovery loops when the relay cache cannot hold a group

## Goal

A `moq-lite-06` relay whose cache pool cannot retain a recovered group refuses the still-owed group terminally instead of re-subscribing upstream forever, while allowing later requests to succeed once demand ends.

Non-goals: pinning every read/recovered group globally in the cache pool, or routing legacy `lite-06` replay through flights.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12211](https://github.com/moq-dev/moq/issues/12211) (following `quest advise` guidance recorded on the issue).

Root cause:
- In `rs/moq-net/src/lite/subscriber/fills.rs`, `RangeFills` guards unholdable groups only inside the `if let Some(accounted) = accounted` branch (which requires an accounted subscription tail).
- In `moq-lite-06` per-run mode, completed recovery coverage is forgotten and outstanding runs are immediately requeued (~every 8 ms forever) when the pool evicts the recovered group as it lands (reachable both with `cache.capacity = 0` and under the default 10% headroom governor on low-memory hosts).

Guidance:

1. Share the existing `FillGroups::unfit()` / `TrackState::unholdable()` evidence across `RangeFills`' active (accounted-tail) and per-run (`lite-06`) paths in `rs/moq-net/src/lite/subscriber/fills.rs`.
2. When a recovered group cannot be retained by the cache pool, refuse the still-owed group terminally instead of issuing another upstream `SUBSCRIBE`, and clear that unholdable evidence once demand ends so a later request can succeed.
3. Reconcile the refusal error variant (`Refusal::Passing(StreamError::Evicted)` vs `StreamError::NotFound` currently inserted at `rs/moq-net/src/lite/subscriber/fills.rs:387`) so evicted unholdable groups report a consistent, accurate terminal error across both paths.
4. Add a deterministic `lite-06` regression test beside the existing no-room tests in `rs/moq-net/src/lite/subscriber/tests.rs` asserting a terminal reader error, no further upstream `SUBSCRIBE`, and recovery succeeding on a later request once demand ends and capacity returns; keep sufficient-capacity recovery, `lite-07`, and `transport-18` as controls.
5. Check whether `rs/moq-net/src/lite/subscriber/fills.rs` falls under the `verify-subscribe` TLA+ skill's Coverage table and run `verify-subscribe` if covered.

Public API: none. Wire: none.

## Closes

- [#12211](https://github.com/moq-dev/moq/issues/12211)
