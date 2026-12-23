# [S] Change moq_rtmp Push and Export delay to Option for source-sized default

## Goal

When `--delay` is omitted on RTMP export (`moq_rtmp::Push` and `moq_rtmp::Export`), RTMP waits as long as the source catalog says it needs (500 ms margin plus catalog `max(delay + jitter)`), matching `moq-mux` TS/FLV/MKV exports, while preserving explicit `Some(delay)` values.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ defer changing `moq_rtmp::{Push,Export}::delay` from `Duration` to `Option<Duration>` until `0.23` rather than adding an overlapping `with_delay` additive shim in `0.22.0`.

- Change `moq_rtmp::Push::delay` and `moq_rtmp::Export::delay` to `Option<Duration>` (defaulting to `None` for source-sized auto delay, matching `moq-mux`'s FLV/MKV auto-delay behavior from [mux-export-source-delay](/quest/0.22.0/mux-export-source-delay.md)).
- Update `rtmp::ExportArgs` (`rs/moq-cli/src/rtmp.rs`) to pass `Option<Duration>` for `--delay` on `--connect` and `--listen`.
- Add integration tests covering bursty 2 s fMP4/HLS sources exporting over RTMP with `--delay` omitted and failing clearly with an explicit short `--delay`.

Public API: breaking (`moq_rtmp::Push::delay` and `moq_rtmp::Export::delay` change from `Duration` to `Option<Duration>`). Wire: none.

## Required

- [Size default export delay from source jitter and fail empty tracks](/quest/0.22.0/mux-export-source-delay.md) - establishes the shared `moq-mux` source-sized auto-delay calculation and empty-track failure behavior

## Related

- [#12942](https://github.com/moq-dev/moq/issues/12942) - original tracking issue closed by `mux-export-source-delay`
