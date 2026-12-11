# [S] Use per-prefix ranking index for rooted lite-06 cursors in OriginState::sync_cursor

## Goal

Use `Entries`'s per-prefix ranking index in `OriginState::sync_cursor` when a cursor presents a stacked prefix at its root (`presented.is_empty()`), eliminating the O(N) full re-rank per `ANNOUNCE_START`/`ANNOUNCE_END` for `lite-06` and rooted cursors (even when ancestor prefixes also carry claims), and extend `rs/moq-net/benches/claims.rs` to sweep stacked claims at a cursor's root.

Non-goals: JS `Routed` and `BroadcastCache` incremental ranking (owned by `/quest/0.22.x/claim-arrival-rank.md`) or `RouteTable::best_route` grant-change scans (`/quest/0.22.x/announce-state-cost.md`).

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11198](https://github.com/moq-dev/moq/issues/11198)): ✅ prioritize this standalone Rust DoS-hardening fix in `0.22.0` ahead of parked [claim-arrival-rank](/quest/0.22.x/claim-arrival-rank.md) (rejected: `0.22.x`; leaving it to parked `m3`).

- In `rs/moq-net/src/model/origin.rs:7874-7904`, `OriginState::sync_cursor` only uses `Entries`'s per-prefix index for `presented.is_empty() == false` and (since PR `#11221`) for `own && cursor.root.is_empty()`. Both remaining rooted-cursor branches scan all covering claims in O(N) on every `ANNOUNCE_START`/`ANNOUNCE_END`:
  - Rooted `NodeFilter::Own` (`cursor.root != ""`) hits `origin.rs:7886-7893`, which filters out every `entries.dominated(entry)` claim before calling `cursor.best`.
  - Rooted `NodeFilter::Any` (`lite-06` and non-own cursors rooted at `P` or `""`) hits `origin.rs:7894` (`cursor.best(&cursor.root, routes.covering(&cursor.root))`).
- **Edge cases to preserve:**
  1. Falling back to a full scan whenever *any* ancestor prefix has a claim still degrades to O(N) if an attacker places 1 claim on an ancestor alongside N stacked claims at `cursor.root`.
  2. A claim filed at `live/cam` with `Above = 1` competes in the same effective prefix tier as a claim filed at `live`; reducing each filing node independently to a single winner can bypass the cross-filing `Epochs::of` check and select a stale route after a publisher restart. Preserve cross-filing `Epochs::of` eligibility (and effective-prefix tiering) at `cursor.root` before selecting the winning claim.
  3. On the rooted `NodeFilter::Own` branch (`origin.rs:7886-7893`), preserve the `!entries.dominated(entry)` filter so a dominated legacy transit claim suppressed by PR `#11221` is never advertised.
- Verify exact equivalence against the full `TableCursor::best` oracle (including the `entries.dominated` filter for `NodeFilter::Own` cursors) across random sequences of arrivals, updates, drains, `Above > 0` cross-filing epoch restarts, exclusions, and ancestor+root mixes (including proptests).
- Extend `rs/moq-net/benches/claims.rs` to sweep stacked claims at a cursor's root (both with and without an ancestor claim) and confirm flat per-announce cost up to `Limits::announces`.

Public API: none. Wire: none.

## Closes

- [#11198](https://github.com/moq-dev/moq/issues/11198)

## Related

- [A route arrival re-ranks only what it changes](/quest/0.22.x/claim-arrival-rank.md) - covers the remaining JS `Routed` / `BroadcastCache` ranking work
- [Bound a lite-07 peer's per-announcement cost at the announce cap](/quest/0.22.x/announce-state-cost.md) - covers grant changes and `best_route`
