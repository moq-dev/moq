# [L] Never serve different bytes under one HLS segment URL across edges

## Goal

Two `moq-hls` exports of the same broadcast never serve different bytes under one segment URL,
growing or listed, so a CDN in front of several edges never mixes them: an edge that missed a
group, or that bound a different sibling media publisher, never serves that segment under that
URL. The URL stays known when the segment opens, as LL-HLS parts and preload hints
need, and every edge that received the same media derives the same URL.

## Plan

Left over from the v0.27 re-review fixes
([moq-dev/moq#12265](https://github.com/moq-dev/moq/pull/12265), which fixed the rest). Caused by
[moq-dev/moq#9700](https://github.com/moq-dev/moq/pull/9700) (found by reviewer).

- **The bug.** `Grid` marks a segment whole once an earlier segment was seen
  (`rs/moq-hls/src/export/grid.rs`), but the watcher reads groups with `poll_next_group`, which
  skips Ordered gaps silently. On a 2 s grid an edge that misses the group at 2.0 s lists segment
  1 as one group while a complete edge lists two, both at `seg/{tag}.1.m4s`. A catalog whose
  sibling media broadcast was replaced also keeps its tag, so two edges bound to different
  sibling publishers name segment 0 alike.
- **What was tried.** Reading `Item::Gap` as loss fails: moq-archive replay, late skip records,
  and fill drops all report holes between timestamp keys as gaps (all four `archive_tests` listed
  nothing), and a missing skip means unknown, not lost. Naming each listed segment by a digest of
  its group starts and content end (#12265's rounds 1-10) worked for listed segments but is known
  only once listed, so it cannot name the open segment that #12202 streams and the LL-HLS
  playlist addresses by byte range. Hashing the sibling's export token named the same segments
  apart on edges that reached the sibling over moq-lite-06 or moq-transport, whose identities are
  minted per session.
- **Constraints for the design.** Pin the sibling identity the rendition reads, enforcing
  `Config::named` before requesting sibling tracks for both root and lazy include renditions. In
  the 2.0, 3.5, 3.9, 4.1 s fixture, losing 3.9 moves 3.5 into the next segment while the
  segment before keeps its first group, so a first-group hash alone is not enough. A completed
  range response cannot be retracted by aborting a later stream.
- **Decided 2026-12-17 (maintainer, /quest-run):** ✅ refuse rather than truncate. A segment URL
  keeps the grid's name (tag, pinned named sibling identity, and the slot number the timestamps
  already give), and an edge releases a segment's, part's, or byte range's bytes, places a group,
  or finalizes a predecessor only once held state proves no group between them was lost, so an
  open segment still streams and its LL-HLS parts still serve as groups arrive. For a group it
  lacks it first asks upstream, as a cache must; only a `GROUP_END` span or `SUBSCRIBE_SKIP`
  proves a range empty (a later `SUBSCRIBE_START` drops groups, which is not proof), and sparse
  archive replay must still list its segments. When continuity still cannot be proven it answers
  an uncacheable (`Cache-Control: no-store`) 404 before response headers, aborts an active GET
  before any unproven byte, and lists the slot as `EXT-X-GAP` so players skip it. It never serves
  a truncated segment. 100 ms audio groups stay packed into segments of at least `MIN_SEGMENT`,
  each such group mapping to an LL-HLS part (within `MAX_PART`; other renditions keep
  `part_step`, and the change bumps `RULES`) (rejected: one group per segment, which gives
  audio-only broadcasts 100 ms segments; membership names for listed segments only, which protects
  only listed URLs and fills a CDN twice; accepting divergence and pinning viewers to one edge).
- **Validation.** Differential test across a complete and a lossy edge: sparse timestamps,
  archive replay, late skips, sibling replacement, minted identities; compare streaming GETs,
  completed ranges, and final segment bytes, including resize cuts. Sparse archive replay must
  still list its segments. #12265's
  `a_lost_group_never_changes_a_segment_url` cases (commit `8498ed0805`) are a starting point.

Public API: none expected. Wire: none expected.
