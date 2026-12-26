# [S] Emit file-playback start instant from moq import raw --metrics

## Goal

Add an additive `--metrics <PATH>` flag to `moq import raw` (matching `moq play --metrics`) that writes one immediately flushed `start` NDJSON record when file playback begins (after any `--demand` wait), so downstream harnesses can observe the publisher's exact file-playback start instant without scraping logs or racing against scheduling delays.

## Plan

Decided 2026-12-25 (maintainer): ✅ add additive `moq import raw --metrics <PATH>` writing one immediately flushed `start` NDJSON record containing `pts` (from `clock.capture(start)`) and `clock` (wall-clock time of PTS zero, matching `moq play`'s manifest mapping) right after `let start = Instant::now()` once demand is met (rejected: folding into [#13806](https://github.com/moq-dev/moq/issues/13806), which already landed on `main`; emitting a log line or published report field; closing).

`moq-dev/bench` (public) has `quest/m0/moq-publish-origin.md` waiting on [#13881](https://github.com/moq-dev/moq/issues/13881) so it can read the `start` record live to align impairment timing rather than scraping `"subscribed started"` logs.

1. **CLI flag (`rs/moq-cli/src/publish.rs`)**: add an optional `--metrics <PATH>` flag (`value_name = "PATH"`, `value_hint = usage_rs::ValueHint::FilePath`) to `RawArgs`.
2. **Open early, emit on playback start (`rs/moq-cli/src/publish/file.rs`)**:
   - Open/create the metrics file in `Files::open` so an unwritable path fails before anything is published, and carry the handle into `Files::run` without writing any bytes yet.
   - Inside `Files::run`, under `if started` right after `let start = Instant::now();` and `let clock = catalog.clock();` (after `--demand` resolves), write one NDJSON line and call `flush()` immediately so live readers see it without waiting for process exit (unlike `moq play`'s `BufWriter` manifest):
     - `type`: `"start"` (`#[serde(tag = "type", rename_all = "snake_case")]`, matching `rs/moq-cli/src/play/file.rs`).
     - `pts`: `clock.capture(start)?.as_micros()` in microseconds on the broadcast timeline (identical to frame 0's PTS in `Ladder::run` and audio block 0's PTS in `Speaker::run`).
     - `clock`: optional `u64` wall-clock time of PTS zero in microseconds since the Unix epoch (`unix_micros(moq_net::clock::EPOCH).saturating_add(micros)` from `clock.wall()`, matching `rs/moq-cli/src/play/file.rs`), omitted when the clock has no wall mapping.
3. **Tests (`rs/moq-cli/src/publish/file/test.rs`)**: add mocked-clock tests verifying that:
   - with `--demand`, nothing is written before a subscriber demands a track (and nothing is written if stopped before demand arrives);
   - once demand arrives, the `start` record is flushed immediately while playback is still running, `start.pts` equals frame 0's PTS, and `start.clock` matches the catalog's PTS-zero wall time in Unix microseconds.
4. **Docs and checks**: document `--metrics` under `## Raw files` in `doc/bin/cli/import.md`, then run `just api-diff --deny` and `just check`.

## Closes

- [#13881](https://github.com/moq-dev/moq/issues/13881)
