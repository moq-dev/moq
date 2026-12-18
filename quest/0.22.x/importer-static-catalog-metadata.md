# [M] Declare static container jitter, framerate, and bitrate in moq-mux importers with opt-in estimate wait

## Goal

`moq-mux` importers statically declare container-known `jitter` (TS PES burst, fMP4 fragment duration, H.264/H.265 SPS reorder depth × frame duration), `framerate`, and `bitrate` (RTMP `onMetaData`, H.264/H.265 VUI timing) on initial Hang catalog publish by default with zero startup delay, and offer an opt-in wait-for-estimate mode that buffers initial catalog publish until `Estimator`'s 1 s window settles (with flush-on-close/timeout so short clips and sparse tracks never hang) for unhinted sources.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12341](https://github.com/moq-dev/moq/issues/12341)): ✅ declare static container/bitstream `jitter`, `framerate`, and `bitrate` on initial catalog publish by default (zero startup delay), PLUS an opt-in wait-for-estimate mode that buffers initial catalog publish until `Estimator`'s 1 s window settles with flush-on-close/timeout (rejected: static-only without opt-in wait, always-blocking 1 s on unhinted streams, `framerate`/`bitrate`-only, Close).

Follows [static-hang-catalog-interval](/quest/0.22.x/static-hang-catalog-interval.md) (open PR #12313), which stops continuous runtime catalog republishes. Once live republishes are gone, importer-fed jitter bursts (`rs/moq-mux/src/container/ts/import.rs`, `rs/moq-mux/src/container/fmp4/import.rs`, reorder `PTS - DTS`) no longer reach the catalog, and `moq-transcode` renames unhinted source rungs ~1 s after the first viewer arrives if `framerate`/`bitrate` are missing on initial publish.

Implementation guidance:
- **Static container/bitstream extraction (default, zero startup delay)**:
  - `jitter`: declare static catalog `jitter` where known before first publish: TS PMT/first AAC PES burst (e.g. FFmpeg's 186 ms AAC bursts), fMP4 fragment duration from init/first `moof`, and H.264/H.265 SPS reorder depth × frame duration.
  - `framerate` and `bitrate`: forward static values from RTMP/FLV `onMetaData` (`rs/moq-mux/src/container/flv/import.rs`, `rs/moq-rtmp/`) and H.264/H.265 VUI timing parameters so `moq-transcode` sees them on initial catalog publish without waiting for live measurement.
  - Clean up any dead importer burst/reorder plumbing that nothing reads after static wiring lands.
- **Opt-in wait-for-estimate mode**:
  - Add an additive opt-in config knob (off by default) that delays initial catalog publication until `Estimator`'s 1 s measurement window settles, populating measured `jitter`, `framerate`, and `bitrate` statically once for unhinted containers.
  - Flush immediately on stream EOF/close or bounded timeout so short clips and sparse tracks never hang waiting for a 1 s window.
- **Verification**:
  - Restore and add deterministic unit tests covering TS AAC burst jitter, fMP4 fragment jitter, H.264/H.265 reorder jitter (e.g. Kyrion fixture), RTMP `onMetaData` and VUI `framerate`/`bitrate`, zero startup delay by default, and opt-in wait-for-estimate settling plus EOF/timeout flushes.
  - Confirm additive-only API compatibility via `just api-diff --deny`.

Public API: additive opt-in wait-for-estimate configuration in `moq-mux`. Wire: none.

## Closes

- [#12341](https://github.com/moq-dev/moq/issues/12341)

## Related

- [Static Hang catalogs and eager hinted sync.interval](/quest/0.22.x/static-hang-catalog-interval.md) - removes live estimate republishes that this builds on (open PR #12313, non-blocking)
