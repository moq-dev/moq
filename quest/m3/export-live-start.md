# [S] Container fMP4 and MP4 exports report samples written per track

## Goal

An fMP4 or MP4 export reports how many samples it wrote per track, as TS
export's `stats()` already does, so a recorder can say what it wrote.

## Plan

Decided 2026-11-05 (maintainer, on moq-dev/studio's /quest-plan): m3, since the studio is a named consumer that is not urgent.

The start half of this quest already works: `with_delay(Delay { min: Some(0), max })`
starts at the live edge while `max` only bounds skips
(`the_start_follows_the_min_delay_apart_from_the_skip_budget` in
`rs/moq-mux/src/container/fmp4/export_test.rs`). The studio recorder
([moq-dev/studio#18](https://github.com/moq-dev/studio/pull/18)) states only the max, so it
should also set `with_min(Duration::ZERO)`.

Only TS export reports stats today (`ts::Export::stats`). `Source::stats` counts frames each
rendition received, not samples written. fMP4 and MP4 need a public counter, whose shape is
a maintainer decision.

## Waiting

- Maintainer: How should fMP4 and MP4 exports report samples written per track? This adds public moq-mux API.
  - `Export::stats()` returning a per-rendition struct (Recommended) - mirrors `ts::Export::stats`, counts what was written, and a `#[non_exhaustive]` row can grow later
  - Read `Source::stats()` frame counts - no new API, but counts frames received, which differ from samples written after splice drops, absorbed parameter-set frames, or an export that fails before flushing
