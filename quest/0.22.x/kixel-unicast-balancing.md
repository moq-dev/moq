# [S] Add U2 equal-cost Service::Stream balancing and NO_CAPACITY rerouting

## Goal

`rs/kixel-net` and `rs/moq-relay` distribute unicast `Service::Stream` dials across equal-cost claims using random or power-of-two-choices (P2C) tie-breaking (U2) and optionally reroute a pre-bytes `REFUSE(NO_CAPACITY)` dial onto another eligible equal-cost next hop before failing back to the dialer, enabling pooled stateless action hosts to scale horizontally.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` for [#12656](https://github.com/moq-dev/moq/issues/12656)):
- ✅ Defer U2 equal-cost random/P2C tie-breaking and automatic relay-side rerouting on `NO_CAPACITY` out of the initial `Service::Stream` MVP PR so pooled stateless action hosts land cleanly as a follow-up (rejected: bundling U2 into the initial `Service::Stream` PR).

Decided 2026-12-25 (maintainer):
- ✅ Pull U2 equal-cost balancing and `NO_CAPACITY` rerouting into `0.22.x` (additive, zero wire change and zero breaking API) so 1:1 `Service::Stream` balancing ships alongside the `0.22.x` `kixel-00-wip` Rust MVP work (rejected: waiting for `0.23`).

Steps:
- Extend `rs/kixel-net`'s `Service::Stream` route selection to keep all minimum-cost eligible candidates for the longest-prefix match and select among equal-cost ties via random or power-of-two-choices (P2C, preferring lower in-flight stream count), keeping selection deterministic under seeded simulation tests.
- Support bounded relay-side retry on pre-bytes `REFUSE(NO_CAPACITY)` (only while optimistic first-flight bytes are still buffered and no post-accept bytes have been forwarded; an acceptor may read those bytes before it answers but never acts on them until it accepts, so sending them to another is safe) across remaining eligible candidates before propagating `REFUSE(NO_CAPACITY)` to the dialer, preventing retry loops and bounding per-dial work.
- Add multi-hop unit and integration tests exercising equal-cost distribution across N acceptors, load-skewed P2C preference, `NO_CAPACITY` failover to a healthy sibling acceptor, and terminal `REFUSE(NO_CAPACITY)` when all candidates are saturated. Run `just check`.

Public API: none (or additive balancing policy/metrics if exposed on `kixel-net` / `moq-relay` `[kixel]`). Wire: none (`REFUSE(NO_CAPACITY)` is already defined in `kixel-00-wip`).
