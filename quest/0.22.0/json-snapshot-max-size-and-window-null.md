# [S] Add maxSize budget to JS @moq/json snapshots and reject start: null in Rust windows

## Goal

Bound reconstructed JSON state across RFC 7396 merge patches in JS `@moq/json` (`Snapshot.Decoder` and `Snapshot.Consumer`) via an additive optional `maxSize?: number` matching Rust `moq_json::snapshot::Config::max_size`, pass a `64 KiB` cap from untrusted participant metadata reads in `@moq/room` (`js/room/src/metadata.ts:340`), and reject explicit `"start": null` in Rust `moq_json::window::op::Header` to match JS.

Non-goals: modifying `@moq/hang` (catalog reads set `snapshotOnly: true` at `js/hang/src/catalog/root.ts:347` and never apply deltas), imposing a cap on trusted node stats in `@moq/stats` (`js/stats/src/consumer.ts:74,186`), optimizing Rust `moq_json::snapshot::Decoder`'s per-delta size check cost (owned by `/quest/0.24/json-check-size.md`), or breaking public APIs.

## Plan

Decided 2026-12-24 (maintainer, wire parity audit + plan review): ✅ add optional `maxSize?: number` to JS `@moq/json` `Snapshot.Decoder` and `Snapshot.Consumer` (defaulting to `undefined` like Rust), wire a `64 KiB` cap into untrusted `js/room/src/metadata.ts:340`, leave trusted `js/stats` unbounded/caller-configured, drop the no-op `@moq/hang` step, and reject explicit `"start": null` in Rust `window::op::Header` (rejected: defaulting `maxSize` to 32 MiB; capping `js/stats`; dropping JS `maxSize`).

Steps:

1. **JS `@moq/json` `Snapshot` `maxSize` (`js/json/src/snapshot/decoder.ts`, `consumer.ts`)**:
   - Add additive optional `maxSize?: number` to `Snapshot.Decoder` and `Snapshot.Consumer` config types (matching Rust `rs/moq-json/src/snapshot/decoder.rs:31,58-94` and `consumer.rs:21-23`).
   - Enforce `maxSize` on both incoming raw frame byte length and the serialized UTF-8 byte length of the reconstructed JSON value after applying each snapshot or RFC 7396 delta: `Decoder` clears `#current` and throws `FrameTooLarge` (or matching typed limit error), and `Consumer` logs a warning and skips that group like any decode failure (matching `rs/moq-json/src/snapshot/consumer.rs:21-22`).
   - Pass `maxSize: 64 * 1024` in `js/room/src/metadata.ts:340` (`subscribeJson`, which reads untrusted remote participants' `user.json` and `preview.json` snapshot tracks with deltas).
   - Update JS API reports (`just js fix` / check `just api-diff`) so the additive optional config property is recorded cleanly.
2. **Rust `window::op::Header` `start: null` rejection (`rs/moq-json/src/window/op.rs:13`)**:
   - Deserialize `start` so an omitted `"start"` key yields `None` while an explicit `"start": null` fails deserialization (matching JS `js/json/src/window/decoder.ts:108` and `moq-auth`/`hang` strict-null handling).
   - Add a shared negative test vector for `{"offset": 0, "start": null, "records": []}` in `rs/moq-json/tests/window-vectors.json` verified by both Rust and JS.
3. Add JS snapshot delta-growth tests (including `@moq/room` metadata) and run `just ci`.

Public API: additive optional `maxSize?: number` on `@moq/json` `Snapshot.Decoder` and `Snapshot.Consumer` config. Wire: aligns Rust window `start: null` rejection with JS.

## Related

- [moq-json's size check costs the delta, not the document](/quest/0.24/json-check-size.md) - Rust delta-cost optimization for `max_size`
