# Propagate full-path min RTT and hop count via ROUTE and CLAIM

## Goal

Give every `kixel-00` and `moq-lite-08` endpoint full-path baseline `min_rtt`, exact hop count, and first-mile vs last-mile bufferbloat visibility without new streams, polling timers, per-track repetition, clock synchronization, or client/relay role divides. Carry strictly non-ranking `(min_rtt, hops)` along `ROUTE` and `CLAIM` (`ANNOUNCE`) following `Cost`'s exact uniform algebra, expose a consistent 60 s windowed `min_rtt` on transports and link-scoped `PROBE`, expose a dedicated 60 s one-way `arrivalLagMs` alongside round-trip `localBloatMs` in `@moq/watch`, and surface path RTT, hops, arrival lag, last-mile bloat, and transport badges in `<moq-watch-ui>` and `<moq-publish-ui>`.

Non-goals:
- Broadcast-scoped aggregated `PROBE(path)` or per-broadcast relay aggregation trees.
- Global viewer-count propagation on the transport (audience counting stays in `moq-stats` / server-side aggregation).
- Shared-trunk `min(estimated_rate)` bottleneck propagation across inter-relay links.
- Transport-level REMB / `target_bitrate` aggregation on `SUBSCRIBE` or `PROBE` (subscriber-driven publisher bitrate adaptation stays in application-layer `LISTEN`/`PUBLISH` `feedback.json` per [feedback-bitrate-adaptation.md](/quest/0.23.x/feedback-bitrate-adaptation.md)).
- Using `min_rtt` or `hops` to rank routes or claims (`Offer::rank` and `Claim::rank` remain unchanged so routing never oscillates on latency shifts).
- `moq-ffi` bindings (deferred until a binding caller adopts `RouteMeta`, matching [origin-scope/model.md](/quest/0.23/origin-scope/model.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` of [#15136](https://github.com/moq-dev/moq/issues/15136)):
- ✅ **Propagate strictly non-ranking `(min_rtt, hops)` on `ROUTE` and `CLAIM` (`ANNOUNCE`)** following `Cost`'s exact uniform `claim + route` algebra across full-mesh links (`Routing = 1`), scoped links, and edges (`Routing = 0`), with both `min_rtt` and `hops` encoded as `opt(i)` (`0` = unknown, `v + 1` = known) so `0 ms` loopback and `0` hops stay exact and any unreporting or legacy (`moq-lite-01..07` / `moq-transport`) hop yields `None` instead of misreporting a partial path as full-path (rejected: broadcast-scoped aggregated `PROBE(path)`, which breaks `kixel-net`/`moq-net` layering, builds a second stateful routing/loop-breaking tree, and exposes hostile path-probing/spoofing DoS; per-`GROUP` RTT headers, which repeat RTT on every group across multi-track sessions such as 10 audio tracks × 100 ms groups; per-frame wall-clock jitter, which breaks zero-copy frame forwarding and cannot measure propagation baseline; deadbanded live `srtt` in `CLAIM_UPDATE`/`ANNOUNCE_UPDATE`, which fans out noisy publisher RTT updates to non-subscribing prefix/directory listers).
- ✅ **Distinguish first-mile vs last-mile bufferbloat with two physically consistent, standing-queue-capable signals**: a consistent 60 s windowed `min_rtt` across every transport and link-scoped `PROBE` (`0x4`) giving round-trip last-mile bloat (`localBloatMs = max(0, rtt - min_rtt)`), paired with a dedicated 60 s sliding-baseline one-way arrival-lag tracker (`arrivalLagMs`) on media timestamps (instead of `AudioJitter`'s 2 s window or mixing one-way arrival excess with round-trip subtraction).
- ✅ **Keep REMB entirely in application-layer `LISTEN`/`PUBLISH` (`feedback.json`)**: add no `target_bitrate` or `max_bitrate` field to `SUBSCRIBE` or `PROBE` (rejected: monotonic `max_bitrate` on `SUBSCRIBE`/`SUBSCRIBE_UPDATE`; richer `min`/`max`/`avg`/`std` transport REMB aggregates).
- ✅ **Cross-repo follow-up filed:** [kixel-ai/quest#3067](https://github.com/kixel-ai/quest/issues/3067) to record *"Never reject, shrink, or defer an idea because of timelines, upcoming releases, or rewrite effort; judge designs on long-term technical merit alone"* in `kixel-ai/quest`'s `VISION.md` and `packages/cli/assets/CONTEXT.md`.

Execution sequence (steps 1–3 target `0.23` ahead of `kixel-00-wip` and `moq-lite-08-wip` wire freeze; step 4 is strictly internal Stats UI moved to `0.23.x` on 2027-01-01):
1. [Expose min_rtt across transports and link-scoped PROBE](/quest/0.23/path-rtt/transport-min-rtt.md) (`[M]`, ready immediately)
2. [Propagate non-ranking min_rtt and hops through ROUTE and CLAIM](/quest/0.23/path-rtt/route-min-rtt-and-hops.md) (`[M]`, requires `transport-min-rtt.md`)
3. [Expose full-path min_rtt, hops, and bloat attribution in moq-net, @moq/net, and @moq/watch](/quest/0.23/path-rtt/expose-path-rtt-and-hops.md) (`[M]`, requires `route-min-rtt-and-hops.md` and [origin-scope/model.md](/quest/0.23/origin-scope/model.md))
4. [Surface path RTT, hops, bloat attribution, and transport badge in watch and publish Stats UI](/quest/0.23.x/ui-path-rtt-stats.md) (`[S]`, `0.23.x`, requires `expose-path-rtt-and-hops.md`, closes [#15136](https://github.com/moq-dev/moq/issues/15136))

## Related

- [#15136](https://github.com/moq-dev/moq/issues/15136) - closed by [ui-path-rtt-stats.md](/quest/0.23.x/ui-path-rtt-stats.md)
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23.x/feedback-bitrate-adaptation.md) - settled application-layer REMB path over `LISTEN`/`PUBLISH`
- [Dynamic revocable origin::Scope in moq-net and @moq/net model](/quest/0.23/origin-scope/model.md) - introduces `RouteMeta` across Rust and JS where `(min_rtt, hops)` surfaces
