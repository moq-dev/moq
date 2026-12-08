# [L] Implement ranked-reader warm-pull selection on kixel-00-wip

## Goal

Relays implement the ranked-reader warm-pull selection proved in [warm-model-kla](/quest/m3/cache-routing/warm-model-kla.md) over `kixel-00-wip` on top of [track failover](/quest/m3/route-health/failover.md)'s shared per-Instance copy layer, exporting warm-selection metrics and holding the ported growth, drone, ring, and region simulator sweeps.

## Plan

Split from `quest/m3/cache-routing/select.md` on 2026-12-07 (maintainer, `/quest-plan`) so model/proof settlement (`warm-model-kla.md`) lands before wire and production wiring.

Steps:
- Specify and implement the `kixel-00-wip` wire extensions settled in [warm-model-kla](/quest/m3/cache-routing/warm-model-kla.md): opt-in multicast-demand adverts ordered on Kixel's Route Stream (keeping Kixel's core unicast FIB media-agnostic), warm rank `(draining, Reverse(priority), cost, Node ID)` on MoQ-service `SUBSCRIBE`/answers and updates, and optional Instance warm queries. Nothing `moq-lite-07` freezes changes.
- Implement production warm-copy selection in `rs/moq-net`/`rs/moq-wire`/`rs/kixel-wire` atop the shared per-Instance copy layer from [track failover](/quest/m3/route-health/failover.md), honoring the settled per-track/catalog exclusions, split-horizon rule, asymmetric link pricing, and `(draining, Reverse(priority), cost)` ordering.
- Export upstream copies held, choices by cause (join, advert/answer, rank change, route change, parent lost upstream, query answer), moves, and adverts/rank updates sent and held through `moq-relay`'s metrics.
- Port the growth, drone, ring, and region simulator sweeps as acceptance tests (`just test mesh-replay --new <its relay>`) and run `just check`, `just drafts check`, and `just test interop --all`.
- Check `AGENTS.md`'s "a cache only makes things faster" wording with the maintainer if warm neighbour selection needs a clarifying clause.

Public API: additive relay warm-cost configuration and metrics. Wire: opt-in multicast-demand adverts on Kixel's Route Stream and warm rank on MoQ-service `SUBSCRIBE`/answers in `kixel-00-wip` (wire phase).

## Waiting

- Maintainer: open `version.json` `phase = "wire"` (verify `version.json` reports `"phase": "wire"`).

## Required

- [Warm-pull model and WarmSettle.tla retirement](/quest/m3/cache-routing/warm-model-kla.md) - settles the five structural gaps and proves the ranked-reader rules in `kla::live`
- [Track failover](/quest/m3/route-health/failover.md) - owns the shared per-Instance copy layer below `Front` that ranked-reader routing reuses
- [MoQ service](/quest/m3/kixel-net/moq-service.md) - defines the `kixel-00-wip` MoQ service framing that warm rank on `SUBSCRIBE` extends
