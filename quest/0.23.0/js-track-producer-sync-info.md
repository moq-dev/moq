# [XS] Make Track.Producer.info() synchronous in @moq/net

## Goal

`Track.Producer.info()` in `@moq/net` returns `Info` synchronously (matching Rust's `track::Producer::info(&self) -> &Info`), and `Track.Producer.timescale` narrows from `Timescale | null | undefined` to `Timescale | null`, while internal pending-track info resolution in `broadcast.ts` moves onto an internal hook.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11000](https://github.com/moq-dev/moq/issues/11000)):
- ✅ Plan in `0.23.0` (parked until `phase = "api"` opens) as a breaking JS API change for Rust/JS parity (rejected: closing as low urgency).
- ✅ Keep `info(): Info` as a synchronous method (matching Rust `track::Producer::info(&self) -> &Info` and JS `Subscriber.info()`) and tighten `Track.Producer.timescale` from `Timescale | null | undefined` to `Timescale | null` (rejected: changing `info()` into a `get info(): Info` getter).

Implementation guidance:
- Currently `js/net/src/track.ts:1601-1603` already requires `info: InfoInit` in `Track.Producer`'s public constructor, yet `info()` at line 2342 still returns `Promise<Info>` (`resolveInfo(this.#state)`), and `get timescale()` at line 2359 includes `undefined` solely because internal `hooks.pendingTrack` (`track.ts:1664,2385`, `js/net/src/broadcast.ts:73,295`) instantiates a pending `Track.Producer` and awaits `producer.info()`.
- Move `broadcast.ts:295` (`resolveTrackInfo`) onto an internal hook (for example `hooks.resolveTrackInfo(producer)` calling `resolveInfo(state)`) so public `Track.Producer.info()` returns `Info` synchronously and `timescale` returns `Timescale | null`.
- Update callers, tests, docs, and `MIGRATE.md` for `0.23.0`.

Public API: breaking (`@moq/net` `Track.Producer.info(): Promise<Info>` -> `Info`, `Track.Producer.timescale: Timescale | null | undefined` -> `Timescale | null`). Wire: none.

## Closes

- [#11000](https://github.com/moq-dev/moq/issues/11000)
