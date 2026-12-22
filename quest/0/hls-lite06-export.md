# [S] Export sparse-key untimed moq-lite-05/06 tracks to HLS

## Goal

Live HLS export and CMAF recording list every whole segment from an untimed
`moq-lite-05`/`06` copy with sparse time-based group keys without issuing
per-gap recovery `SUBSCRIBE`s, while keeping timed (`moq-lite-07`) loss
detection and recovery completely unchanged.

Non-goals: heuristic media-timestamp loss inference on untimed copies, or
changing continuity verification on timed tracks (`source.timed == true`).

## Plan

Decided 2026-12-22 (Maintainer, per `/quest-advice`): ✅ in `WatchMedia`'s
`Step::Next` (`rs/moq-hls/src/export/rendition.rs:4299-4321`), when
`!source.timed`, pass over `index::Item::Gap` without entering `Step::Recover`
or calling `record_unproven`, keeping timed tracks (`source.timed == true`,
including native `moq-lite-07`) unchanged (rejected: keeping `Step::Recover`
running on untimed copies, which triggers a new upstream `SUBSCRIBE` and 1-RTT
stall on every sparse gap; heuristic media-timestamp loss inference; dropping
HLS export over `moq-lite-06`).

Regressed in [moq-dev/moq#12598](https://github.com/moq-dev/moq/pull/12598)
(`404d8554bf`, parent `69cee80e7e`) on `main` (not on `release`). Blocks the
next release cut and blocks downstream `moq-dev/moq.pro` from moving its pin
past #12598.

### Root cause

- On an untimed `moq-lite-05`/`06` copy (`GroupTrack::timed` is `false`, set
  from `info.timescale.is_some()` at `rs/moq-hls/src/export/rendition.rs:4148`,
  field at `:4760`), group keys remain sparse (e.g., `0, 2000, 4000, ...` for
  2 s GOPs on a millisecond track, or every 20 ms on audio).
- Before `moq-lite-07` (`!version.has_skip()`), `SubscribeResponse::given_up`
  (`rs/moq-net/src/lite/subscribe.rs:1423-1431`) encodes `Hole::Skip` as a
  plain `SUBSCRIBE_DROP`, the same wire message used for real or stale drops.
  Because `lite-05`/`06` carries no `SUBSCRIBE_SKIP` or `GROUP_END` span, the
  subscriber cannot distinguish a sparse-key skip from a lost group.
- `WatchMedia` in `rs/moq-hls/src/export/rendition.rs:4299-4321` sends every
  non-skipped `index::Item::Gap` through `Step::Recover`. On an untimed copy,
  unrecovered gaps record as unproven (`:4172-4183`, `:3576`) and commit as a
  continuity break (`:3672`) on the next group, so no segment is ever whole.
- Keeping `Step::Recover` running on untimed `lite-05`/`06` copies also has a
  severe wire and latency defect:
  - The live feed subscription uses `feed_range()` with `FEED_MAX_DELAY = 30s`
    (`rs/moq-hls/src/export/rendition.rs:82-90`).
  - On `lite-05`/`06` (`!version.has_skip()`), the subscriber records each
    sparse `SUBSCRIBE_DROP` as `Hole::stale(budget)` capped to that 30 s budget
    (`rs/moq-net/src/lite/subscriber.rs:7446-7451`).
  - `Step::Recover` opens `source.span(sequence, end)` with no live `max_age`
    budget (`rs/moq-hls/src/export/rendition.rs:4764-4775`), which misses that
    30 s stale hole and triggers a new upstream `SUBSCRIBE` via `RangeFills`
    (`per_run = !version.has_ranges()` at
    `rs/moq-net/src/lite/subscriber/fills.rs:132-138`, `Recovery::new` at
    `:762-808`) plus a 1-RTT stall on every sparse gap (~50 `SUBSCRIBE`s/s on
    20 ms audio, breaking real-time whenever RTT > 20 ms).
  - Listed-segment reads (`Fetching::Track` in
    `rs/moq-hls/src/export/rendition.rs:2803-2816`) hit the same defect for
    multi-group segments: `Plan::Row(_)` and `Plan::Cut(_)` open
    `source.span(first, last)` with no `max_age` across the segment's sparse
    keys, so every gap between cached groups in `first..=last` triggers a
    `RangeFills` (`per_run`) recovery `SUBSCRIBE`.

### Implementation

- In `WatchMedia`'s `Step::Next` (`rs/moq-hls/src/export/rendition.rs:4299-4321`),
  when `!source.timed`, pass over `index::Item::Gap` without entering
  `Step::Recover` or calling `record_unproven`. Do not branch on the negotiated
  protocol version outside `moq-net` or match on `moq_net::Error`.
- In `Fetching::Track` (`rs/moq-hls/src/export/rendition.rs:2803-2816`), avoid
  spanning across sparse gaps on untimed copies (`!source.timed`) when reading
  listed segments (`Plan::Row(_)` / `Plan::Cut(_)`), e.g., leave `span` as
  `None` when `!source.timed` so `Fetching::Groups` (`:2868-2870`) reads each
  known group key via `GroupRead::lookup` (single-key `source.span(sequence,
  sequence)`), hitting cached groups without crossing sparse gaps.
- Keep timed tracks (`source.timed == true`, including native `moq-lite-07`
  tracks) completely unchanged: non-skipped gaps still enter `Step::Recover`,
  unrecovered, unskipped gaps still record as unproven and break continuity,
  and listed-segment reads still use `source.span(first, last)`.
- Check `moq-lite-05` specifically: #13041 notes that in the late-cursor test
  `lite-05` returned nothing even before #12598. Verify whether `lite-05` works
  for both live and late cursors once fixed, or file a separate follow-up issue
  if its late-cursor behavior is an independent pre-existing bug.
- Update the masking tests that used whole-second transport timestamps
  (`Timescale::SECOND`) to keep legacy group keys consecutive and hid sparse
  keys:
  - `rs/moq-hls/src/export/mod.rs:3413`
    (`untimed_export_serves_and_records_every_group`, covering `moq-lite-05`
    and `moq-lite-06`).
  - `rs/moq-hls/src/export/tests/parts.rs:316` (`protocols_cut_the_same_parts`).
- Add regression tests covering:
  - Sparse millisecond group keys over `moq-lite-06` (and `moq-lite-05` as
    applicable) for both live and late `Rendition::segments()` cursors.
  - Sparse-key untimed `moq-lite-06` export issuing zero per-gap recovery
    `SUBSCRIBE`s during both watching and multi-group listed-segment reads.
  - Unchanged `moq-lite-07` loss-detection behavior.
- Coordinate with open PR [moq-dev/moq#12405](https://github.com/moq-dev/moq/pull/12405)
  editing `rs/moq-hls/src/export/rendition.rs`.

Public API: none. Wire: none.

## Closes

- [#13041](https://github.com/moq-dev/moq/issues/13041)
