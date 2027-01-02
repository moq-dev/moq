# [M] Bound declared Compression::Deflate frame sizes before inflating in Rust and JS

## Goal

Expose a consistent Rust (`rs/moq-net`) and TypeScript (`@moq/net`) API on the Rattle-backed engine to inspect or cap declared `Compression::Deflate` inflated frame sizes (`peekFrame()` / lazy `Frame.Consumer` with `frame.size = inflated`, plus an explicit `max_frame_bytes` / `maxFrameBytes` option) before allocating or inflating, without weakening the global 32 MiB wire cap.

Non-goals: backporting to legacy `0.22.x` `js/net` or `rs/moq-net`; relaxing or bypassing the global 32 MiB wire frame cap; changing `moq-lite` or `moq-transport` wire formats.

## Plan

Decided 2027-01-02 (afk, /quest-afk): ship lazy `Frame.Consumer` (`frame.size = inflated`) + `peekFrame()` matching Rust `poll_peek_frame` + an explicit `max_frame_bytes` / `maxFrameBytes` option across Rust (`rs/moq-net`) and JS (`@moq/net`) on the Rattle-backed engine, with no `0.22.x` backport - avoids duplicating throwaway work in deleted legacy `js/net` while giving both languages uniform pre-inflation size inspection and hard caps (alternatives: fold lazy-only into `cutover-js.md`, or backport to legacy `js/net`).

### Verified baseline on `main`

- `rattle/moq_host/src/viewer.rt:74-82`: `Read::Frame { index, ts, inflated_size: Option<u32> }` already carries the wire-declared inflated frame size before inflation runs.
- `rs/moq-net/src/model/group/test.rs:2280-2307` and [#15137](https://github.com/moq-dev/moq/pull/15137): Rust already exposes `group::Consumer::poll_peek_frame` (preserved across [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)), whereas `@moq/net` lacks `peekFrame()`, eagerly inflates before returning `Frame.Consumer`, and neither language exposes a caller-configured per-subscription/reader `max_frame_bytes` / `maxFrameBytes` limit.

### Design & implementation steps

1. **Lazy pre-inflation inspection and `peekFrame()` parity:**
   - Ensure `@moq/net` exposes `Group.Consumer.peekFrame()` mirroring Rust's `poll_peek_frame` and keeps `Frame.Consumer` inflation lazy until `readChunk()` / `readAll()` while setting `frame.size` from the wire-declared `inflated_size` (or raw frame size when uncompressed).
   - Keep Rust's `poll_peek_frame` / `Frame` inspection aligned so both languages report declared inflated size before any inflation buffer is allocated.
2. **Explicit `max_frame_bytes` / `maxFrameBytes` cap across Rust & JS:**
   - Add a mirrored per-subscription / group-reader byte limit (`max_frame_bytes` in `rs/moq-net`, `maxFrameBytes` in `@moq/net`, clamped by the global 32 MiB wire cap; never allowing a caller cap above 32 MiB to weaken the wire limit).
   - Check the cap against the declared `inflated_size` (and actual inflated output length as bytes stream out, defending against a lying publisher) *before* allocating or inflating the frame buffer.
3. **Honor the DEFLATE sliding-window boundary:**
   - Within a compressed group, frames share a continuous DEFLATE sliding window (`Z_SYNC_FLUSH`). Rejecting or skipping an oversized frame inside a compressed group MUST fail/abandon the rest of that group's decode boundary cleanly (with explicit teardown/error and zero stranded waiters) rather than attempting to skip frame `i` and decode frame `i + 1` against a corrupted dictionary. Document this contract in Rust and TypeScript docstrings.
4. **Negative-control verification:**
   - Add paired Rust (`rs/moq-net`) and JS (`js/net`) negative-control tests (verified to fail without the pre-inflation check):
     - A tiny compressed slice (e.g. a few hundred bytes on the wire) declaring a 32 MiB inflated size is rejected immediately against a 4 KiB cap (and inspectable via `peekFrame()` / `frame.size`) with **zero 32 MiB allocation** and **zero inflation** in both Rust and JS.
     - Rejecting an oversized frame in a multi-frame compressed group cleanly fails/closes that group without corrupting or decoding subsequent frames in the same group, while later groups on the track still decode normally.
     - A publisher whose actual decompressed stream exceeds either declared size or `max_frame_bytes` fails closed.
   - Update `js/net/api/index.api.md` and docs; run `just rs fast moq-net`, `just js fast net`, `just test interop --changed origin/main`, and `just ci`.

Public API: breaking behavioral/API alignment before `0.23.0` freezes `@moq/net` (makes `Frame.Consumer` inflation lazy with declared `frame.size` so inflation errors move from `group.nextFrame()` to `readChunk()`/`readAll()` and oversized frame rejection fails the group decode boundary; adds `Group.Consumer.peekFrame()` and `maxFrameBytes` / `rs/moq-net` `max_frame_bytes`). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - establishes the Rattle-backed `rs/moq-net` engine and `Viewer` peek hook
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - cuts `@moq/net` onto the Rattle core so JS pre-inflation bounds land once instead of on deleted legacy TS

## Closes

- [#15256](https://github.com/moq-dev/moq/issues/15256)
