# [S] Use per-prefix ranking index for rooted lite-06 cursors in OriginState::sync_cursor

## Goal

Use `Entries`'s per-prefix ranking index in `OriginState::sync_cursor` when a cursor presents a stacked prefix at its root (`presented.is_empty()`), eliminating the O(N) full re-rank per `ANNOUNCE_START`/`ANNOUNCE_END` for `lite-06` and rooted cursors (even when ancestor prefixes also carry claims), and extend `rs/moq-net/benches/claims.rs` to sweep stacked claims at a cursor's root.

Non-goals: JS `Routed` and `BroadcastCache` incremental ranking (owned by `/quest/m3/claim-arrival-rank.md`) or `RouteTable::best_route` grant-change scans (`/quest/m3/announce-state-cost.md`).

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11198](https://github.com/moq-dev/moq/issues/11198)): ✅ prioritize this standalone Rust DoS-hardening fix in `0.22.0` ahead of parked [claim-arrival-rank](/quest/m3/claim-arrival-rank.md) (rejected: `0.22.x`; leaving it to parked `m3`).

- In `rs/moq-net/src/model/origin.rs:7874-7904`, `OriginState::sync_cursor` only uses `Entries`'s per-prefix index for `presented.is_empty() == false` and (since PR `#11221`) for `own && cursor.root.is_empty()`. Every other rooted cursor (`NodeFilter::Any` rooted at a stacked prefix `P` or `""`, such as `moq-lite-06` listing `P`, and rooted `NodeFilter::Own` cursors) falls through to line `7894` `cursor.best(&cursor.root, routes.covering(&cursor.root))`, running an O(N) scan (`origin.rs:2245-2253`) on every `ANNOUNCE_START`/`ANNOUNCE_END`.
- **Edge case to avoid:** falling back to `TableCursor::best` whenever *any* ancestor prefix has a claim still degrades to O(N) if an attacker places 1 claim on an ancestor alongside N stacked claims at `cursor.root`. Because `Entries::ranking` already orders by `Reverse(specificity)` and hashes `entry.prefix == cursor.root` for claims filed at `cursor.root`, query `cursor.root`'s indexed `Entries::best` (and `best_own`) directly when `cursor.root` holds the winning specificity tier, or combine each ancestor node's indexed best across the `<= 32` ancestor prefixes without ever linearly scanning N stacked claims at one prefix.
- Verify exact equivalence against the full `TableCursor::best` oracle across random sequences of arrivals, updates, drains, epoch restarts, exclusions, and ancestor+root mixes (including proptests).
- Extend `rs/moq-net/benches/claims.rs` to sweep stacked claims at a cursor's root (both with and without an ancestor claim) and confirm flat per-announce cost up to `Limits::announces`.

Public API: none. Wire: none.

## Closes

- [#11198](https://github.com/moq-dev/moq/issues/11198)

## Related

- [A route arrival re-ranks only what it changes](/quest/m3/claim-arrival-rank.md) - covers the remaining JS `Routed` / `BroadcastCache` ranking work
- [Bound a lite-07 peer's per-announcement cost at the announce cap](/quest/m3/announce-state-cost.md) - covers grant changes and `best_route`
