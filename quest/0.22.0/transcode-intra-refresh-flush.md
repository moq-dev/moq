# [M] Preserve DPB references across intra-refresh groups in moq-transcode

## Goal

`moq-transcode` decodes consecutive uninterrupted gradual intra-refresh H.264 groups without losing DPB references on `kodecs-h264 >= 0.6.2` and hardware decoders (including VideoToolbox), backed by an intra-refresh conformance fixture in `moq-video` / `moq-transcode`, and lifts the `kodecs-h264` / `kodecs-h265` lockfile holds from [#14708](https://github.com/moq-dev/moq/pull/14708).

Non-goals: adding an upstream reference-preserving `drain()` API to `moq-dev/kodecs`, or changing public API or wire formats.

## Plan

Decided 2026-12-28 (maintainer, `/quest-import`): ✅ fix in-repo in `moq-transcode::feed` by stopping DPB flushes between consecutive uninterrupted intra-refresh groups, add an intra-refresh conformance fixture, and lift the `kodecs-h264`/`kodecs-h265` lockfile holds (rejected: filing an upstream feature issue on `moq-dev/kodecs` for a reference-preserving `Decoder::drain()`, which would still leave VideoToolbox broken on intra-refresh).

### Root cause

- `rs/moq-mux/src/codec/h264/split.rs:193-195, 227-231` starts a new MoQ group at any recovery-point SEI, including non-IDR P-slice gradual intra-refresh access units whose slices still reference pictures in the prior group's DPB.
- `rs/moq-transcode/src/feed.rs:215-226`: `VideoConfig::boundary()` unconditionally calls `decoder.sink.flush().await?` at every source group boundary.
- `rs/moq-video/src/decode/backend/mod.rs:186-190`: `Backend::flush()` documents that flushing marks end-of-input so the next access unit starts a new stream. `rs/moq-video/src/decode/backend/videotoolbox.rs:526-531` already drops its session and transitions to `Recovery::AwaitKeyframe` on `flush()`, and upstream `moq-dev/kodecs#603` / `#730` intentionally unified `kodecs-h264` and `kodecs-vaapi` on DPB-clearing `flush()`.
- `Cargo.toml:122-124` and `Cargo.lock:3233-3244` currently pin `kodecs-h264` at `0.6.1` and `kodecs-h265` at `0.4.3` (held by [#14708](https://github.com/moq-dev/moq/pull/14708)); open Dependabot PR [#14796](https://github.com/moq-dev/moq/pull/14796) is waiting to bump `kodecs-h264` to `0.7.0` and `kodecs-h265` to `0.4.5`.

### Changes

1. **Defer boundary flushing for H.264 in `rs/moq-transcode/src/feed.rs` so only gradual intra-refresh skips `flush()`**:
   - Do not simply remove `decoder.sink.flush().await?` from `VideoConfig::boundary()` (`rs/moq-transcode/src/feed.rs:215-226`): `decode_group` (`feed.rs:766-788`) runs `boundary()` and reads `S::dropped(decoder)` before emitting `Item::End` (which closes the output group in `rs/moq-transcode/src/rung.rs:1098-1103`), and `Leading::contains` (`feed.rs:154-156`) drops H.264 pictures presenting before the next group's keyframe. Skipping `flush()` blindly would close the previous output group before held tail pictures (e.g., B-frames or pipelined reorder depth `D >= 2` in `Reorder::push`, `rs/moq-video/src/decode/backend/reorder.rs:52-60`) drain, drop them or assign them to the wrong group, and charge `S::dropped` losses to the wrong group.
   - Keep immediate `boundary()` flushing for non-H.264 codecs and keep `VideoConfig::lost()` (`feed.rs:228-235`) flushing and discarding held pictures on group loss.
   - For H.264, defer closing a finished group N (`Item::End`, `S::dropped` delta check against group N's baseline, and `decoder.cached` / `decoder.leading` reset) until the boundary is resolved:
     - **Next group N+1 arrives contiguously**: inspect N+1's first access unit (handling both Annex-B and length-prefixed framing with `kodecs-h264`):
       - **IDR or open-GOP I-slice start**: call `decoder.sink.flush()`, drain held tail pictures into group N, evaluate `S::dropped` for group N, emit `Item::End` (or `Item::Lost` on drops), reset `cached` and `leading`, then emit `Item::Group(N+1)` and decode N+1.
       - **Gradual intra-refresh start** (recovery-point SEI with non-IDR / non-I slice): skip `decoder.sink.flush()` so the DPB stays intact across `kodecs-h264`, `kodecs-vaapi`, and `VideoToolbox`. Because a decoder with reorder depth `D` releases roughly one held picture per submitted picture (`Reorder::push`, `rs/moq-video/src/decode/backend/reorder.rs:52-60`), keep group N open across as many access units of N+1 (and any further contiguous intra-refresh groups, via a bounded FIFO of pending group boundaries) as needed, routing each decoded picture by the timestamps submitted for each pending group and buffering any picture belonging to N+1 until group N closes. Close group N (evaluating `S::dropped` against group N's baseline, emitting `Item::End` or `Item::Lost`, resetting `cached` and `leading`, emitting `Item::Group(N+1)`, and draining buffered N+1 pictures) once either all pictures submitted for group N have been emitted, a picture at or after N+1's first timestamp emerges (indicating the reorder buffer has advanced past group N), or a flush event below occurs.
     - **Gap/skip, track end, or pause**: if a skip/gap occurs after group N, the source track ends (`finish()`), or a one-shot pause deadline on `kio::clock` expires while waiting for N+1 (so a paused live stream closes its last output group promptly instead of stalling viewers), call `decoder.sink.flush()`, drain remaining pictures into their owning pending group(s), evaluate `S::dropped`, emit `Item::End` (or `Item::Lost`), and reset `cached` and `leading`.
2. **Add conformance and feed-boundary tests**:
   - Add a deterministic gradual intra-refresh H.264 bitstream fixture (recovery-point SEI on non-IDR P-slices across multiple groups) and tests in `rs/moq-video` and `rs/moq-transcode` confirming consecutive groups decode without missing references or dropped pictures across software (`kodecs-h264`) and available hardware backends (including VideoToolbox semantics).
   - Add `rs/moq-transcode` feed tests covering:
     - an intra-refresh H.264 source with reorder depth >= 2 (verifying group N stays open while feeding N+1 until all of group N's tail pictures emit before `Item::End`, none are lost to `Leading::contains`, and N+1's buffered pictures emit under `Item::Group(N+1)`);
     - B-frame / reordered IDR H.264 GOPs (verifying held tail pictures flush before `Item::End`, are not dropped by `Leading::contains`, and attribute `S::dropped` to the originating group);
     - paused / skipped / ended streams (verifying pending groups flush and emit `Item::End` on pause timeout, skip, and track end).
3. **Lift the `kodecs-h264` / `kodecs-h265` holds**:
   - Update `Cargo.toml:122-124` / `Cargo.lock:3233-3244` past `kodecs-h264 0.6.1` and `kodecs-h265 0.4.3` (coordinating with or superseding Dependabot PR [#14796](https://github.com/moq-dev/moq/pull/14796) for `kodecs-h264 0.7.0` / `kodecs-h265 0.4.5`), and verify `just check` passes across `moq-video` and `moq-transcode`.

Public API: none. Wire: none.

## Closes

- [#14718](https://github.com/moq-dev/moq/issues/14718)
