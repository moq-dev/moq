# [M] Atomic Checkpoint variant on Window Event across moq-json and @moq/json

## Goal

`Window` consumers and decoders in both `moq-json` (Rust) and `@moq/json` (JS) deliver unseen records from a group checkpoint header (on initial join or post-gap recovery) as one atomic `Checkpoint` event variant, keeping live ops as single-record `Push` events and harmless group rolls silent, so callers can distinguish retained history from live updates without bypassing `Consumer`.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11493](https://github.com/moq-dev/moq/issues/11493)):
- ✅ Narrow scope to `Window` initial/catch-up vs live distinction across `moq-json` and `@moq/json`, and keep ephemeral datagram state (app-specific periodic refresh and expiry) in `hang.live` (rejected: adding an ephemeral datagram mode to `@moq/json` and `moq-json`; closing without addressing `Window`).
- ✅ Wait for `0.23` (`phase = "breaking"`) and add an atomic `Checkpoint { index, records }` variant to `Event<T>` (Rust `Event::Checkpoint { index: u64, records: Vec<T> }`, JS `{ checkpoint: { index: number; records: T[] } }`) rather than adding a permanent parallel `nextBatch()` / `poll_next_batch()` method in `0.22.x`, keeping `next()` / `poll_next()` as the single read API (rejected: additive `nextBatch()` in `0.22.x`; a boolean flag on individual `Event::Push` items, which cannot tell callers where a checkpoint batch ends without blocking on the next frame).

Implementation guidance:

- **Semantics (identical in Rust `rs/moq-json/src/window/decoder.rs` and JS `js/json/src/window/decoder.ts`)**:
  - Live `Op::Push` frames still emit single-record `Event::Push { index, value }`; `Op::Pop` frames still emit `Event::Pop`.
  - Harmless group rolls where the header adds no unseen records (and no pops/skips) continue to emit nothing, so group rolls remain invisible to keeping-up readers.
  - On initial join (first header) or post-gap recovery (header whose `end > delivered`), emit any `Pop` and `Skip` events for the gap followed by one atomic `Event::Checkpoint { index, records }` containing the non-empty unseen tail of the header's `records` starting at `index` (omitting `Checkpoint` when the unseen tail is empty, matching today's empty-header behavior and guaranteeing every `Checkpoint` is non-empty).
  - Validate schema records in JS when delivering the `Checkpoint` event (still failing delivery permanently on invalid schema, matching existing contract).
- Update `rs/moq-json` and `js/json` in the same PR (per cross-package sync rules), plus `@moq/room`'s `Chat` consumer if it wraps `Json.Window.Consumer`, cross-language test vectors, property tests, and API snapshots.
- No wire format change; breaking public API change on `Event<T>`, so this runs once `0.23` opens `phase = "breaking"`.
- Unblocks the `Window` portion of `moq-dev/hang.live`'s `quest/m2/adopt-moq-json-primitives.md` (which should drop its ephemeral-datagram expectation).

## Closes

- [#11493](https://github.com/moq-dev/moq/issues/11493)
