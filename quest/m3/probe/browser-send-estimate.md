# [S] Browser publishers adapt to their send estimate

## Goal

Confirm that a browser publisher on stable Chrome adapts to its uplink once Chrome exposes `WebTransport.getStats()`'s `estimatedSendRate` by default: the estimate, `Reservation.rate`, and the encoded rate follow a capacity drop while the subscriber keeps receiving frames.

Firefox already does: [moq-dev/moq#10429](https://github.com/moq-dev/moq/pull/10429) applies each positive grant to the constant-bitrate encoder at its next scheduled keyframe and measured Firefox 161 through a shaped uplink step. The WebSocket fallback, and so every WebKit browser, stays out of scope (no browser estimate to read); [Safari WebTransport](/quest/m5/safari-webtransport.md) owns Safari's estimate.

## Plan

Stable Chrome 158 has no `getStats()` by default (behind `--enable-blink-features=WebTransportStats`); Chrome 159 intends to ship it ([Intent to Ship](http://www.mail-archive.com/blink-dev@chromium.org/msg17946.html)). `js/net`'s `Allocator` already reads `estimatedSendRate` and holds the rate on a null estimate, so no code change is expected.

Rerun the step from moq-dev/moq#10429's Validation: a local relay, the publisher's WebTransport uplink stepped from 4 Mb/s to 650 kb/s at 15 seconds with `moq-shaper` (seed 1, 30 ms one-way delay, 100 ms queue), 640×360 VP8 at 30 fps. Fix anything that fails in its own PR.

Public API: none expected. Wire: none.

## Waiting

- Chrome: once stable Chrome exposes `WebTransport.getStats()` with `estimatedSendRate` by default, repeat the shaped uplink step. Verify that the estimate and `Reservation.rate` follow the capacity drop, and that the encoded rate falls while the subscriber continues receiving frames, holding about one keyframe per GOP.

## Related

- [Padding probes](/quest/m5/probe-padding.md) - raises the estimate once one exists
- [Media stats](/quest/m3/stats/README.md) - its JS stats read PROBE for the downlink
