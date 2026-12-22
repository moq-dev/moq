# [M] Size default export delay from source jitter and fail empty tracks

## Goal

When `--delay` is omitted, TS, FLV, MKV, and RTMP exports wait as long as the source catalog says it needs (covering bursty fMP4 and HLS feeds), an explicit `--delay` is kept unchanged, HLS import declares its segment duration in catalog `jitter`, and an export fails loudly if a subscribed track writes no frames.

Non-goals: changing fMP4 export (which does not drop frames through a jitter buffer on this path); breaking `moq_rtmp::Push::delay` or `moq_rtmp::Export::delay` while `version.json` `phase = "additive"`.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12942](https://github.com/moq-dev/moq/issues/12942)): ✅ with no `--delay`, an export waits as long as the source says it needs; keep an explicit `--delay`; fail the export if a track still writes nothing (rejected: only failing on empty tracks; only raising the default delay).

- **HLS import catalog `jitter` (`rs/moq-hls/src/import.rs`)**: `moq-hls` import never sets `jitter` today, and [moq-dev/moq#12862](https://github.com/moq-dev/moq/pull/12862) only declares the first fMP4 fragment's span. Have `moq-hls` import declare the playlist's segment duration (`target_duration` / segment span) in catalog `jitter` on imported tracks so exports see the full segment burst cadence.
- **CLI optional `--delay`**: change `--delay` from a hardcoded default to `Option<moq_tokio::cli::Duration>` on `Buffered` (`rs/moq-cli/src/args.rs:1363`, FLV/MKV), `Transport` (`rs/moq-cli/src/args.rs:1407`, TS), and `rtmp::ExportArgs` (`rs/moq-cli/src/rtmp.rs:42`, RTMP `--connect` and `--listen`), threading `Option<Duration>` through `rs/moq-cli/src/subscribe.rs:742-745,804,941-944` and `rs/moq-cli/src/rtmp.rs:132,192`. Omitting `--delay` uses source-sized auto delay; passing `--delay <duration>` keeps the explicit fixed delay (including `--delay 0s` and the existing `--rtp` nonzero-delay validation).
- **Additive auto-delay API in `moq-mux` and `moq-rtmp`**:
  - In `moq-mux`, size auto delay as the existing default margin (500 ms for FLV/MKV/RTMP, 1 s for TS, which also covers TS send-ahead per `doc/bin/cli.md:680-682`, polling, and network variation) **plus** the initial catalog's declared `max(delay + jitter)` across selected renditions (per `drafts/draft-lcurley-moq-hang.md:226-232`) before anchoring the jitter buffer and track subscriptions. Expose this additively on `flv::Export`, `mkv::Export`, and `ts::Export` without breaking existing `with_delay(Delay)` or `ts::Export::new(source, catalog, delay)` signatures.
  - In `moq-rtmp` (`rs/moq-rtmp/src/dial.rs:116,409`, `rs/moq-rtmp/src/server.rs:1350,1526`, `rs/moq-rtmp/src/lib.rs:82`), `Push::delay: Duration` and `Export::delay: Duration` are public fields mutated directly by downstream consumers (including `moq.pro`). Keep `pub delay: Duration` intact during `phase = "additive"` and add an additive builder (`with_delay(impl Into<Option<Duration>>)` where `None` selects source-sized auto delay and `Some(d)` sets an explicit delay, while leaving direct `.delay = ...` mutation working unchanged when `with_delay` is not called). Wire `moq-cli` RTMP exports to call `with_delay(delay)`.
- **Fail loudly when a track writes nothing (`rs/moq-mux/src/jitter.rs:589-600`, `doc/bin/ts.md:302-311`)**: frames dropped before a track's first output currently count only as `trimmed`, so a bursty source whose keyframes all arrive older than `--delay` reports `dropped=0` and exits 0. Fail the export with a clear error naming the track whenever a subscribed track drops/trims frames without ever outputting one (both when it ends empty after receiving frames and when sustained pre-start drops outlast the startup/stall budget under an explicit short `--delay`), while preserving disabled tracks (`enabled: false`) and clean empty broadcasts that sent no frames.
- **Docs**: update `doc/bin/ts.md:302-311` and `doc/bin/cli.md` to document default source-sized delay and empty-track failure.
- **Verification**: tests covering (1) 2 s fMP4-fragment-per-GOP and 2 s/4 s HLS segment sources exporting via TS, FLV, MKV, and RTMP with `--delay` omitted (video exported in full); (2) the same sources with an explicit short `--delay` failing non-zero with a clear error instead of writing 0 video packets and exiting 0; (3) `moq-hls` import setting catalog `jitter` from segment duration; (4) `just api-diff --deny` passing cleanly.

Public API: additive auto-delay configuration on `moq_mux::container::{flv,mkv,ts}::Export` and `moq_rtmp::{Push,Export}`. Wire: none.

## Required

- [Derive exporter reorder bounds without catalog jitter](/quest/0.22.0/mux-export-reorder-not-jitter.md) - exporters must stop reading catalog jitter as B-frame reorder depth before batch spans are advertised for all video and used to size export delay

## Closes

- [#12942](https://github.com/moq-dev/moq/issues/12942)
