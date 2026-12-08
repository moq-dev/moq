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

1. **moq-net skip runs:** `track::Ordered` yields a skip item (such as
   `Item::Skip(range)`) for each run of keys the publisher declared skipped,
   distinct from `Item::Gap` for drops and other gaps, and mirrored in
   `js/net`. Today it yields only groups and gaps and offers
   `is_skipped(range)`, so finding runs means probing key by key, which costs
   work the publisher controls. A skip the ordered read learns of after it
   already handed out the group above it (one replacing a drop or an aged-out
   gap) still reaches the recorder as a skip run.
2. **Archive v3 skip-range format (`rs/moq-archive/src/layout.rs`):**
   - Object version 3 stores skip ranges, with readers decoding `2..=CURRENT`
     and `.info` staying at v2, as settled for
     [archive-v2-group-end](https://github.com/moq-dev/moq/pull/10306)
     (decided 2026-12-01). Any number of skip runs fit in one hole, including
     runs a drop interrupts.
   - Write-once skip-only records, written after the fact, carry skips that no
     group object can: a trailing skip with no following group (the track
     finishes or the recorder stops), a late skip arriving after the object
     holding its neighbors flushed, and a skip below a group the recorder
     resumes past frame 0, whose continuation object carries no run.
   - Strict expand-before-contract rollout: ship v3 decoding in an earlier
     release while writers still emit v2, require every reader serving a
     shared archive prefix to upgrade to a v3-capable release before enabling
     v3 writes on that prefix (with the fresh-prefix note in
     `doc/setup/upgrade.md` and the PR's `Impact` section, leaving
     `rs/moq-archive/MIGRATE.md` to the release cut, for deployments that must
     keep v2-only readers), and flip writers to emit v3 only in a later
     release (or hold v3 writes for the next breaking release), so deployed
     `0.22.0` readers never fail with `Error::Version(3)`.
3. **Recorders:** the `moq-archive` producer records each skip run from the
   ordered read, writing skip-only records for the cases above, with no
   per-key probing.

The gaps [moq-dev/moq#11006](https://github.com/moq-dev/moq/pull/11006)'s
`## Waiting` lists, all closed here: skips in the middle of a hole that a
drop interrupts; skips with no following group, which `Live::end`
(`rs/moq-archive/src/consumer/track.rs`) today answers `Skipped` whatever
upstream said; late skips; and skips below resumed continuation objects.
Replaying the recorded runs as the strict answers, live and historical alike,
is [archive-hole-verdicts](/quest/m3/archive-hole-verdicts.md), which reworks
onto this quest.

Public API: additive skip item from `track::Ordered` in `moq-net` and
`js/net`. Stored format: `moq-archive` object version 3 with skip ranges and
skip-only records, decoded `2..=CURRENT`. Wire: none.
