# [L] A track lends its groups to another track without a second read

## Goal

One `TrackState` can insert another's group handles as they arrive, cheaply enough that a front with one reader costs no more than on `main`. Nothing uses it in production yet.

If it cannot match `main` at one reader, stop and put the measured trade to the maintainer before any later step lands.

## Plan

From the spike, [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050):

- The prototype's feeder costs about 56k instructions per front per group. It reads the source through a second `Cursor`, looks the handle up again, clones and compares `Upstream` twice per poll, and keeps the front's older demand subscription (`follow_demand`) beside its own. Push handles from the source as they land instead, and mirror `Upstream` only when its revision moves. Matching `main` at one reader is an estimate, not a measurement.
- A group handle reports its start, settling, presented time and eviction only to the track that owns it. A borrowing track needs those too, told after the source's locks are released.
- The source owns a lent group's bytes and eviction while it lives. Once it is replaced, the borrower takes over, so an orphaned group still expires and is never charged twice.
- The source cancels a group nobody reads. Hold a fetched group until the borrowing reader takes it.
- A source may hold several copies of one group. Lend the one that covers the frames asked.

Measure with `just bench-fanout` and the spike's `front-memory` example, over readers and groups.

Public API: none. Wire: none.

## Related

- [Spike: lock-free SPMC fanout ring and live-edge fast path](/quest/0.22.x/relay-fast-path-spike.md) - replaces the same per-reader reads
