# [M] Spike: unified moq-lite-08 stateless timeline index for moq-hls

## Goal

Deliver a measured keep/drop verdict on collapsing `rs/moq-hls`'s dual live-watcher and VOD-scanner export engines into one pure sans-IO `PlaylistIndex` built on `moq-lite-08`'s explicit group predecessor links (`Prev::{First, Group(prev_key), Unknown}`), timing-only subscriptions, and fixed time-window LL-HLS parts, while evaluating whether dropping the embedded push-recorder cursor (`renditions::Consumer` / `segments::Consumer`) from live HTTP window state materially simplifies the crate, and on a clear **keep** verdict land the non-breaking internal `PlaylistIndex` cutover directly in `rs/moq-hls`.

Non-goals: breaking public `moq-hls` APIs or deleting published recorder APIs in `0.23.x` (`version.json` `phase = "additive"`); blocking or modifying existing `0.23.x` HLS quests (`hls-lazy-demand.md`, `hls-history-and-ts-recording.md`); changing HLS wire/playlist formats.

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` rewrite spike audit):

- ✅ Plan as a time-boxed keep/drop evaluation spike in `0.23.x` (rejected: committing directly to a full `moq-hls` rewrite epic; holding in `0.24`).
- ✅ Keep existing `0.23.x` HLS quests (`hls-lazy-demand.md` and `hls-history-and-ts-recording.md`) independent (`## Related` only) while letting the spike evaluate dropping the embedded push-recorder cursor from live HTTP window state (rejected: gating `hls-lazy-demand.md` on this spike; requiring the spike to preserve the embedded push-recorder cursor).

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):
- ✅ On a clear keep verdict with zero public API break, land the unified internal `PlaylistIndex` cutover and delete the superseded dual live/VOD export engine directly in this PR, filing follow-up issues only for breaking `0.24` recorder-cursor retirement (rejected: forbidding prototype merges and forcing a throwaway verdict-only PR).

### Problem baseline (verified on `main`)

`rs/moq-hls` has grown to ~49.4k LOC (~44.1k Rust LOC inside `src/`), driven largely by two parallel playlist-indexing engines over the same underlying concept:

- **Stateful live watcher:** `export/segments.rs` (1,665 LOC), `export/renditions.rs` (1,285 LOC), `export/grid.rs` (1,626 LOC, already at `RULES = 9`), and `export/rendition/{follow.rs,watch.rs,read.rs,lineage.rs,snapshot.rs,fetch.rs}` (~4.2k LOC) tracking `rows`, `listed`, `grace`, `retained`, `open`, `pending_gap`, `recovered_skip`, `after`, `succeeds`, and `Weak<Rendition>` fanout to serve both HTTP pulls and embedded push-recorder cursors.
- **Stateless VOD scanner:** `export/rendition/vod.rs` (2,026 LOC) re-implementing catalog history scans, group windowing, keyframe probing, grid placement, and init loading separately.

Recent friction includes `#14478`'s revert (rescan creep, `Step::Since` livelock, stale `relist` leaks), `#14268` (per-rendition full catalog rescans), `#14859` (init/master CODECS mismatch), `#14865` (live buffer stalls), and 8+ queued incremental HLS quests. Meanwhile `moq-lite-08` ([moq-net-redesign](/quest/0.23/moq-net-redesign/README.md)) proves arbitrary silent gaps empty in one `Prev` varint, and `#14725` already moved LL-HLS parts to fixed time windows cut on request.

### What to prototype and measure

1. **Single pure sans-IO `PlaylistIndex` prototype (~600-900 LOC) + export hot-path floor:**
   - Design one pure index function / state machine projecting `(CatalogHistory, GroupTimingWindow)`, where each group carries `(key, prev: Prev, end, frame_times)` from `moq-lite-08`, into `(MediaPlaylist, SegmentPlan)` identically for:
     - Sliding-window live HLS
     - Fixed-window LL-HLS parts (`#14725`) and lazy encoder activation (`#12403`)
     - Bounded/full VOD range playlists (`Rendition::vod`)
   - **Export physics-floor targets (verified hot-path bottlenecks on `main`)**:
     - Track `edge` / `last_part` as O(1) metadata instead of cloning the full `segments::Window` `Snapshot` on every blocking-reload poll and every sibling rendition in `rs/moq-hls/src/export/rendition/parts.rs:25-39` and `server/routes.rs:355-391`.
     - Eliminate O(part²) LL-HLS part re-muxing (`rs/moq-hls/src/export/rendition/fetch.rs:79-99` looping `0..=part` from scratch on non-overlapping requests) and `Weak<SharedCut>` post-reader discard (`fetch.rs:170-189`) via a bounded byte-budgeted ring of already-cut immutable segment/part `Bytes` (serving repeat viewers via O(1) `Bytes::clone()` in ~50 ns instead of ms-scale MoQ fetch + fMP4 mux).
     - Cache rendered media playlist `Bytes` keyed by `(window_revision, skip_mode, ll_mode, hold_back)` (accounting for `_HLS_skip` delta vs full playlists and cross-sibling `hold_back` from `rs/moq-hls/src/server/routes.rs:355,392-400` and `rs/moq-hls/src/export/playlist.rs:193-214`, or caching immutable per-segment lines independent of request headers/skip directives) instead of re-formatting every segment/part `String` from `String::new()` on every HTTP request (`playlist.rs:136-295`), templating per-viewer query params only when present.
   - Isolate legacy fallbacks (inline-SPS keyframe size probing `Probe`, untimed tracks, `lite-07` gap recovery without `Prev`) behind an explicit edge adapter outside the core index.
   - Evaluate removing the embedded push-recorder cursor (`retained`, `lost_before`, `resets`, `produced`) from `segments::State` in favor of either `moq-archive` native recording or an external HTTP/library consumer, auditing all workspace callers (`moq-cli/src/hls/record.rs` and tests) to quantify migration impact.
2. **Verification and `klaw` invariants:**
   - Replay the existing live, part-window, continuity/grace, and VOD test scenarios from `rs/moq-hls/src/export/tests.rs` (generations, resets, publisher replacement), `rs/moq-hls/src/export/tests/`, `rs/moq-hls/src/export/archive_tests.rs`, `rs/moq-hls/src/export/archive_tests/vod.rs`, `rs/moq-hls/src/export/archive_tests/history.rs`, and `rs/moq-hls/src/server/routes/tests/` (continuity, delta updates, and grace period) against the unified index prototype.
   - Extend the existing `klaw` window model in `rs/moq-hls/src/export/segments/model.rs` (rather than starting a duplicate model) to verify cross-edge segment-number determinism, grace-period retention, discontinuity monotonicity across catalog switches/restarts, and zero `Step::Since` livelock under rapid catalog updates.
3. **Keep/drop verdict and direct land:**
   - Report net LOC reduction across `rs/moq-hls/src/export/`, which queued HLS quests (`hls-lazy-demand`, `hls-history-and-ts-recording`, `0.24/hls-*`) simplify or become obsolete on a keep verdict, the exact migration path for `moq export hls --output` (`doc/bin/hls.md`) if the embedded cursor is retired, and playlist-render CPU/allocation cost.
   - **On a keep verdict:** land the non-breaking internal `PlaylistIndex` cutover in `rs/moq-hls` (deleting the superseded dual live/VOD indexing internals) directly in this PR, and file a `0.24` breaking follow-up issue only if retiring the public embedded push-recorder cursor pays off.
   - **On a drop verdict:** land only the measured verdict (deleting this quest) with no prototype code left behind.

Public API: none (spike). Wire: none.

## Related

- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - replaces legacy double-copy `fmp4` muxing with `kodecs-mp4`'s vectored fragment emitter
- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - introduces `Prev` predecessor links and `GroupCache` that eliminate `pending_gap`/`recovered_skip`
- [Remove metadata frame sizes and serve timing-only metadata from moq-transcode](/quest/0.23/kixel-net/timing-only-metadata.md) - introduces timing-only metadata for lazy HLS renditions
- [Start a lazy HLS encoder only when a player fetches media](/quest/0.23.x/hls-lazy-demand.md) - stays independent; evaluated for simplification if this spike keeps
- [Redesign HLS shared catalog history and decoupled TS recording export](/quest/0.23.x/hls-history-and-ts-recording.md) - stays independent; catalog-history coalescing overlaps this index
- [HLS recorder queue](/quest/0.24/hls-recorder-queue.md) - potentially obsolete if the embedded push-recorder cursor is retired
- [HLS init build](/quest/0.24/hls-init-build.md) - adjacent HLS export cleanup
- [HLS unread responses](/quest/0.24/hls-unread-responses.md) - adjacent HLS export cleanup
