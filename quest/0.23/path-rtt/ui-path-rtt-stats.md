# [S] Surface path RTT, hops, bloat attribution, and transport badge in watch and publish Stats UI

## Goal

Surface full-path RTT (`pathRttMs` / `pathMinRttMs` baseline), hop count, standing one-way `arrivalLagMs` alongside round-trip `localBloatMs`, and the active transport badge (`WebTransport` / `WebSocket` / etc.) inside `<moq-watch-ui>`'s built-in Stats tab (`js/watch/src/ui/stats.ts`), surface local `Round trip` (`connection.probe.rtt` / `minRtt`) and `Transport` inside `<moq-publish-ui>`'s built-in Stats tab (`js/publish/src/ui/components/stats-tab.ts`), and document the feature in `doc/` so `moq.watch`, `moq.pub`, and embedders get end-to-end latency visibility automatically without custom overlays.

Non-goals: modifying downstream `moq-dev/demos` or `moq-dev/hang.live` repos directly (file a short follow-up note/issue if downstream sites want to delete custom overlays once `0.23` publishes), or adding wire/protocol changes.

## Plan

Settled in [path-rtt/README.md](/quest/0.23/path-rtt/README.md) and [#15136](https://github.com/moq-dev/moq/issues/15136) (comment 2): `<moq-watch-ui>` and `<moq-publish-ui>` already ship built-in Stats tabs consumed directly by `moq.watch` and `moq.pub`, so surfacing path RTT, hops, arrival lag, last-mile bloat, and transport badges there delivers immediate visibility everywhere with zero duplicated demo UI.

### 1. `<moq-watch-ui>` Stats tab (`js/watch/src/ui/stats.ts`)

- In the Network card (`js/watch/src/ui/stats.ts:60-68`):
  - Render `Transport` from `quality.transport.transport` (e.g. `WebTransport`, `WebSocket`, `QUIC`).
  - Render `Path RTT` showing full-path RTT (`pathRttMs`) alongside its baseline (`pathMinRttMs`) and `hops` (e.g. `112 ms (min 108 ms, 3 hops)`), clearly labeling it as an estimate and gracefully falling back to `-` / edge-only display when `pathMinRttMs` is `undefined` (e.g., across a legacy `moq-lite-01..07` / `moq-transport` hop).
  - Keep `Edge RTT` (`rttMs`, local `Viewer <-> Edge` hop, plus `+X ms` last-mile bloat from `localBloatMs` when elevated) clearly labeled beside `Path RTT` so the local leg and full path are unambiguous, and plot the RTT graph cleanly.
  - Render `Arrival lag` (`arrivalLagMs`, one-way 60 s standing arrival excess) beside `Edge RTT` / `localBloatMs` so operators and viewers can distinguish upstream/first-mile congestion (`arrivalLagMs` high while `localBloatMs` is low) from last-mile congestion (`localBloatMs` high) without mixing incompatible one-way and round-trip units.
- Ensure `<moq-watch-ui>` continues observing `watch.out.quality` only while the Stats tab is open (preserving zero idle `PROBE` overhead).

### 2. `<moq-publish-ui>` Stats tab (`js/publish/src/ui/components/stats-tab.ts`)

- In the Connection card (`js/publish/src/ui/components/stats-tab.ts:48-52`):
  - Render `Transport` from `connection.transport` and `Round trip` from `connection.probe` (`rtt` and `minRtt` baseline when available).
  - Subscribe to `connection.probe` strictly within the Stats tab's `parent` `Effect` (only while the Stats tab is mounted/open) so an idle `<moq-publish>` without Stats open still opens zero `PROBE` streams (`js/publish/src/element.test.ts:215`).

### 3. Docs and verification

- Update `doc/concept/routing.md`, `doc/concept/stats.md`, `doc/lib/js/watch.md`, and `doc/lib/js/publish.md` to document `ROUTE`/`CLAIM` `(min_rtt, hops)`, `RouteMeta`, `PlayerQuality.transport` path-RTT, `localBloatMs`, and `arrivalLagMs` fields, and the Stats tab rows.
- Extend `js/watch/src/ui/stats.test.ts` and add `<moq-publish-ui>` Stats tab tests covering:
  - Full-path RTT + baseline + hops + transport badge rendering.
  - Graceful fallback when `pathMinRttMs` is absent (legacy hop).
  - `Arrival lag` and `localBloatMs` display for first-mile vs last-mile congestion.
  - Demand-gated `connection.probe` observation in `<moq-publish-ui>` (no `PROBE` when Stats tab is closed; cleans up on close).
- Run `just js check`, `just js test`, and `just check`.

Public API: none (internal Stats tab UI additions in `@moq/watch/ui` and `@moq/publish/ui`). Wire: none.

## Required

- [Expose full-path min_rtt, hops, and bloat attribution in moq-net, @moq/net, and @moq/watch](/quest/0.23/path-rtt/expose-path-rtt-and-hops.md) - supplies `PlayerQuality.transport` path RTT, hop count, and bloat attribution

## Closes

- [#15136](https://github.com/moq-dev/moq/issues/15136)

## Related

- [Expose min_rtt across transports and link-scoped PROBE](/quest/0.23/path-rtt/transport-min-rtt.md) - supplies `connection.probe.minRtt` rendered in `<moq-publish-ui>`
