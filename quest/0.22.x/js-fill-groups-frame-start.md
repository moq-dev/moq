# [XS] Expose FillGroups.frameStart in @moq/net for flight starts

## Goal

`@moq/net` exposes `FillGroups.frameStart(key: bigint): number`, mirroring Rust's `FillGroups::frame_start`, gives fill handlers a public way to accept a flight's group from that frame as the `## Waiting` decision settles, retiring the internal `flightFrame`/`acceptFlight` hooks unless that decision keeps them, from [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) (merged).

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10999](https://github.com/moq-dev/moq/issues/10999)):
- ✅ Plan in `0.22.x-later` waiting on [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) as an additive public API (rejected: closing and keeping internal flight hooks; changing `FillGroups.start` to a `Position` in `0.23.0`).

Implementation guidance:
- Mirror Rust's `rs/moq-net/src/model/track/fill.rs:1191-1193,1227-1229,1717-1730` (`FillGroups::frame_start`; Rust's automatic flight start inside `FillGroups::accept` waits on the `## Waiting` decision):
  - Add `frameStart(key: bigint): number` to `FillGroups` in `js/net/src/fill.ts` returning the rider's starting frame for `key` (0 for keys after the start group).
  - Replace the internal `acceptFlight`/`flightFrame` hooks from `#10990` with the public accept shape the `## Waiting` decision picks. Until it is settled, `FillGroups.accept(key, info?)` keeps starting from frame 0, which existing handlers (such as the archive handler) rely on.
- Add unit tests exercising a fill handler opening a flight at a non-zero `frameStart(key)` and verifying zero-frame behavior on subsequent groups.

Public API: additive (`FillGroups.frameStart(key: bigint): number` in `@moq/net`). Wire: none.

## Waiting

- Maintainer: Should `@moq/net` `FillGroups.accept(key, info?)` start a flight fill's group at `frameStart(key)` now, as Rust's `FillGroups::accept` does? Today it starts at frame 0, and existing fill handlers (such as the archive handler) replay a group from frame 0, so offsetting `accept` would label a handler's frame 0 as the rejoin frame (for example frame 2) and deliver the wrong payload during the additive phase.
  - Add `frameStart(key)` and an opt-in offset accept now, defer the default change (Recommended) - additive and safe for existing handlers; `accept` mirrors Rust's default in `phase = "breaking"`
  - Change `accept` to start at `frameStart(key)` now - mirrors Rust immediately but silently corrupts existing handlers that replay from frame 0
  - Add only `frameStart(key)` now and keep `acceptFlight` internal - smallest change; flight handlers keep using the internal hook

## Closes

- [#10999](https://github.com/moq-dev/moq/issues/10999)
