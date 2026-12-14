# [M] Keep independently fetched HLS segments on one decode timeline

## Goal

Audio and video segments re-import through `fmp4::Import` and each segment's
`tfdt` is at least the preceding segment's `tfdt` plus its sample durations,
even when the last sample and the next keyframe round to the same tick.
A segment URL must still name identical bytes on late-joining edges and
under out-of-order or concurrent requests.

## Plan

[The original review](https://github.com/moq-dev/moq/pull/8470#discussion_r4535290026)
found this in both streaming export and HLS. [The streaming export fix](https://github.com/moq-dev/moq/pull/11913)
clamps each independent fragment to the later of its first presentation time
and the previous decode end. This quest stays open for HLS.

Decided 2026-12-14 (afk, /quest-afk): keep independent segment fetches stateless
until the boundary can be derived deterministically. A previous-request cache
depends on fetch order and walking backwards can require unbounded history.

Reproduce with `Muxer::fragment` as called by `Fetch::poll_fragment` in
`rs/moq-hls/src/export/rendition.rs`. Give the first segment samples every
20 ms from zero through 1.98 s, then one at 1,999,999 µs. Pass the next
keyframe's 2 s timestamp as the content end. At 30 fps VP8 the first decode
end is 61,000 ticks and the next start is 60,000. With 20 ms Opus packets
(TOC 0x08) they are 96,960 and 96,000. A single segment spanning several
groups already accumulates durations across them in one `trun`.

`GROUP_END` and `row.content` are presentation boundaries. Neither supplies
a preceding decode end. The last sample cannot fit in zero ticks, and a
codec duration may be fixed. Preserve signed composition offsets, cadence,
and DASH time addressing. Bump `grid::RULES` when segment bytes change.
Test both codecs through HLS in forward and reverse request order and on
a fresh edge, checking the decoded times and re-import as above.

## Waiting

- Maintainer: How should independently served segments learn their decode boundary without fetching earlier media?
  - Carry an authoritative decode anchor with the media (Recommended) - preserves sample durations and works on late edges, but needs a format design and rollout plan
  - Retime samples within the previous segment - avoids new metadata but needs a policy for fixed codec durations and segments with fewer ticks than samples

## Related

- [Declared video clock](/quest/0.22.0/fmp4-declared-clock.md)
