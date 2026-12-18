# [S] Count Lite-07 routed publisher announcements in relay metrics

## Goal

Lite-07 routed publisher announcements in `rs/moq-net/src/lite/publisher/routed.rs` (`claims()` and `sync()`) hold `stats::Announce` guards so `moq_relay_announces_started_total`, active announce counts/bytes, and announce ends are counted accurately on internal publisher links without double-counting `Wire::Change` updates, verified by a two-relay `/metrics` regression test.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12406](https://github.com/moq-dev/moq/issues/12406).

In a two-relay Lite-07 cluster run, `moq_relay_announces_started_total` reports non-zero counts on WebTransport and internal subscribers while staying at `0` on internal publishers. `rs/moq-net/src/lite/publisher/routed.rs` writes `Wire::Start` directly without acquiring the `stats::Announce` egress guards used by the non-routed path (`rs/moq-net/src/model/origin.rs`).

Guidance:

- Attach `stats::Announce` guards to the live claim entries sent from `rs/moq-net/src/lite/publisher/routed.rs` (`claims()` and `sync()`), counting each transmitted `Wire::Start` once, updating without double-counting on `Wire::Change`, and releasing the active guard on withdrawal or disconnect.
- Add a two-relay integration test in `rs/moq-relay` asserting that internal `/metrics` on both relays report matching non-zero internal publisher announcement starts, active/ended cleanup on withdrawal/disconnect, and no double-counting across route updates.

Public API: none. Wire: none.

## Closes

- [#12406](https://github.com/moq-dev/moq/issues/12406)
