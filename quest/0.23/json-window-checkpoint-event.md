# [M] Atomic Checkpoint variant on Window Event across moq-json and @moq/json

## Goal

`Window` consumers and decoders in both `moq-json` (Rust) and `@moq/json` (JS) deliver the initial positioning header and multi-record or discontinuous catch-up headers after a gap as one atomic `Checkpoint` event variant, while delivering subsequent contiguous single-record updates (including single-record header rolls from `ops: false` producers such as `@moq/room` `Chat`) as `Push` events and keeping harmless rolls silent, so callers can handle initial/catch-up batches atomically without bypassing `Consumer`.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11493](https://github.com/moq-dev/moq/issues/11493)):
- ✅ Narrow scope to `Window` atomic checkpoint batch delivery across `moq-json` and `@moq/json`, and keep ephemeral datagram state (app-specific periodic refresh and expiry) in `hang.live` (rejected: adding an ephemeral datagram mode to `@moq/json` and `moq-json`; closing without addressing `Window`).
- ✅ Wait for `0.23` (`phase = "breaking"`) and add an atomic `Checkpoint { index, records }` variant to `Event<T>` (Rust `Event::Checkpoint { index: u64, records: Vec<T> }`, JS `{ checkpoint: { index: number; records: T[] } }`) rather than adding a permanent parallel `nextBatch()` / `poll_next_batch()` method in `0.22.x`, keeping `next()` / `poll_next()` as the single read API (rejected: additive `nextBatch()` in `0.22.x`; a boolean flag on individual `Event::Push` items, which cannot tell callers where a checkpoint batch ends without blocking on the next frame).

Implementation guidance:

- **Semantics (identical in Rust `rs/moq-json/src/window/decoder.rs` and JS `js/json/src/window/decoder.ts`)**:
  - Live `Op::Push` frames emit single-record `Event::Push { index, value }`; `Op::Pop` frames emit `Event::Pop`.
  - Harmless group rolls where the header adds no unseen records (and no pops/skips) continue to emit nothing, so group rolls remain invisible to keeping-up readers.
  - Because `Encoder` also encodes live pushes as headers on cap/refresh rolls and when `ops: false` (such as `@moq/room`'s `Chat.Producer` in `js/room/src/chat.ts`), a subsequent header (`delivered` is already set) that emits no `Pop` (`offset == front`), no `Skip` (`start <= delivered`), and exactly one contiguous unseen record (`end == delivered + 1`) emits a normal `Event::Push { index, value }` rather than `Checkpoint`.
  - Emit any `Pop` and `Skip` events for the header followed by one atomic `Event::Checkpoint { index, records }` (when the unseen tail is non-empty) for the consumer's initial positioning header (`delivered` was unset) and for any subsequent non-contiguous or multi-record header (`start > delivered`, `offset > front` alongside unseen records, or `end - delivered > 1`). Note that the wire format carries no empty header before the first write on a fresh track (e.g. `Chat.Producer` writes its first header on the first `send()`), so the decoder defines `Checkpoint` strictly as initial positioning plus post-gap catch-up batches rather than a wire-level oracle for whether the very first record predated subscription; callers that only want the newest record from an initial or catch-up batch (such as `hang.live`) read `records.at(-1)` and callers that want to filter stale records compare the frame timestamp `at`. Omit `Checkpoint` when the unseen tail is empty, matching today's empty-header behavior and guaranteeing every `Checkpoint` is non-empty.
  - Validate schema records in JS when delivering the `Checkpoint` event (still failing delivery permanently on invalid schema, matching existing contract).
- Update `rs/moq-json` and `js/json` in the same PR (per cross-package sync rules), update `@moq/room`'s `Chat.Consumer.next()` (`js/room/src/chat.ts`) so it validates every record in `event.checkpoint.records` is a string (not just `event.push.value`), and update cross-language test vectors, property tests, and API snapshots.
- No wire format change; breaking public API change on `Event<T>`, so this runs once `0.23` opens `phase = "breaking"`.
- Unblocks the `Window` portion of `moq-dev/hang.live`'s `quest/m2/adopt-moq-json-primitives.md` (which should drop its ephemeral-datagram expectation).

## Closes

- [#11493](https://github.com/moq-dev/moq/issues/11493)
