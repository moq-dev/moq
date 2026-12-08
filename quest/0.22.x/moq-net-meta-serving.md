# [M] Public metadata-copy serving, header-only writes, and ordered metadata reader in moq-net and js/net

## Goal

`moq-net` (Rust) and `@moq/net` (JS) expose the shared metadata-serving and ordered-reading primitives needed by both `moq-hls` live metadata indexing and `moq-archive` VOD serving: a public opt-in on broadcast request handling to serve a separate metadata copy, a public header-only group write that preserves each frame's declared wire size, and an ordered metadata subscriber (`meta::Subscriber::ordered()`) exposing the same `is_skipped` / `isSkipped` query as `track::Ordered` without changing `Ordered::Item` in `0.22.x`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract these shared `moq-net` / `@moq/net` prerequisites out of [hls-metadata-indexing](/quest/m3/hls-metadata-indexing.md) and [hls-archive-vod](/quest/m3/hls-archive-vod.md) into this single quest so neither HLS quest bundles `moq-net`/`js/net` API changes with HLS/archive work (rejected: leaving both HLS quests racing on `moq-net` API changes).

Note on declared skips (`SUBSCRIBE_SKIP`): `track::Ordered::is_skipped` (`rs/moq-net/src/model/track.rs:17529`) and `Ordered.isSkipped` (`js/net/src/track.ts:8456`) already exist and already keep publisher-declared skips out of `Item::Gap`. Do **not** add a new `Item::Skip` variant to `track::Ordered::Item` in `0.22.x`: shipped `@moq/hang` readers (`js/hang/src/container/consumer.ts:403`) branch on `item.kind === "gap"` and read `item.group` for all other items, so adding a new `Item` kind breaks existing `0.22.x` JS players.

Steps:
- **Public metadata-copy opt-in (`rs/moq-net/src/model/broadcast.rs`, `js/net`):** expose a public opt-in on the broadcast request API (mirroring crate-private `broadcast::Producer::serve_meta`) so an archive or dynamic publisher can answer metadata-only subscriptions from a dedicated metadata copy instead of falling back to its payload copy.
- **Public header-only group write (`rs/moq-net/src/model/group.rs`, `js/net`):** expose a public header-only frame write (mirroring crate-private `group::Producer::write_header`) that preserves each frame's declared payload size without allocating or writing empty-size payload frames.
- **Ordered metadata reader (`rs/moq-net/src/model/meta.rs`, `js/net`):** add `meta::Subscriber::ordered()` yielding groups, group ends (`meta::Group::end()`), and gaps in key order through the shared `track::Ordered` logic, and mirroring `track::Ordered::is_skipped` / `Ordered.isSkipped` so callers distinguish publisher-declared skips (`SUBSCRIBE_SKIP`) from missing/dropped gaps without extending `Item`.
- Add unit tests in Rust and JS covering metadata-copy serving, declared-size header writes, out-of-order metadata group arrival through `ordered()`, and `is_skipped` / `isSkipped` distinguishing declared skips from dropped gaps. Run `just check` and `just test interop --all`.

Public API: additive metadata-copy opt-in, header-only group write, and ordered metadata subscriber (`meta::Subscriber::ordered()` with `is_skipped`/`isSkipped`) in `moq-net` and `@moq/net` (patch-safe in `0.22.x`; `Ordered::Item` stays unchanged). Wire: none.
