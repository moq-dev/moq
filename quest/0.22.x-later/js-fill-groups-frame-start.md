# [XS] Expose FillGroups.frameStart in @moq/net for flight starts

## Goal

`@moq/net` exposes `FillGroups.frameStart(key: bigint): number` and has `FillGroups.accept(key, info?)` start flights at that frame automatically, mirroring Rust's `FillGroups::frame_start` and retiring PR [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990)'s internal flight hooks.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10999](https://github.com/moq-dev/moq/issues/10999)):
- ✅ Plan in `0.22.x-later` waiting on [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) as an additive public API (rejected: closing and keeping internal flight hooks; changing `FillGroups.start` to a `Position` in `0.23.0`).

Implementation guidance:
- Mirror Rust's `rs/moq-net/src/model/track/fill.rs:1191-1193,1227-1229,1717-1730` (`FillGroups::frame_start` and automatic flight start inside `FillGroups::accept`):
  - Add `frameStart(key: bigint): number` to `FillGroups` in `js/net/src/fill.ts` returning the rider's starting frame for `key` (0 for keys after the start group).
  - Have `FillGroups.accept(key, info?)` start accepted flights at `frameStart(key)` automatically and remove the temporary internal `acceptFlight`/`flightFrame` hooks introduced by `#10990`.
- Add unit tests exercising a fill handler opening a flight at a non-zero `frameStart(key)` and verifying zero-frame behavior on subsequent groups.

Public API: additive (`FillGroups.frameStart(key: bigint): number` in `@moq/net`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) lands group flights in `@moq/net`. Check it merged into `main`, then delete this item.

## Closes

- [#10999](https://github.com/moq-dev/moq/issues/10999)
