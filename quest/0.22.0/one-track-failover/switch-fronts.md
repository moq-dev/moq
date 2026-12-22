# [L] Fronts feed one logical track

## Goal

Every front feeds one logical track from its serving route and its readers are plain subscribers, with the full `moq-net` suite and `resume_model.rs` passing.

## Plan

Start from the feeder in [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050). What it leaves out:

- **Draining:** a front that ends keeps feeding from its last copy until that settles or nobody reads it. The prototype aborts at once and loses the last group (`session_close`).
- **Switching:** the outgoing copy finishes its groups below the switch, as a capped copy does today, instead of being cancelled and fetched again.
- **Drops:** the logical track never reports a drop for a group a reader already took. That caused three `resume_model.rs` failures.
- **Source facts:** the largest object, given-up gaps, skips and the narrowest judging budget carry over, so a relay reads as its source does (`publisher_accounting`, `range_table`, `ietf/publisher/serve_tests`).
- **Fetches:** one sent before the track's info arrives still goes out with it, and a run of history goes out as fetches.
- **Recovery:** for a lent group, `Recover` judges from the logical track, which the prototype left out. It keeps judging from `Reader` and `RoutedState` for the old engine. The [`stale_model`](/rs/moq-net/src/model/resume/test/stale_model.rs) proof ([moq-dev/moq#13001](https://github.com/moq-dev/moq/pull/13001)) covers that rule today: keep it passing, and run the same histories over the new feed.
- **Parity:** standbys, route health, audience stats and datagrams.

One meaning changes: a reader capped below the switch now ends cleanly when the last route fails, as a plain cursor does. Update `resume_model.rs` to say so.

The old engine stays compiled and tested, so the TLA+ models and coverage tables that name it stay true until their proofs replace them.

Run the spike's `report` model test at several seeds, `just bench-fanout`, and `just test interop --all`.

Public API: none. Wire: none.

## Required

- [A track lends its groups to another track without a second read](/quest/0.22.0/one-track-failover/feed-cost.md) - supplies the feed, and shows a front with one reader costs no more
- [A track's combined demand says where each reader stands](/quest/0.22.0/one-track-failover/reader-demand.md) - lets one subscription resume every reader

## Related

- [Relays pull each broadcast from a warm copy, ranked by reader](/quest/0.23/cache-routing/select.md) - also wants one shared copy per track
