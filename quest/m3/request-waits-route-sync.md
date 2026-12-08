# [M] An origin request waits for covering routes to sync before a local claim answers

## Goal

`origin::Consumer::request` (`rs/moq-net/src/model/origin.rs`, driven by `Requesting::poll_ok`) waits for its covering route discovery (`path_routes`) to sync before invoking a local covering `Claim` or picking a priced (`cost > 0`) local route, so local and peer routes rank together and a high-cost or full local claim or priced route does not refuse or capture a request when a peer is about to report a cheaper route. Minimum-cost (`cost == 0`) exact local broadcasts (`Producer::route` with default cost 0) remain exempt and still resolve immediately without paying a peer-sync RTT.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan a fix in `moq-net`, since claims and `request` are public API that any origin which both claims and peers can hit (rejected: close it as `kixel.ai`-specific).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ exempt minimum-cost (`cost == 0`) exact local `Route`s (`Producer::route` at default cost 0) from waiting and wait for `discovery.poll_synced()` before invoking a local `Claim` or selecting a priced (`RouteOptions::with_cost` > 0) exact local `Route` in `Requesting::poll_ok` (rejected: invoking local `Claim` eagerly and retrying after `poll_synced` only on `Unroutable` refusal, which still triggers handler side effects and cannot stop an expensive local claim that accepts; holding cost-0 exact local `Route`s too; Drop).

Scenario (seen at `fe8bcbef93`): a host with one origin claims `pipe/u` at a high cost because it is full, another host claims `pipe/u` cheaply through a relay, and a request on the full host for `pipe/u/text/a` gets refused by its own claim before the relay's routes sync.

Guidance:
- All logic belongs in `rs/moq-net/src/model/origin.rs` (`Consumer::request` and `Requesting::poll_ok`), not in `reconnect.rs`.
- Minimum-cost (`cost == 0`) exact local `Route`s resolve immediately (preserving creation-time delivery for local broadcasts with zero peer-sync RTT, since no peer route can have lower cost). When only a local `Claim` or a priced (`RouteOptions::with_cost` > 0) exact local `Route` covers the path and `discovery.poll_synced(waiter)` is still pending, defer issuing the `Lookup` or selecting the priced route until `discovery` syncs (or a cost-0 route arrives), then rank local and peer routes together.
- The wait is bounded by sync, which each session reports through MoQ, so add no timer. Versions that cannot mark the sync boundary, local-only origins, and offline sessions with no active `Snapshot` count as synced as `poll_synced` documents.
- Check JS `origin.ts` / `connection/reload.ts` if JS has an equivalent `request()`: note `Reload` holds a disconnected `consume.snapshot(Path.empty())` while enabled and offline, which must not hang local-only requests.
- Test on a paused clock: the full-host scenario routes to the cheaper peer without invoking the full local claim, a cost-0 exact local `Route` resolves immediately without waiting for sync, a priced (`with_cost(10)`) exact local `Route` waits for sync and yields to a cheaper peer route, and a request whose only route is a local `Claim` resolves once synced.
- Once fixed, the workaround in the downstream caller (draining `scope(path).covering().with_hidden(true).routes()` until `poll_synced` before requesting) can be removed. Note it in the PR.

Public API: none (behavior change). Wire: none.

## Closes

- [#10470](https://github.com/moq-dev/moq/issues/10470)
