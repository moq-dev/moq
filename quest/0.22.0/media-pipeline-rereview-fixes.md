# [L] Never serve different bytes under one HLS segment URL across edges

## Goal

Two `moq-hls` exports of the same broadcast never serve different bytes under one segment URL,
growing or listed, so a CDN in front of several edges never mixes them: an edge that missed a
group, or that bound a different sibling media publisher, serves that segment under another URL
or not at all. The URL stays known when the segment opens, as LL-HLS parts and preload hints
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
- **Validation.** Differential test across a complete and a lossy edge: sparse timestamps,
  archive replay, late skips, sibling replacement, minted identities; compare streaming GETs,
  completed ranges, and final segment bytes, including resize cuts. Sparse archive replay must
  still list its segments. #12265's
  `a_lost_group_never_changes_a_segment_url` cases (commit `8498ed0805`) are a starting point.

Public API: none expected. Wire: none expected.

## Waiting

- Maintainer: how should an HLS segment URL stay identical across edges while being known at open?
  - Identity at open, release on proven continuity (Recommended) - name by tag, pinned named sibling identity, and first group; release bytes past each group, and finalize a predecessor, only once held state proves no group between was lost: refuse with 404 before response headers, abort an active GET before any unproven byte, and answer a range only from proven parts, so LL-HLS keeps one URL and one CDN fill
  - Membership names for listed segments, parts under the open tag URL - #12265's earlier design; protects listed URLs only, and a CDN fills each segment twice
  - Accept divergence - document that a CDN must pin each viewer to one edge
