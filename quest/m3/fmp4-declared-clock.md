# [S] fMP4 decode times come from the declared reorder depth

## Goal

The fMP4 exporter authors decode times from the rendition's declared reorder depth with `container::declared::DeclaredClock`, as the TS, FLV, and MKV exporters do, so sub-GOP fragments of variable-rate B-frame video decode at their group's presentation slots instead of at durations capped at the catalog cadence: a stall longer than the cadence shows as its real gap, and each group's leading `depth` frames follow `DeclaredClock`'s monotonic cross-group spacing rule ([declared-clock-spacing](/quest/m3/declared-clock-spacing.md)). `moq export fmp4`, HLS packaging, and `moq export mp4` share the change.

## Plan

Follows [moq-dev/moq#7491](https://github.com/moq-dev/moq/pull/7491), which keeps fMP4 decode times increasing in fragments shorter than a GOP by capping inferred durations at the catalog cadence for a rendition that may reorder. That cap is exact for constant-rate B-frame video, but an H.264 or H.265 rendition that doesn't declare `reorder: 0` and stalls longer than the cadence gets the cadence rather than the real gap. #7491 named this as the alternative it didn't take. It needs #7491 to land first; this replaces its cap.

Decided 2026-11-01 (maintainer, follow-up planning after the 2026-11-01 /quest-afk run): m2. One decode-time rule across every exporter is simpler than a cadence cap in one of them.

Amended 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ `DeclaredClock` spaces each group's leading `depth` frames after the first group by observed slot period bounded strictly above the previous group's last DTS rather than 1 tick ([declared-clock-spacing](/quest/m3/declared-clock-spacing.md)), avoiding GOP-boundary DTS pileups in TS export and hardware IRDs while guaranteeing `tfdt` never steps back across GOPs (rejected: keeping 1-tick spacing; adding wire DTS).

- `DeclaredClock` (`rs/moq-mux/src/container/declared.rs`) holds depth frames per group before releasing them and decodes the first group's leading depth frames 1 tick apart up to the earliest slot (and subsequent groups' leading frames spaced strictly between the previous group's last DTS and the earliest slot), so Group 0's DTS can fall before the timeline's zero. Settle how fMP4 writes that: a version 1 `trun` with signed composition offsets, or an edit list, and what each costs HLS and `export mp4`'s rebuilt sample tables.
- A rendition that declares no depth keeps today's inference, including #7491's rule.
- Keep #7491's tests (`tfdt` never steps back across sub-GOP fragments, ffprobe reads every fragment) and add a variable-rate B-frame case with a stall longer than the cadence, whose decode times follow the presentation slots across the stall. `DeclaredClock` derives DTS from PTS and depth alone, so a gap that only the encoder's own decode times would show is out of reach and not a goal.

Found 2026-11-14 by the [feature review](/quest/m3/release/feature-review.md):
the exporters break exact timestamp ties four ways. fMP4 gives a frame the
cadence ([moq-dev/moq#8470](https://github.com/moq-dev/moq/pull/8470)),
`DecodeClock` nudges the DTS, FLV bumps it, and `DeclaredClock` refuses an
exact repeat, so an MP4 with one repeated timestamp exports to fMP4 but fails
to FLV. [moq-dev/moq#8716](https://github.com/moq-dev/moq/pull/8716) retimed
the demo's source, so no test exercises an exact repeat any more. Since this
quest makes `DeclaredClock` the one decode-time rule, settle one tie rule with
it and add an exact-repeat case to each exporter's tests.

Public API: none. Wire: none.

## Related

- [Space DeclaredClock leading frames by frame period instead of 1 tick](/quest/m3/declared-clock-spacing.md) - settles `DeclaredClock`'s leading-frame spacing rule
