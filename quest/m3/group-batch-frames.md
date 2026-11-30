# [M] Expose batch frame read/write on moq-net's group API

## Goal

Expose `group::Consumer::poll_read_batch(&mut self, waiter: &kio::Waiter, out: &mut Vec<Frame>, max: usize) -> Poll<Result<()>>`, `group::Consumer::read_batch(&mut self, out: &mut Vec<Frame>, max: usize) -> Result<()>` (under `feature = "async"`), and `group::Producer::write_batch(&mut self, frames: &[Frame]) -> Result<()>` on `moq-net`, preserving and stamping `Frame::created()` (after [frame-writes](/quest/m2/api-audit/frame-writes.md)). Native Rust callers and `kixel-ai/rust2`'s [frame-delivery](https://github.com/kixel-ai/rust2/blob/main/quest/m2/frame-delivery.md) bindings amortize per-frame lock, wake, and FFI overhead. Boundaries: Rust `moq-net` only (no `js/net` or UniFFI `moq-ffi` changes), no wire changes, no changes to streaming `create_frame`, and `lite`/`ietf` publishers keep `poll_read_objects`.

## Plan

Settled 2026-11-29 in [kixel-ai/rust2#1112](https://github.com/kixel-ai/rust2/pull/1112) (maintainer, `/quest-run`):

- ✅ `read_batch(&mut self, out: &mut Vec<Frame>, max: usize) -> Result<()>` filling a caller-owned `Vec<Frame>` up to `max` frames (rejected: returning a new `Vec`; a `frame::Batch` object wrapper; `(Timestamp, Bytes, Instant)` tuples; draining all ready frames without `max`, since `MAX_CACHE_BYTES` is 32 MiB and could hold tens of thousands of tiny frames).
- ✅ `write_batch(&mut self, frames: &[Frame]) -> Result<()>` borrowing a slice of `Frame` (rejected: `Vec<(Timestamp, Bytes)>`; tuples).

Settled 2026-11-29 in `moq-dev/moq` (maintainer, `/quest-plan`):

- ✅ Expose `read_batch` and `write_batch` on `moq-net` using `Frame::created()` after [frame-writes](/quest/m2/api-audit/frame-writes.md), rather than `arrived` (rejected: Drop).
- ✅ Rust `moq-net` only: skip mirroring `readBatch`/`writeBatch` into `js/net` and skip UniFFI `moq-ffi` (rejected: mirror in `js/net`). Hand-written `js/net` has no FFI boundary or per-frame mutex and moves to `rust2-wasm` ([rs2ts-js](/quest/m5/rs2ts-js.md)); UniFFI `moq-ffi` is replaced by [ffi-exporter](/quest/m3/ffi-exporter.md).
- ✅ Expose `pub fn poll_read_batch(&mut self, waiter: &kio::Waiter, out: &mut Vec<Frame>, max: usize) -> Poll<Result<()>>` beside `#[cfg(feature = "async")] pub async fn read_batch` (rejected: expose async `read_batch` only). Matches `poll_read_frame`/`read_frame` and works with `default-features = false`.
- ✅ Sized `M` (decided 2026-11-29 on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992); rejected: keeping `S`) to budget for atomic batch validation, deferred error retention across route switches, and both async and sans-IO coverage.
- Publisher check: `rs/moq-net/src/lite/publisher.rs` and `rs/moq-net/src/ietf/publisher.rs` already batch-read via `group::Consumer::poll_read_objects`, which preserves relay metadata (`object::Fields`, `inflated`, and segmented `Payload`) that `Frame` does not carry; leave them on `poll_read_objects`.

Semantics to implement in `rs/moq-net/src/model/group.rs`:

1. **`Consumer::poll_read_batch` and `Consumer::read_batch`:**
   - Short read returning once at least one frame is ready, filling `out` with up to `max` ready frames without waiting to reach `max`.
   - `poll_read_batch` clears `out` on entry. `read_batch` wraps it with `kio::wait`, so `out` is cleared before first waiting, a future dropped before its first poll leaves `out` untouched, a successful call holds only that batch's frames, and a failed or cancelled-after-pending call leaves `out` empty.
   - With `max == 0`, return `Ok(())` immediately with `out` empty without waiting or advancing the cursor. With `max > 0`, clean end of group returns `Ok(())` with `out` empty.
   - If an error occurs after at least one frame has been pushed into `out`, retain that error on the consumer and return `Ok(())` with the frames read so far, then return the retained error on the next read before polling again. Do not discard the error and re-poll: a batch can read a frame from an old route and resume onto a sparse replacement whose last object is at the cursor, where `poll_read_frame` advances past that object before returning `Err`, so re-polling would return clean EOF instead of the error.
   - Each `Frame` keeps its `Timestamp`, contiguous payload, and `created` instant.
2. **`Producer::write_batch`:**
   - Borrows `&[Frame]` and stamps each frame's `created` instant from the clock as it enters the group (ignoring whatever the caller's `Frame` held), matching `write_frame`.
   - Validates the whole batch before publishing any frame (not a metadata copy, group open/not finished, `next_index + frames.len()` bounds and `admit`, every frame's timestamp scale and non-decreasing order on non-legacy tracks, `check_frame` on the first frame, every frame payload `<= MAX_CACHE_BYTES`), so a rejected frame fails with the group unchanged.
   - Check each frame's stored (post-DEFLATE on compressed groups) size with the same stored-size guard `write_frame` uses (`state.trim(size)` / `abort_too_large`) before committing any frame in the batch, so an incompressible payload at the 32 MiB limit whose DEFLATE slice exceeds `MAX_CACHE_BYTES` fails cleanly rather than committing and immediately trimming itself away while returning `Ok(())`.
   - Only fails/aborts the group on conditions that also fail `write_frame` (stored frame too large for the cache, or canonical shared-content conflict).
   - An empty slice (`&[]`) still checks metadata-copy and closed state without setting `state.wrote = true` or marking the group started.
   - Reuse the validation and commit path of the existing `#[cfg(any(test, feature = "fuzz"))]` `write_frames` (keeping `frame::Buffer<N>`'s zero-alloc path intact for [ingest-batch](/quest/m4/perf/ingest-batch.md)).
3. **Validation:**
   - Unit tests in `rs/moq-net/src/model/group.rs` covering: `max == 0`; `max > 0` clean EOF clearing a non-empty `out`; `read_batch` future dropped before first poll leaving `out` intact; pending-then-cancelled clearing `out`; error on empty clearing `out`; error after first frame (including a deferred error after route resumption onto a sparse replacement) returning the frames first and then the retained error on the next call; `created()` preserved on read and freshly stamped on `write_batch`; batch rejected past frame 32 leaving the group unchanged; compressed group (including an incompressible 32 MiB frame whose DEFLATE slice exceeds `MAX_CACHE_BYTES`) and metadata-copy error paths; empty `write_batch(&[])`; and `cargo check -p moq-net --no-default-features` verifying `poll_read_batch` without `async`.
   - Run `just ci`.

Public API: additive in `moq-net` (`group::Consumer::poll_read_batch`, `group::Consumer::read_batch`, `group::Producer::write_batch`). Wire: none.

## Required

- [Take Frame in moq-net writes and rename arrived() to created()](/quest/m2/api-audit/frame-writes.md) - settles `Frame::created()` and single-argument `write_frame(Frame)` that `read_batch` and `write_batch` match

## Related

- [Batch the relay ingest write path](/quest/m4/perf/ingest-batch.md) - internal relay ingest batching on `frame::Buffer`
