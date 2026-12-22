# [M] Derive exporter reorder bounds without catalog jitter

## Goal

`moq-mux` exporters derive video decode reorder bounds solely from declared `reorder`, the sequence header, frame rate, and codec level (never from catalog `jitter`), and importers advertise the full batch span in `jitter` for all video renditions regardless of whether `reorder` is declared.

Non-goals: redefining catalog `jitter` (`drafts/draft-lcurley-moq-hang.md:217-221` already defines it as covering both B-frame reordering and batching spans); changing export buffering delay (owned by [Size default export delay from source jitter and fail empty tracks](/quest/0.22.0/mux-export-source-delay.md)).

## Plan

Decided 2026-12-22 (`/quest-import` of [moq-dev/moq#12965](https://github.com/moq-dev/moq/issues/12965)): ✅ derive exporter decode reorder bounds only from declared `reorder`, the sequence header, frame rate, and level, then advertise the full fragment/batch span in `jitter` for all video (rejected: keeping the `Output::batches` omission in `fmp4/import.rs`, which leaves video without `reorder` advertising no fragment jitter to players while any other publisher can still trigger multi-second lookahead and DTS shifts).

- **TS and MKV decode clock (`rs/moq-mux/src/codec/video.rs:212-232,241,251`)**: remove `jitter` from `CatalogTiming` and `Reorder::bound`, keeping only declared `reorder` (via `DeclaredClock`), sequence-header `Reorder` depth + period or catalog `framerate`, `fields`, and `level_reorder`. Verify `rs/moq-mux/src/container/ts/export.rs` and `rs/moq-mux/src/container/mkv/export.rs` pass the narrowed `CatalogTiming` without widening decode lookahead for batch spans.
- **FLV/RTMP DTS reserve (`rs/moq-mux/src/container/flv/export.rs:1245-1251`, used at `:260,701,808,875`)**: replace `dts_reserve`'s read of `config.jitter` with a reorder-derived reserve (from sequence-header reorder depth and frame rate via `Reorder::timing`, or declared `reorder` / minimal fallback when none is declared) coordinated with `shift` and `author_dts` so first decode times stay non-negative and monotonic without authoring multi-second composition offsets on fragmented inputs.
- **fMP4 importer (`rs/moq-mux/src/container/fmp4/import.rs`)**: once [moq-dev/moq#12862](https://github.com/moq-dev/moq/pull/12862) merges, remove the `Output::batches` / `Rendition::batches` workaround so all video renditions (including SPS without bitstream restriction, field-coded H.264, VP9, and AV1) advertise their fragment span in `jitter`.
- **Existing tests (judge each rather than blindly updating)**: inspect all six tests that currently rely on `config.jitter` as a reorder bound:
  - `rs/moq-mux/src/container/mkv/export_test.rs:1481` (`reordered_video_uses_decode_deadlines_but_keeps_block_pts`)
  - `rs/moq-mux/src/container/ts/export_test.rs:12220` (`a_return_mid_group_never_decodes_inferred_video_after_it_presents`)
  - `rs/moq-mux/src/container/ts/export_test.rs:12367` (`a_return_into_a_joined_open_gop_trims_only_its_leading_pictures`)
  - `rs/moq-mux/src/container/ts/export_timing_test.rs:1070` (`frames_held_through_a_silence_drop_as_late`)
  - `rs/moq-mux/src/container/ts/export_timing_test.rs:1116` (`a_cut_judges_held_video_when_the_loss_is_observed`)
  - `rs/moq-mux/src/container/ts/export_timing_test.rs:1158` (`a_successor_settles_held_video_across_a_skip_or_restart`)
  Supply real sequence-header reorder depth, frame rate, or level where a test intends to exercise inferred decode-clock buffering, and replace any `jitter`-as-reorder expectation with regression tests asserting that a 2 s catalog `jitter` neither holds TS/MKV frames for 2 s nor authors 2 s FLV composition offsets.
- **Verification**: add unit tests covering TS, MKV, and FLV exports on video with large batch `jitter` (e.g. 2 s) and no `reorder`, B-frame FLV streams keeping non-negative monotonic DTS without reading `jitter`, and fMP4 import advertising fragment `jitter` for video without `reorder`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/12862 to merge, which adds `Output::batches` in `rs/moq-mux/src/container/fmp4/import.rs`

## Closes

- [#12965](https://github.com/moq-dev/moq/issues/12965)
