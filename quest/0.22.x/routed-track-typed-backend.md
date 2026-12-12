# [L] Make CacheState unreachable from a routed track by type

## Goal

A front's routed logical track cannot reach cache-only code by construction, so the class of
`cached track state` panics that [moq-dev/moq#11096](https://github.com/moq-dev/moq/pull/11096)
fixed one entry point at a time cannot recur. Today `TrackState::cache_state()` and
`cache_state_mut()` `expect` a `Backend::Cached`, and about 550 call sites rely on no routed
track ever getting there, including reads parked on the cache before the front attaches routes.
Behavior stays the same: routed tracks answer every cache query empty and pay pool debt through
their readers' records.

## Plan

- First, build a front's routed `TrackState` with `Backend::Routed` from birth, so
  `Request::routes` no longer swaps the backend late (or allocates and drops a default
  `Box<CacheState>`), and delete the in-poll backend re-checks (`Consumer::poll_largest_after`'s `*_attached`,
  `poll_group`, `poll_grouped`, and `fetch_group`) that catch reads parked on the cache before
  the swap.
- Move the cache-only logic in `rs/moq-net/src/model/track/state.rs`, `miss.rs`, `cursor.rs`,
  `slot.rs`, `producer.rs`, and `fill.rs` onto `impl CacheState` (or functions taking
  `&CacheState`/`&mut CacheState` plus the shared fields they need), reached from one
  `match &mut self.backend` per entry point, and delete `cache_state()`/`cache_state_mut()`.
- Cover `Request::renew` on a routed track (the backend stays `Routed` with the old routes) and
  the routed `charge_debt` branch, which drops debt `owe_readers` leaves unpaid instead of
  carrying it as `pay_written` does; decide each by the shape the types force.
