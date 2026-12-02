# [S] A steady sparse-key broadcast exports without per-group warnings over moq-lite-06

## Goal

`moq export ts --passthrough` stops warning "media skipped upstream" on every
group of the [steady run](/test/steady/README.md) over `moq-lite-06`, while a
group really lost upstream still warns.

## Plan

Measured 2026-12-01 on a full 900 s lite-06 steady run: every process levels
off (300-900 s: import +14.6, relay -7.2, export -2.9 B/group), and `just test
steady` runs lite-07 and then lite-06 in Nightly. The export still logged the
warning 54008 times, once per group.

Lite-06 has no `SUBSCRIBE_SKIP`, so the keys between a sparse track's groups
arrive as `SUBSCRIBE_DROP`, read as superseded, and the export's reader
(`rs/moq-mux/src/container/consumer.rs`) has to prove each step over them from
the media: the next group's first frame must start within one picture of where
the content read so far ended. Frames with no duration teach it that picture
step only from two frames in the same group. The steady source makes every
frame an IDR, so each group holds one TS object and every boundary warns. GOP-sized
groups, and the passthrough's one-second fallback groups, hold many objects
and already pass the check over lite-06.

Decided 2026-11-30 (maintainer, `/quest-run`): ✅ keep this quest (rejected:
drop it), and re-scope it once
[moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954), which dropped
lite-05/06 timestamps and has landed, and
[lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md), still pending,
land.

Options, to settle before building:

- Drop this goal: only all-intra sources make one-picture groups, and lite-07,
  once it is the default, declares the skips.
- Learn a durationless track's picture step across groups too (the smallest
  step between consecutive pictures), so a one-picture group continues at that
  step; a lost group still leaves a step of two pictures.
- Have `moq-net` say whether a track's feed can declare skips, and log the
  boundaries the export cannot judge at debug, counted apart from real loss.

## Related

- [Relay soak](/quest/m4/relay-soak.md) - reuses the same growth judge for churn
- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - makes lite-07 the default
- [Refuse lite-05/06 anchors](/quest/m2/lite06-refuse-anchors.md) - may shrink the lite-06 work left here
