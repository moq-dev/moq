# [L] Persist every upstream skip in moq-archive

## Goal

`moq-archive` persists every skip the upstream source declared
(`SUBSCRIBE_SKIP`), so a replay can answer strictly: `Skipped` only for keys
upstream said were skipped, and a drop (`NotFound`) for every other hole.
Recorders write these skip ranges, and moq-net hands them to the recorder as
skip runs, so recording costs work proportional to the runs rather than the
keys they span.

## Plan

Decided 2026-12-07 (maintainer, on
[moq-dev/moq#11006](https://github.com/moq-dev/moq/pull/11006#issuecomment-7501164358)):
✅ split skip ranges into their own quest, taken from
[HLS archive VOD](/quest/m3/hls-archive-vod.md) scope items 1 and 2, ahead of
both that quest and [archive-hole-verdicts](/quest/m3/archive-hole-verdicts.md)
(rejected: building skip ranges inside archive-hole-verdicts; landing strict
answers without v3, which regresses timed tracks whose holes are all
publisher skips).

Scope:

1. **moq-net skip runs:** an opt-in read on `track::Ordered` yields a skip
   item for each run of keys the publisher declared skipped, distinct from
   `Item::Gap` for drops and other gaps, mirrored in `js/net`. It is a new
   declaration in both languages (a new method or mode), so existing
   `Ordered` readers and the closed `Item` union in `js/net/src/track.ts`
   keep their items, which keeps the change additive. Today `Ordered` yields
   only groups and gaps and offers `is_skipped(range)`, so finding runs means
   probing key by key, which costs work the publisher controls.
   - A late skip (one replacing a drop or an aged-out gap below a group the
     read already handed out) never re-enters the key-ordered stream, which
     tells each gap once in key order. The opt-in read reports it on its own
     channel, documented as possibly below the cursor and overriding the
     earlier gap, so the recorder still persists it.
2. **Archive v3 skip-range format (`rs/moq-archive/src/layout.rs`):**
   - Object version 3 stores skip ranges, with readers decoding `2..=CURRENT`
     and `.info` staying at v2, as settled for
     [archive-v2-group-end](https://github.com/moq-dev/moq/pull/10306)
     (decided 2026-12-01). Any number of skip runs fit in one hole, including
     runs a drop interrupts.
   - Write-once skip-only records, written after the fact, carry skips that no
     group object can, batched into one record per flush (as group objects
     are), so their count grows with flushes, not with skip messages: a trailing skip with no following group (the track
     finishes or the recorder stops), a late skip arriving after the object
     holding its neighbors flushed, and a skip below a group the recorder
     resumes past frame 0, whose continuation object carries no run.
   - Strict expand-before-contract rollout: this quest ships v3 decoding
     (`2..=CURRENT`) and the v3 writer while recorders still emit v2 by
     default, so deployed `0.22.0` readers never fail with
     `Error::Version(3)`. Tests raise the writer version without public API.
     Flipping the default to v3 changes the stored format, a wire change by
     [Releases](/RELEASE.md#releases), so it is
     [archive-write-v3](/quest/0.23.0-wire/archive-write-v3.md).
3. **Recorders:** the `moq-archive` producer records each skip run from the
   opt-in read, writing skip-only records for the cases above, with no
   per-key probing.

The gaps [moq-dev/moq#11006](https://github.com/moq-dev/moq/pull/11006)'s
`## Waiting` lists, all closed here: skips in the middle of a hole that a
drop interrupts; skips with no following group, which `Live::end`
(`rs/moq-archive/src/consumer/track.rs`) today answers `Skipped` whatever
upstream said; late skips; and skips below resumed continuation objects.
Replaying the recorded runs as the strict answers, live and historical alike,
is [archive-hole-verdicts](/quest/m3/archive-hole-verdicts.md), which reworks
onto this quest.

Public API: additive opt-in skip read on `track::Ordered` in `moq-net` and
`js/net`. Stored format: `moq-archive` decodes object version 3 with skip
ranges and skip-only records (`2..=CURRENT`); default writes stay v2. Wire:
none.
