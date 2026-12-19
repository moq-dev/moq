# [M] Expose @moq/watch Sync playout wait and live delay window on Json.Snapshot.Consumer

## Goal

Expose a public playout-time wait primitive on `@moq/watch` `Sync` (resolving `true` when playout reaches timestamp `T` or `false` if skipped, reset, closed, or aborted, waking on delay change, re-anchor, or pause) and add an additive live `{ min, max }` delay-window update on `Json.Snapshot.Consumer` in both `@moq/json` and Rust `moq-json` so timed metadata readers can follow dynamic `"auto"` delay windows without duck-typing subscriptions.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12515](https://github.com/moq-dev/moq/issues/12515)):

- ✅ Expose composable low-level primitives (`Sync` public playout wait + additive dynamic `{ min, max }` delay window on `Json.Snapshot.Consumer` across `@moq/json` and `moq-json`) rather than forcing callers through a rigid built-in data player or duck-typed subscription workaround.

Note on `/quest/parked/watch-data-sync.md`: kept parked rather than deleted because that quest covers a higher-level `js/watch` data-track player that also registers a data track's catalog `delay`/`jitter` with `Sync` to hold media back, whereas this quest delivers the composable primitives needed by passive timed-metadata readers.

Steps:

- **`@moq/watch` `Sync` public wait (`js/watch/src/sync.ts`)**:
  - Expose a public playout wait method on `Sync` (e.g. `wait(timestamp: Duration, signal?: AbortSignal): Promise<boolean>`) that resolves `true` when playout reaches `timestamp` or `false` when skipped past, reset, closed, or aborted, waking on delay changes, re-anchors, pauses, and resets without registering a track or holding media back.
  - Keep internal `waitForWindow`'s stay-parked pre-startup behavior (`js/watch/src/sync.ts:447-450`, `part === undefined`) separate: give public `Sync.wait` a distinct epoch-checked wait mode on `Clock.wait` so `Sync.reset()` advancing `epoch` (or clearing `reference`) resolves `false` instead of staying parked until the next timeline.
  - Add mocked-clock unit tests covering reach, skip, pause/resume, delay change, re-anchor, reset (confirming `waitForWindow` still parks while public `Sync.wait` resolves `false`), close, and abort; update `js/watch/api/index.api.md` and `doc/lib/js/watch.md`.
- **`@moq/json` and `moq-json` live `{ min, max }` delay window (`js/json/src/snapshot/consumer.ts`, `rs/moq-json/src/snapshot/consumer.rs`)**:
  - Keep existing fixed `delay` config unchanged (`phase = "additive"`, noting JS `api-diff --deny` treats class methods and optional fields cleanly as additive without altering existing `Config.delay?: Duration`).
  - Add an additive live `{ min, max }` delay-window update method on `Json.Snapshot.Consumer` in `@moq/json` (e.g. `setDelay({ min, max })`, updating the owned `Moq.Track.Ordered` live join range dynamically) and mirror the additive live `{ min, max }` update method on Rust `moq_json::snapshot::Consumer` per `AGENTS.md` Cross-Package Sync.
  - Add mocked-clock unit tests in both `js/json` and `rs/moq-json` verifying dynamic widening/narrowing updates the underlying live subscription range, and verify `just api-diff --deny --changed=origin/release rust js`.

Public API: additive public playout wait on `@moq/watch` `Sync` and additive live `{ min, max }` delay-window update on `Json.Snapshot.Consumer` (`@moq/json` and `moq-json`). Wire: none.

## Closes

- [#12515](https://github.com/moq-dev/moq/issues/12515)

## Related

- [js/watch: play data tracks in sync with media](/quest/parked/watch-data-sync.md) - parked higher-level data-track player that also holds media back for data-track delay/jitter
