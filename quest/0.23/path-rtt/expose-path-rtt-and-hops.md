# [M] Expose full-path min_rtt, hops, and bloat attribution in moq-net, @moq/net, and @moq/watch

## Goal

Surface cumulative full-path `min_rtt` and `hops` symmetrically on `origin::RouteMeta` / `broadcast::Consumer` in `rs/moq-net` and `Origin.RouteMeta` / `Broadcast.Consumer` in `@moq/net` (combining the route's upstream `(min_rtt, hops)` with the local link's 60 s windowed `min_rtt` and `+1` hop, preserving `None`/`undefined` when any hop is unknown), and expose `pathMinRttMs`, `pathRttMs`, `hops`, `localMinRttMs`, `localBloatMs` (round-trip `Viewer <-> Edge` queue excess), and a dedicated 60 s sliding-baseline one-way `arrivalLagMs` (standing-queue-capable arrival excess from media timestamps) on `@moq/watch`'s `PlayerQuality.transport`, verified end-to-end across 0-, 1-, and 3-relay clusters and standing first-mile vs last-mile bufferbloat tests.

Non-goals: `<moq-watch-ui>` and `<moq-publish-ui>` DOM rendering (owned by [ui-path-rtt-stats.md](/quest/0.23/path-rtt/ui-path-rtt-stats.md)), `moq-ffi` bindings, subtracting round-trip `localBloatMs` from one-way `arrivalLagMs`, or REMB / bitrate control (stays in [feedback-bitrate-adaptation.md](/quest/0.23.x/feedback-bitrate-adaptation.md)).

## Plan

Settled in [path-rtt/README.md](/quest/0.23/path-rtt/README.md) (2026-12-31, maintainer): combine `ROUTE`/`CLAIM` `(min_rtt, hops)` with local link `PROBE` `(rtt, min_rtt)` and a dedicated 60 s one-way media-timestamp arrival-lag baseline (rather than `AudioJitter`'s 2 s `WINDOW`, which intentionally forgets standing delay steps) so every viewer and app (`moq.watch`, `hang.live`, `Fleet`, `MoQ Boy`, `Voice AI`) reads full-path RTT, hop count, standing one-way arrival lag, and round-trip last-mile bloat with zero app-layer ping plumbing and zero clock sync.

### 1. Rust `moq-net` & JS `@moq/net` public API (mirrored per `AGENTS.md` Cross-Package Sync)

- **Rust (`rs/moq-net`):**
  - Add `pub min_rtt: Option<Duration>` and `pub hops: Option<u8>` to `origin::RouteMeta` (introduced by [origin-scope/model.md](/quest/0.23/origin-scope/model.md)) and expose reactive/current access on `broadcast::Consumer` (e.g. `meta()` / `route()` returning updated `RouteMeta` across route failover and trunk `min_rtt` updates).
  - For a claim received over a remote session, combine the claim's upstream `(min_rtt, hops)` with that session's local 60 s windowed `min_rtt` (from `Metrics::min_rtt()` or `PROBE.min_rtt`) and `+1` hop:
    - Local in-process broadcast (`0` links): `hops = Some(0)`, `min_rtt = Some(Duration::ZERO)`.
    - Remote session: `hops = claim.hops.map(|h| h.saturating_add(1))`; `min_rtt = claim.min_rtt.zip(local_min_rtt).map(|(u, l)| u.saturating_add(l))` (so any legacy `moq-lite-01..07` / `moq-transport` hop yields `None` for both `hops` and `min_rtt`, never a partial sum).
  - Wire `rattle/moq_host` / `moq-relay` session drivers so `moq-lite-08` and `kixel-00` sessions feed `Metrics::min_rtt()` into `Port` and preserve `RouteMeta` updates on failover and trunk `min_rtt` shifts.
- **JS (`js/net` / `@moq/net`):**
  - Mirror `minRtt?: Duration` and `hops?: number` on `Origin.RouteMeta` and `Broadcast.Consumer` (reactive `Getter` so route failovers and trunk `min_rtt` updates propagate live without resubscribing), updating `js/net/api/index.api.md`.
  - Use `connection.probe.minRtt` (60 s windowed minimum from [transport-min-rtt.md](/quest/0.23/path-rtt/transport-min-rtt.md)) for the local hop; leave `minRtt` / `hops` `undefined` when upstream `claim` or local `minRtt` is absent.

### 2. `@moq/watch` `PlayerQuality.transport` path RTT and standing bloat visibility (`js/watch/src/quality.ts`)

- Extend `PlayerQuality["transport"]` (`js/watch/src/quality.ts:97-107`, updating `js/watch/api/index.api.md`) with cleanly nested, physically consistent millisecond fields alongside existing `transport`, `rttMs`, `estimatedRecvBps`, and `grantBps`:
  - `hops?: number`: total hops from publisher to viewer (`RouteMeta.hops`, `undefined` if any hop was legacy/unreporting).
  - `pathMinRttMs?: number`: full-path baseline `min_rtt` (`RouteMeta.minRtt`, `undefined` when any hop is unknown).
  - `pathRttMs?: number`: live full-path RTT estimate (`pathMinRttMs + localBloatMs` when both known, i.e. upstream baseline `min_rtt` plus local `rttMs`; `undefined` when `pathMinRttMs` is unknown).
  - `localMinRttMs?: number`: local `Viewer <-> Edge` 60 s windowed `min_rtt`.
  - `localBloatMs?: number`: `Math.max(0, rttMs - localMinRttMs)` (live round-trip last-mile queue excess).
  - `arrivalLagMs?: number`: live **one-way** standing arrival lag defined as `Math.max(0, min_1s(arrival_ms - media_ms) - min_60s(arrival_ms - media_ms))`, using a short ~1 s minimum window (canceling publisher burst/flush cadence!) against a dedicated **60 s sliding minimum** (`6 x 10 s` buckets, matching `moq-net` ingress `drift` in `doc/concept/stats.md`) observed at frame arrival on timed media tracks (resetting on track/rendition/broadcast switch or timestamp jump, and never borrowing `AudioJitter`'s 2 s `WINDOW`). Because both terms take the minimum of `arrival_ms - media_ms`, a constant 100 ms publisher flush cadence cancels out to ~0 ms on a clean path while a standing first-mile or last-mile queue stays visible for a full 60 s; comparing `arrivalLagMs` (one-way total) beside `localBloatMs` (round-trip last-mile) distinguishes first-mile vs last-mile congestion cleanly without subtracting incompatible one-way and round-trip units.
- Keep all observation demand-driven inside `observeQuality` (`js/watch/src/quality.ts:171`) so unwatched players open zero `PROBE` streams and run zero timers.

### 3. Verification

- **Multi-hop integration tests (Rust `rs/moq-net` / `rs/moq-relay` + JS `js/net` / `js/watch`):**
  - 0-relay (direct `Publisher <-> Viewer`), 1-relay (`Publisher <-> Relay <-> Viewer`), and 3-relay (`Publisher <-> Ingest <-> Core <-> Edge <-> Viewer`) topologies with deterministic simulated link delays (`kio` manual clock / `moq-shaper`) assert exact `hops` (`1`, `2`, `4`) and `pathMinRttMs` matching the controlled sum of hop delays within tolerance.
  - Route failover and trunk-delay shift tests: moving a broadcast from a 3-relay path (120 ms) to a 1-relay path (30 ms), AND shifting an intermediate trunk link's delay from 30 ms to 90 ms (after the 60 s window rotates) with unchanged rank, both update `RouteMeta.{min_rtt, hops}` and `PlayerQuality.transport` live without restarting subscriptions.
  - Mixed-version test: any broadcast crossing a `moq-lite-07` or `moq-transport` hop (whether client or relay) yields `min_rtt = None` and `hops = None` (`pathMinRttMs = undefined`, `hops = undefined`) rather than under-reporting a partial path.
  - **Standing bufferbloat attribution test (first-mile vs last-mile, sustained >10 s past `AudioJitter`'s 2 s window):**
    - Inject +250 ms standing bufferbloat for 15 s on `Publisher <-> Ingest` (clean last mile): assert `arrivalLagMs` rises by ~250 ms and remains elevated across the full 15 s while `localBloatMs` stays low (~0 ms).
    - Inject +250 ms standing bufferbloat for 15 s on `Edge <-> Viewer` (clean first mile): assert both `localBloatMs` (~250 ms) and `arrivalLagMs` rise and remain elevated across the full 15 s.
    - Clean path with bursty 100 ms publisher flush cadence: assert steady-state `arrivalLagMs` stays near 0 ms (the ~1 s minimum cancels the burst spread).
- Run `just check`, `just test interop --all`, and `just js test`.

Public API: additive `min_rtt` and `hops` on `moq_net::origin::RouteMeta` / `broadcast::Consumer` and `@moq/net` `Origin.RouteMeta` / `Broadcast.Consumer`, plus additive `hops`, `pathMinRttMs`, `pathRttMs`, `localMinRttMs`, `localBloatMs`, and `arrivalLagMs` fields on `@moq/watch` `PlayerQuality.transport`. Wire: none.

## Required

- [Propagate non-ranking min_rtt and hops through ROUTE and CLAIM](/quest/0.23/path-rtt/route-min-rtt-and-hops.md) - provides wire & Rattle/Rust/JS `Claim` `(min_rtt, hops)` propagation
- [Dynamic revocable origin::Scope in moq-net and @moq/net model](/quest/0.23/origin-scope/model.md) - introduces `origin::RouteMeta` / `Origin.RouteMeta` across Rust and JS on top of the Rattle cutovers

## Related

- [#15136](https://github.com/moq-dev/moq/issues/15136) - public Rust/JS API and `@moq/watch` quality layer
- [Surface path RTT, hops, bloat attribution, and transport badge in watch and publish Stats UI](/quest/0.23/path-rtt/ui-path-rtt-stats.md) - renders these fields in `<moq-watch-ui>` and `<moq-publish-ui>`

## Hosts

- linux - multi-hop Rust<->JS interop and shaped bufferbloat tests
- x86_64
- aarch64
