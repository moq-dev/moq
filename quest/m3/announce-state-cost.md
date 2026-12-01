# [M] Bound a lite-07 peer's per-announcement cost at the announce cap

## Goal

In `rs/moq-net`, an ANNOUNCE_START, ANNOUNCE_UPDATE, or ANNOUNCE_END a lite-07 peer sends costs work independent of how many claims the session already holds, and an ANNOUNCE_REQUEST edit or a grant change costs work in what it changes rather than in every prefix and mount held, up to `Limits::announces` (default 100,000, `src/session.rs`), and the memory a session's claims hold follows from what the peer sent rather than from the announce count alone. Measured before and after at the cap.

## Plan

Found by the lite-07 wire bounds audit ([moq-dev/moq#10074](https://github.com/moq-dev/moq/pull/10074)); measured in release builds with the test-only router checks (`relay.rs` `done()` and `revise()`'s history copy) turned off, since both cost O(state) per input in tests.

- Many claims at one path with fresh identities: `Routed::serve` (`src/lite/subscriber/routed.rs`) calls `origin.forward`, whose `OriginState::sync_route` (`src/model/origin.rs`) collects and sorts every entry at the prefix whenever an announce cursor shows it, which a relay always has. `RouteTable::entry`, `entry_mut`, and `remove` also find a route by id with a linear scan. With one cursor, a ~20-byte START or END costs 44 µs at 300 claims at the path, 188 µs at 3,000, and 1.7 ms at 30,000, against 2.7 µs when paths differ. Key each prefix's entries by route id and keep the ranking ordered as entries change instead of re-sorting.
- An 18-byte ANNOUNCE_START can resolve through `PathRef` (base and keep) to a ~4 KB path, about 12.8 KB of RSS per claim against 8.8 KB for a short literal path, so the default cap allows about 1.3 GB per session. CPU stays linear in path bytes.
- Not yet measured: how often a peer can change a session's permit (each `AuthOk` replaces a token's grant), and what that costs. Only the server a client authenticates to sends `AuthOk`. On the subscriber side, `Routed::limit` re-files every claim, and `asks()` and the `permit.beyond()` loop in `src/lite/subscriber/routed.rs` scan the grant against local wants. On the publisher side, `Answer::regranted` (`src/lite/publisher/routed.rs`) scans every mount for every prefix and all told claims for each mount it removes, and `renarrow` checks each prefix against the pending removals with `Vec::contains`: skip the mount scan when nothing dropped, index mounts and told claims by prefix, and make the removals a set.
- `Answer::request`'s final part rebuilds the prefix map and the relative set and rechecks nesting and size over every prefix held, so each one-prefix edit costs the whole set (about 13K prefixes at most, one edit per round trip). Keep the set and a running `RequestSize` on `Answer`, and check nesting only for new adds against `by_path`.
- Benchmark sweep: claims at one path and path bytes per claim, beside `benches/announce.rs`.

Public API: none expected. Wire: none.

## Waiting

- Maintainer: How should a session's announce state be bounded, given that compressed paths let an 18-byte ANNOUNCE_START hold a ~4 KB path (about 1.3 GB per session at the default 100,000 announces)?
  - Budget announce state in path bytes as well as count, refusing past it like the count cap (Recommended) - the bound then follows from what the peer sent, as the audit's rule asks, with no change for sessions announcing ordinary paths
  - Keep the count cap alone and document the per-session worst case - no new limit, but the memory bound stays a product of two constants
  - Lower the default `Limits::announces` - simplest, but also caps sessions with many short paths
