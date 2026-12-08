# [M] Public metadata-copy serving, header-only writes, and ordered skip items in moq-net and js/net

## Goal

`moq-net` (Rust) and `@moq/net` (JS) expose the shared metadata-serving and ordered-reading primitives needed by both `moq-hls` live metadata indexing and `moq-archive` VOD serving: a public opt-in on broadcast request handling to serve a separate metadata copy, a public header-only group write that preserves each frame's declared wire size, an ordered metadata subscriber (`meta::Subscriber::ordered()`), and a distinct declared-skip item on `track::Ordered` (separating publisher `SUBSCRIBE_SKIP` from missing/dropped gaps).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract these shared `moq-net` / `@moq/net` prerequisites out of [hls-metadata-indexing](/quest/m3/hls-metadata-indexing.md) and [hls-archive-vod](/quest/m3/hls-archive-vod.md) into this single quest so neither HLS quest races on adding `track::Ordered`'s skip item or bundles `moq-net`/`js/net` API changes with HLS/archive changes (rejected: leaving both HLS quests racing on who adds `Item::Skip`).

Steps:
- **Public metadata-copy opt-in (`rs/moq-net/src/model/broadcast.rs`, `js/net`):** expose a public opt-in on the broadcast request API (mirroring crate-private `broadcast::Producer::serve_meta`) so an archive or dynamic publisher can answer metadata-only subscriptions from a dedicated metadata copy instead of falling back to its payload copy.
- **Public header-only group write (`rs/moq-net/src/model/group.rs`, `js/net`):** expose a public header-only frame write (mirroring crate-private `group::Producer::write_header`) that preserves each frame's declared payload size without allocating or writing empty-size payload frames.
- **Ordered metadata reader (`rs/moq-net/src/model/meta.rs`, `js/net`):** add `meta::Subscriber::ordered()` yielding groups, group ends (`meta::Group::end()`), skips, and gaps in key order through the shared `track::Ordered` logic.
- **Declared-skip item on `track::Ordered` (`rs/moq-net`, `js/net`):** report publisher-declared skips (`SUBSCRIBE_SKIP`) as their own `Ordered` item (for example `Item::Skip(Range<u64>)`) distinct from dropped/missing `Item::Gap` (which currently folds both into `StreamError::NotFound`), so `moq-hls` and `moq-archive` can distinguish intentional skips from packet/cache loss.
- Add unit tests in Rust and JS covering metadata-copy serving, declared-size header writes, out-of-order metadata group arrival through `ordered()`, and declared skips vs dropped gaps. Run `just check` and `just test interop --all`.

Public API: additive metadata-copy opt-in, header-only group write, ordered metadata subscriber, and declared-skip `Ordered` item in `moq-net` and `@moq/net` (patch-safe in `0.22.x`). Wire: none.
