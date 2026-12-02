# [L] A steady sparse-key broadcast stops growing over moq-lite-06

## Goal

The [steady run](/test/steady/README.md) passes on `moq-lite-06`, the version
clients negotiate by default: `moq-relay` and `moq export ts --passthrough`
level off after warm-up, and the export stops warning "media skipped
upstream" on every group. That covers tracks whose frames carry no duration:
the passthrough track `0.m2ts` and the media-aware export's verbatim `N.ts`
tracks (one frame per group), which log a false gap at group boundaries on
lite-06 and none on lite-07. The weekly steady run covers lite-06 as well as
lite-07.

## Plan

Measured 2026-11-25 on `main` and earlier rounds of
[moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579): over lite-06,
with 60 groups a second, the relay and the export each grew about 75 bytes a
group, while the import stayed flat. That growth came with sparse keys
([moq-dev/moq#8638](https://github.com/moq-dev/moq/pull/8638)), which skip
the keys between each group's start time.

With structural coalescing in #9579 (`Report::Final`), final `SUBSCRIBE_DROP`
runs and served groups now coalesce in `Record::reported`, which cuts the
relay and export growth in a 30-120 s lite-06 run to about +22 B/group (relay)
and +10 B/group (export). What still remains on lite-06:

- lite-06 has no `SUBSCRIBE_SKIP`, so `lite::Publisher::hole` sends each
  skipped run as `SUBSCRIBE_DROP`, which the subscriber reads as
  `StreamError::Old` (a drop, not `Hole::Skip`).
- Arrival-order readers with an unbounded budget still keep gaps between drops
  in `Record::delivered`, because only `Hole::Skip` is absorbed into
  `delivered` (a real drop must never hide a late-arriving group).
- The export's `Ordered` reader still returns each drop between groups as a
  gap, which `moq-mux` logs as "media skipped upstream" on every group.
- Full 900 s steady verification and a lite-06 lane in the weekly steady run.

Options, to settle before building:

- Distinguish sparse-key inter-group gaps on lite-06 (or suppress the export's
  per-group warning on gaps that no group started in) and verify a full 900 s
  lite-06 steady run before adding it to the weekly steady run.
- Leave lite-06 as-is until lite-07 is published and becomes the default.

Recommendation: verify the full 900 s lite-06 steady run (fixing any remaining
`delivered` growth if present), suppress the noisy per-group warning on gaps
that no group started in, and add lite-06 to the weekly steady run. Keep any
version difference inside `moq-net`.

Decided 2026-11-30 (maintainer, `/quest-run`): ✅ keep this quest (rejected:
drop it). Re-scope it once
[moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954), which drops
lite-05/06 timestamps, and
[lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md) land: either
may shrink or remove the lite-06 skip and warning work above. #9954 has
landed; lite06-refuse-anchors has not.

Decided 2026-12-01 (maintainer, /quest-import of
[#10014](https://github.com/moq-dev/moq/issues/10014)): ✅ consolidate the
duration-less false gaps here (rejected: a standalone quest; won't fix,
relying on lite-07 becoming the default). Replayed on `main`, 290 s of a
25 Mb/s capture logged 2 false gaps on the passthrough export and 9,023 on
the media-aware export over lite-06, and none over lite-07. Without
`SUBSCRIBE_SKIP` or `GROUP_END`, `moq-mux`'s consumer
(`rs/moq-mux/src/container/consumer.rs`) ends a group one picture step past
its last timestamp. A passthrough object runs from one PCR to the next with
`duration: None` (`container/ts/passthrough.rs`), so one longer than the
largest recent step reads as a skip. A verbatim track (`register_verbatim` in
`container/ts/import.rs`) holds one frame per group, so its step is zero and
every boundary past `CONTIGUITY_TOLERANCE` reads as one.

The reporter's fix, judging a duration-less step by the next group's first
timestamp, accepts any forward timestamp: it would hide real loss, break the
consumer's gap tests, and need `moq-mux` to branch on the wire version, which
it may not. Not goals: weakening gap checks on other versions, or a version
branch outside `moq-net`. Side win, if cheap: exact codec durations for AC-3
and E-AC-3, as MP2 got in
[moq-dev/moq#9378](https://github.com/moq-dev/moq/pull/9378).

## Closes

- [#10014](https://github.com/moq-dev/moq/issues/10014) - export ts on moq-lite-06 logs `media skipped upstream` at group boundaries of tracks whose frames carry no duration

## Related

- [Relay soak](/quest/m4/relay-soak.md) - reuses the same growth judge for churn
- [Raw TS passthrough](/quest/m2/ts-passthrough-msfts.md) - changes `0.m2ts` to raw objects, leaving `N.ts` as is
