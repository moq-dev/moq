# [M] Split rs/moq-hls/src/export/rendition.rs into domain submodules

## Goal

Decompose `rs/moq-hls/src/export/rendition.rs` (6,167 lines; 5.5k production lines plus inline tests, the single highest review-finding file in the repository) into cohesive private submodules under `rs/moq-hls/src/export/rendition/` (beside existing `index.rs`, `parts.rs`, and `test.rs`), keeping every HLS/LL-HLS/DASH export behavior and public API identical.

Non-goals: changing HLS playlist generation, LL-HLS part cutting, lineage handovers, or public APIs (tracked separately in [hls-ll-hls-replacement-parts](/quest/0.22.0/hls-ll-hls-replacement-parts.md) and [hls-part-windows](/quest/0.23/hls-part-windows.md)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ keep a standalone `[M]` zero-behavior-change decomposition of `rs/moq-hls/src/export/rendition.rs` in `0.22.0` after five of the six LL-HLS continuity bugs (`#13767`, `#13769`–`#13772`) landed in [moq-dev/moq#13779](https://github.com/moq-dev/moq/pull/13779) and [moq-dev/moq#13780](https://github.com/moq-dev/moq/pull/13780) and [hls-ll-hls-replacement-parts](/quest/0.22.0/hls-ll-hls-replacement-parts.md) was promoted to `0.22.0` (rejected: leaving `rendition.rs` as a 6.2k-line monolith).

Verified layout on `origin/main` (`rs/moq-hls/src/export/rendition.rs`, 6,167 lines; existing submodules `rendition/{index,parts,test}.rs`):

- **Media handles, init/query tasks, and metadata** (~L51-L515, ~L683-L723): `Kind`, `Init`, `Run`, `Config`, `Media`, `Handle`, `Capture`, `Query`, `Metadata`.
- **Lineage, handoff, `PartTarget`, claim, and demand/idle lifecycle** (~L516-L949): `PartTarget`, `Handoff`, `Lineage`, `Claim`, `Resize`, `At`, `Price`, `Rendition` struct, `Watcher`, `Building`/`Built`, `Demand`, `Idle`.
- **`Rendition` constructors, playlist snapshots, and segment queries** (~L950-L2569): `impl Rendition` (snapshot rendering, lineage folding, init/segment serving).
- **Segment fetch, cutting, init loading, and playlist task** (~L2570-L3593): `Fetch`, `Cutting`, `Plan`, `Next`, `Size`, `Fetching`, `Reached`, `Cut`, `Cutter`, `LoadInit`, `Loading`, `Playlist`, `InitBuild`.
- **Live media watcher (`Follow`, `WatchMedia`) and reach/group reading** (~L3594-L5502): `WatchMedia`, `Recovery`, `Step`, `Probe`, `Follow`, `WatchEnd`, `Reach`, `First`, `GroupTrack`, `GroupLookup`, `InitRead`, `Span`, `GroupRead`.
- **Inline unit tests** (~L5503-L6167): move into `rendition/test.rs` (or keep alongside `rendition/test.rs`).

Steps:

1. Extract cohesive private submodules under `rs/moq-hls/src/export/rendition/` (for example `media.rs`, `lineage.rs`, `snapshot.rs`, `fetch.rs`, `watch.rs`, `read.rs`, plus consolidating the trailing `#[cfg(test)]` block into `test.rs`), keeping `rendition.rs` as the thin module root preserving `pub enum Kind`, `pub struct Rendition`, and all `pub(super)`/`pub(crate)` exports unchanged.
2. Keep previously private fields at `pub(super)` where sibling submodules need access, preserving every existing `pub` field on `Rendition` (`rs/moq-hls/src/export/rendition.rs:726-735`) verbatim and never widening visibility; preserve all `#[cfg(feature = "server")]` / `#[cfg(feature = "async")]` gates verbatim.
3. Verify with `just ci`, `just api-diff --deny`, and `just rs hls-conformance`.

Public API: none. Wire: none.

## Related

- [Keep LL-HLS predecessor parts across rendition replacements](/quest/0.22.0/hls-ll-hls-replacement-parts.md) - edits `rendition.rs` and `rendition/parts.rs` for `#13768`
- [List HLS parts as fixed time windows, cut on request](/quest/0.23/hls-part-windows.md) - future `0.23` part-window rewrite in `rs/moq-hls/src/export/`
- [Split moq-net's largest production monoliths](/quest/0.22.0/split-moq-net/README.md) - sibling production-monolith decomposition epic
