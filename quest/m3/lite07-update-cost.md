# [S] Bound a lite-07 publisher's work per SUBSCRIBE_UPDATE

## Goal

A `moq-lite-07` publisher in `rs/moq-net` applies a SUBSCRIBE_UPDATE with work linear in the ranges the update names, not in the subscription's live ranges times its in-flight groups, so a subscriber holding a full SUBSCRIBE of ranges (about 16K) cannot make each small update cost milliseconds. Measured before and after with a maximal subscription.

## Plan

Found by the lite-07 wire bounds audit ([moq-dev/moq#10074](https://github.com/moq-dev/moq/pull/10074)), which made `LiveRanges::apply` and `Applied::then` (`src/lite/subscribe.rs`) linear but left the publisher's side alone because [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) rewrites it.

- `TrackRun::update` (`src/lite/publisher.rs`) recomputes `inflight` on every edit by calling `track.covering(key)` per in-flight group, and the `covering` it reaches in `src/model/subscription/window.rs` walks every span and pending range, so each edit costs in-flight groups times live ranges.
- `Resolve::resolve` (`src/lite/publisher.rs`) recomputes the subscription's policy with `Policy::top` over every live range on each update, even before the reply starts.
- `TrackRun::edit` rebuilds the pinned ranges and `Bounds` for each range the edit names; check it stays linear in the edit.
- Start with a measurement: one subscription of about 16K open ranges with a few dozen groups in flight, then a stream of one-retune updates; report the cost per update. Fix only if it scales with the live ranges, by indexing in-flight groups by the ranges covering them or updating only the ranges the edit names. A bench sweep over the range count (beside `benches/ranges.rs`) is the breakage signal.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - rewrites `TrackRun` and the track accounting this would change
