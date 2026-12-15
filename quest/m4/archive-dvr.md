# [M] DVR rewind

## Goal

A viewer seeks back by time (including wall-clock time via `sync.clock`) across a
live broadcast and a separate archive broadcast served through `archive::Consumer`
at an application-supplied path, and splices back to live playback without
duplicated or rewound media. Single-broadcast media-timestamp seeking lives in
[Seek a broadcast by media timestamp in @moq/watch](/quest/0.22.x/watch-seek.md);
this quest adds archive-path fallback past the live cache's `max_age`, wall-clock
timeline alignment, and return-to-live splicing.

## Plan

Retargeted 2026-10-17 with the [archive design](/doc/concept/archives.md):
seeking uses time ranges, not timelines, and archives are found by the host,
not through a catalog pointer. The 09-29 decisions that a recording is the
broadcast at the source path, reached by falling through a live
announcement, are superseded: moq-lite routing never falls through to a prefix
route, so the archive lives at its own path.

Decided 2026-12-14 (maintainer, `/quest-import` of
[#11773](https://github.com/moq-dev/moq/issues/11773)): ✅ single-broadcast
`seek(timestamp)` by media timestamp (`Duration` / PTS), historical catalog
resolution at `Start::Time`, and historical `Sync` anchoring with bounded decode
buffering were split out into
[watch-seek](/quest/0.22.x/watch-seek.md); this quest keeps archive-path
switching, wall-clock mapping via `sync.clock`, and return-to-live splicing.

- Within the publisher's max age, the live broadcast's cache answers the seek.
  Past it, the player subscribes to the archive broadcast (translating via
  wall-clock `sync.clock` when the archive is a separate broadcast with its own
  timeline) and splices back to the live broadcast at its live edge, without
  duplicated or rewound playback. Missing groups remain ordinary gaps.
- How the player learns the archive path is the application's choice; the
  player API takes it as input.
- Decided 2026-10-17: the player surface is `@moq/watch`. Rejected: a Rust
  player first, which no consumer needs yet.

- Decided 2026-11-15 (/quest-import of
  [moq-dev/moq#1971](https://github.com/moq-dev/moq/pull/1971), a deep
  replay window up to live, such as 72 hours): this quest owns it, with no
  quest of its own. Rejected: a synchronous `GroupSource` callback on the
  live track, since a callback forces history reads to block (bad over S3).
  An application with its own store answers evicted groups through
  `track::Producer::requests()`, whose `FillGroups` it serves asynchronously, or
  records with `moq-archive`. Rejected: serving the deep window on the live
  track itself, since its `max_age` marks those groups `Old`; the archive
  stays at its own path.

Test seeks within the cache, past it into the archive (including across separate
live/archive timelines via `sync.clock`), across a pruned start, over missing
groups, and return to live.

## Required

- [Seek a broadcast by media timestamp in @moq/watch](/quest/0.22.x/watch-seek.md) - provides single-broadcast media-timestamp `seek()`, historical catalog lookup, and non-expiring `Sync` anchoring
