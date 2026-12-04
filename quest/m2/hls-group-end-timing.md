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

## Waiting

- Maintainer: Which rule times a segment's last sample, so one URL gives the same fragment and `S@d` on every edge (an edge over `lite-06` never sees GROUP_END)?
  - Sample-based (Recommended) - the last sample's duration comes from in-band data (a codec duration or duration marker), else the spacing of the samples before it, never from GROUP_END or the successor, and the grid computes `S@d` by the same rule. Bytes no longer depend on the wire version or on arrival order. GROUP_END only decides when a segment lists. Costs: the watcher must compute the same rule for `S@d`, and on variable frame rate the last sample can be off by a frame, leaving a small gap or overlap at the boundary.
  - GROUP_END, else successor - keep today's rule and make the grid wait for a segment's last group to finish before completing it. That removes the arrival-order difference in (2), but `S@d` only matches the fragment if the grid also takes the muxer's precedence (an in-band last-sample duration first, as CMAF passthrough carries, then GROUP_END, then the successor's start). Otherwise a group closed without GROUP_END before a pause puts the pause in `S@d` while the fragment ends before it. (1) remains on mixed `lite-06`/`lite-07` paths until the rollout ends. Costs: a short listing delay whenever the successor arrives before GROUP_END.
- Maintainer: A segment fetch reads its groups through one bounded `SUBSCRIBE` (`Start::Time`), not `fetch_group()`. The span already judges freshness within its own range: it clamps its budget to `max_age` and checks both media time and wall clock against the window it can serve (`poll_drift` and `drifted_by` in `rs/moq-net/src/model/track.rs`). A group with a declared end, or one followed by another group in the same span, is therefore refused as `Old` once past `max_age` (`a_span_refuses_a_group_past_max_age_as_a_fetch_does`). What the span does not use is anything outside its range: the successor group and the live edge that `fetch_group()` judges against. So a segment's last group closed without GROUP_END (a `lite-06` publisher, CMAF passthrough) is served long after `fetch_group()` refuses it, because only the out-of-range successor bounds it. Should a bounded span judge drift against the successor and live edge outside its range, as `fetch_group()` does?
  - Judge drift on a bounded range (Recommended) - change moq-net so a `Start::Time` range with an end judges drift against the track's successor and live edge past its end, as `fetch_group()` does. The exporter's one-request fetch stays, and every bounded history reader gets the same freshness rule. This changes moq-net behavior for those readers.
  - Fetch each group - go back to one `fetch_group()` per group for timed tracks. Exact parity, at the cost of a round trip per group (many per segment on audio).
  - Accept the difference - a listed segment's groups stay servable while cached. A segment's last group without GROUP_END stays servable while cached, contrary to the quest's original goal.

## Related

- [HLS metadata indexing](/quest/m3/hls-metadata-indexing.md) - also times segments from wire
  GROUP_END
