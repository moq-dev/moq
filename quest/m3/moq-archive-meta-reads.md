# [M] Container-agnostic header-only reads, metadata serving, and v3 skip decoding in moq-archive

## Goal

`moq-archive` stays container-agnostic (depending only on `moq-net`, never `moq-mux` or `hang`), answers metadata-only subscriptions via ranged reads of its per-object frame tables without downloading media payload bytes, switches `Consumer::open`/`refresh` to header-only ranged reads and payload fills to ranged group GETs, and ships backward-compatible `2..=3` archive object decoding for declared skip ranges (`SUBSCRIBE_SKIP`) while writers continue emitting version 2 (expand phase of expand-before-contract).

Non-goals: flipping `moq-archive::Producer` to write version 3 skip objects (deferred to [moq-archive-v3-skip-writes](/quest/m4/moq-archive-v3-skip-writes.md) once v3-capable readers deploy).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `moq-archive` header-only reads and v3 decoding out of [hls-archive-vod](/quest/m3/hls-archive-vod.md) and split the v3 writer flip into [moq-archive-v3-skip-writes](/quest/m4/moq-archive-v3-skip-writes.md), resolving the single-PR expand-before-contract contradiction where `hls-archive-vod.md` previously both required writers to stay on v2 and required an end-to-end v3 skip-write test (rejected: keeping all 4 crates and v3 writes inside `hls-archive-vod.md`).

Steps:
- **Ranged header-only reads (`rs/moq-archive/src/consumer/mod.rs`, `consumer/track.rs`):**
  - Update `Consumer::open` and `refresh` to read only per-object frame-table headers (never GETting whole media objects for unwatched tracks).
  - Update payload fills in `consumer/track.rs` to issue ranged GETs covering only the requested groups rather than whole archive objects.
- **Metadata-only subscription serving (`rs/moq-archive`):**
  - Use the public metadata-copy opt-in and `group::Producer::write_header` from [moq-net-meta-serving](/quest/0.22.x/moq-net-meta-serving.md) to answer metadata-only subscriptions via ranged frame-table reads, emitting persisted frame headers, `GROUP_END` extents, and decoded skips without downloading media payload bytes.
- **Expand-phase v3 decoding (`rs/moq-archive/src/layout.rs`):**
  - Keep `.info` at v2 and accept archive object versions `2..=3`, decoding v3 declared-skip ranges (`SUBSCRIBE_SKIP`, including metadata-only skip records) and replaying them via `Producer::skip_groups`.
  - Keep `Producer` writing v2 objects in this PR so deployed `0.22.0` readers never see `Error::Version(3)`. Test v3 skip decoding and replay via synthetic v3 archive object fixtures.
  - Document the expand-before-contract upgrade requirement (all readers on a shared prefix must run a v3-capable release before v3 writes turn on, or use a fresh prefix) in `doc/setup/upgrade.md`.

Public API: none (internal consumer/format expansion in `moq-archive`). Stored format: adds backward-compatible `2..=3` object decoding for skip ranges while writers remain on v2. Wire: none.

## Required

- [Public metadata-copy serving and ordered skip items](/quest/0.22.x/moq-net-meta-serving.md) - provides public metadata-copy opt-in, `write_header`, and `Ordered` skip items

## Related

- [Enable moq-archive v3 skip writes](/quest/m4/moq-archive-v3-skip-writes.md) - contract phase flipping `Producer` to write v3 skip records after v3 readers deploy
- [Zero-payload archive and VOD HLS indexing](/quest/m3/hls-archive-vod.md) - consumes ranged metadata serving for VOD and range playlists
