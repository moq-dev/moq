# [S] One last-sample rule for HLS fragments and manifests

## Goal

`moq-hls` gives the same segment bytes and manifest timing for one segment URL on every edge
and relay path, `lite-06` hops included, pauses included.

## Plan

[moq-dev/moq#9700](https://github.com/moq-dev/moq/pull/9700) lets the exporter read lite-07
`group.end()` (GROUP_END), so a segment lists as soon as its newest group ends at or past the
next grid line. Two of the review findings the maintainer accepted on that change are still open.
Both show up only around pauses:

1. **Different bytes under one URL across edges.** An edge that gets the group over moq-lite-06
   sees no GROUP_END, so its fragment's last sample runs to the next group's start. A lite-07
   edge ends that sample at GROUP_END instead (`Fetch::poll_fragment` in
   `rs/moq-hls/src/export/rendition.rs`, `declared.or(content)`).
2. **DASH `S@d` can disagree with its fragment, on pure `lite-07` paths too.** The grid uses
   GROUP_END for a segment's content end only when the watcher sees it before the next group
   starts (`Grid::place` in `rs/moq-hls/src/export/grid.rs`,
   `open.stop.unwrap_or(group.media)`). The fragment reads the group's own end, so the two
   diverge whenever the successor arrives before GROUP_END.

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ pulled back from `m3` to `m2` so mixed `lite-06`/`lite-07` rollout URL byte divergence and pure `lite-07` DASH `S@d` mismatches are fixed before `0.22.0` ships (reversing [moq-dev/moq#9842](https://github.com/moq-dev/moq/pull/9842)'s move to `m3`).

`lite-06` stays a negotiated version next to `lite-07` (`rs/moq-net/src/version.rs`), so a
relay rollout can still put a `lite-06` hop between a publisher and an exporter. Fixing (1)
therefore needs one last-sample rule that every path computes the same way, and that is the
decision below.

Maintainer decisions (2026-12-04):

- ✅ Segment last-sample timing (findings 1 and 2): keep "GROUP_END, else the next group's
  start", and make the manifest wait for a segment's last group to end, so the DASH `S@d` and the
  fragment always use the same end (`Grid::place` / `Grid::end` never list an end the fragment
  would disagree with). Cross-edge byte divergence behind `lite-06` hops is accepted until
  `lite-06` hops are gone.
- ✅ Bounded-subscribe staleness: fix in `moq-net` (Rust and JS) so a bounded range judges the
  track's max age against the successor and live edge past its end, as `fetch_group()` does,
  refusing such a group as `Old`. The reader's own budget keeps judging within its window, so
  resume's clipped copy subscriptions are unchanged. Not a `0.22` cut blocker: it ships in
  `0.22.x` if it misses the cut.

## Related

- [HLS metadata indexing](/quest/m3/hls-metadata-indexing.md) - also times segments from wire
  GROUP_END
