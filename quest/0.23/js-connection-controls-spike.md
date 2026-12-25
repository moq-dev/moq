# [L] Spike: Accept Connection directly and unify writable Signal controls across @moq/watch, @moq/publish, and @moq/room

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether two ergonomic cleanups across the retained TypeScript app packages (`@moq/watch`, `@moq/publish`, `@moq/room`) eliminate silent forgotten-signal bugs and wrapper Signal/Effect boilerplate:

1. **Direct `Connection` input (with standalone `Origin` fallback/union)**: let `Player`, `Broadcast`, and `Local` accept a `Connection` directly (auto-wiring `origin`, `bandwidth`/`viewers`, `probe`, and `sample` in one prop so apps cannot silently drop `probe`/`sample` as `hang.live` does today) while still permitting a standalone `Origin.Table` / `Origin.Reader` for offline/in-memory playback and multi-connection shared-origin publishing.
2. **Direct writable `Signal` controls**: replace the split between `readonly in.*` getters and caller-allocated wrapper `Signal`s + bridging `Effect`s with direct writable `Signal` controls on `Player`, `Broadcast`, and `Local` (matching how `Local.enabled` and `Local.camera.enabled` already work).

Note: `latestFrame` is intentionally left untouched; `js/video/src/latest.ts` already closes held `VideoFrame`s on replacement, stream end, and teardown, while `js/watch/src/video/decoder.ts:440-446` deliberately keeps the last picture across pauses, visibility changes, and rendition switches (clearing it when the broadcast disconnects or has no video track).

Because this is an **API-shape spike**, build the full change in a draft PR, inspect the real before/after diff across `js/{watch,publish,room}` and workspace demos/tests, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: rewriting protocol packages retired onto `rust2-wasm` by [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) (`js/{net,qmux,hang,json,msf,auth,stats}`), or overlapping [watch-direct-source-union](/quest/0.23/watch-direct-source-union.md) and [watch-playback-state](/quest/0.23/watch-playback-state/README.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Spike in `0.23`: accept `Connection` or standalone `Origin` (union/fallback) + direct writable `Signal` controls across `@moq/watch`, `@moq/publish`, and `@moq/room` (rejected: dropping standalone `Origin`; keeping the `readonly in.*` split; dropping the cleanup; review verified `js/video/src/latest.ts` already closes frames and `decoder.ts:440-446` intentionally preserves the paused/switching picture, so `latestFrame` auto-clear was removed).
- ✅ Treat this API shape as a spike and evaluate whether the real implementation is a clear net improvement before merging or dropping.

Steps:

1. **Direct `Connection` or standalone `Origin` (`js/publish/src/broadcast.ts`, `js/watch/src/player.ts`, `js/room/src/local.ts`)**:
   - Accept either a `Connection` (auto-binding `origin`, `allocator`/`viewers`, `probe`, and `sample`) or an explicit standalone `Origin` (for offline/test/multi-connection setups), composing cleanly with [watch-direct-source-union](/quest/0.23/watch-direct-source-union.md) where `Player` accepts direct sources.
   - Delete redundant manual `{ origin, bandwidth, probe, sample }` prop threading from `Local` -> `Broadcast` and from app callers.
2. **Direct writable `Signal` controls (`js/watch/src/player.ts`, `js/publish/src/broadcast.ts`, `js/room/src/local.ts`, web-component wrappers)**:
   - Replace split `readonly in.*` + external `Signal`/`Effect` bridging with writable `Signal` properties initialized from optional constructor props (accepting either a plain initial value or a shared `Signal`, matching `LocalProps`'s existing pattern for `enabled`).
   - Verify clean ownership/disposal so passing a shared `Signal` never causes double-dispose or unexpected mutation of caller-owned read-only getters.
3. **Update JS tests, API snapshots (`api/*.api.md`), and demo callers (`js/watch`, `js/publish`, `js/room`, `js/demo`)**, and run `just check` (JS tests, typecheck, API extractor).
4. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta across `js/{watch,publish,room}` and demos, before/after call-site snippets (including how a `hang.live`-style room setup shrinks), any signal-ownership edge cases with direct writable `Signal`s, and a per-piece recommendation.
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `@moq/watch`, `@moq/publish`, and `@moq/room` (spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [watch-direct-source-union](/quest/0.23/watch-direct-source-union.md) - coordinates `Player`'s source union
- [watch-playback-state](/quest/0.23/watch-playback-state/README.md) - sibling `0.23` `@moq/watch` state refactor
- [js-022-additive-shims](/quest/0.23/js-022-additive-shims.md) - removes `0.22` JS shims in `0.23`
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - confirms `@moq/watch`, `@moq/publish`, and `@moq/room` remain TypeScript
